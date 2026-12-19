#!/usr/bin/env python3
"""
Mantle C/C++ Shared-Library ABI Early-Cutoff Arena — 6-way head-to-head benchmark:
  - Mantle (wave-parallel gcc -shared -fPIC + `mantle elf abi-diff` ELF64 .dynsym early cutoff)
  - GNU Make (`make -j$(nproc)`)
  - Ninja (`ninja -j$(nproc)`)
  - Nix 2.36.0 (pure 20-derivation `default.nix`, daemon-less local store — mass-rebuild cascade)
  - Buck2 (live daemon + Starlark `gcc` shared-lib rules)
  - Bazel 7 (live JVM server + Starlark `gcc` shared-lib rules)

All 6 build systems compile the EXACT same 20-target C shared-library diamond
(`libcore.so` -> 3 layers x 6 `.so` libs -> `cpp_app`) using the EXACT same host
`gcc`, 100% offline, and verify that `cpp_app` prints the NEW runtime `abi_result=`
after a private implementation edit in `libcore.c` (exported symbol `int core_val(void)` unchanged).
"""

import argparse
import hashlib
import json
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
from pathlib import Path
from typing import Any, Callable, Dict, List, Optional, Tuple


NUM_LAYERS = 3
LIBS_PER_LAYER = 6  # core (root) + 3*6 (18 mid .so) + cpp_app = 20 targets


def which_or_none(name: str) -> Optional[str]:
    return shutil.which(name)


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


def sha256_file(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def verify_cpp_app(
    bin_path: Path,
    env: Optional[Dict[str, str]] = None,
    extra_ld_dirs: Optional[List[Path]] = None,
) -> int:
    """Execute compiled cpp_app and return parsed `abi_result=<int>` value."""
    if not bin_path.is_file():
        raise RuntimeError(f"Expected runnable cpp_app not found: {bin_path}")
    run_env = (env or os.environ).copy()
    if extra_ld_dirs:
        ld_parts = [str(d) for d in extra_ld_dirs]
        if run_env.get("LD_LIBRARY_PATH"):
            ld_parts.append(run_env["LD_LIBRARY_PATH"])
        run_env["LD_LIBRARY_PATH"] = ":".join(ld_parts)
    _, proc = run_cmd([str(bin_path)], bin_path.parent, env=run_env, check=True)
    m = re.search(r"abi_result=(-?\d+)", proc.stdout)
    if not m:
        raise RuntimeError(
            f"Binary {bin_path} did not print 'abi_result=<int>'. STDOUT={proc.stdout!r}"
        )
    return int(m.group(1))


def build_dag_spec() -> Tuple[List[Tuple[str, str, List[str]]], List[List[str]]]:
    """Return (targets, waves) where each target is (name, kind ['so'|'bin'], deps)."""
    targets: List[Tuple[str, str, List[str]]] = [("core", "so", [])]
    waves: List[List[str]] = [["core"]]
    prev_layer = ["core"]
    idx = 1
    for _layer in range(NUM_LAYERS):
        cur_layer = []
        for pos in range(LIBS_PER_LAYER):
            name = f"m{idx:02d}"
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
            idx += 1
        waves.append(cur_layer)
        prev_layer = cur_layer
    targets.append(("cpp_app", "bin", prev_layer))
    waves.append(["cpp_app"])
    return targets, waves


def core_c_source(private_val: int) -> str:
    return (
        '#include "core.h"\n\n'
        "static __attribute__((noinline)) int private_mix(int x) {\n"
        f"    return (x * 31) ^ ({private_val} * 17 + 13);\n"
        "}\n\n"
        "int core_val(void) {\n"
        "    int acc = 7;\n"
        "    for (int i = 0; i < 16; i++) {\n"
        "        acc = private_mix(acc ^ i);\n"
        "    }\n"
        "    return acc & 0x3FFFFFFF;\n"
        "}\n"
    )


def core_h_source() -> str:
    return "#ifndef CORE_H\n#define CORE_H\nint core_val(void);\n#endif\n"


def mid_h_source(name: str) -> str:
    guard = f"{name.upper()}_H"
    return f"#ifndef {guard}\n#define {guard}\nint {name}_val(void);\n#endif\n"


def mid_c_source(name: str, deps: List[str]) -> str:
    includes = [f'#include "{name}.h"'] + [f'#include "{d}.h"' for d in deps]
    salt = sum(ord(c) * (i + 1) for i, c in enumerate(name)) & 0xFFFF
    calls = [f"    acc = (acc * 13 + {d}_val()) & 0x3FFFFFFF;" for d in deps]
    return (
        "\n".join(includes)
        + "\n\n"
        + f"int {name}_val(void) {{\n"
        + f"    int acc = {salt};\n"
        + "\n".join(calls)
        + "\n    return acc;\n}\n"
    )


def app_c_source(deps: List[str]) -> str:
    includes = ["#include <stdio.h>"] + [f'#include "{d}.h"' for d in deps]
    calls = [f"    acc = (acc + {d}_val()) & 0x3FFFFFFF;" for d in deps]
    return (
        "\n".join(includes)
        + "\n\n"
        + "int main(void) {\n"
        + "    int acc = 42;\n"
        + "\n".join(calls)
        + '\n    printf("abi_result=%d\\n", acc);\n'
        + "    return 0;\n}\n"
    )


def generate_workspace(
    root: Path,
    gcc_path: str,
    targets: List[Tuple[str, str, List[str]]],
) -> None:
    root.mkdir(parents=True, exist_ok=True)
    libs_dir = root / "libs"
    libs_dir.mkdir(exist_ok=True)

    # 1. Generate all 20 C sources & headers
    for name, kind, deps in targets:
        tdir = libs_dir / name
        tdir.mkdir(parents=True, exist_ok=True)
        if name == "core":
            (tdir / "core.h").write_text(core_h_source())
            (tdir / "libcore.c").write_text(core_c_source(1))
        elif kind == "so":
            (tdir / f"{name}.h").write_text(mid_h_source(name))
            (tdir / f"lib{name}.c").write_text(mid_c_source(name, deps))
        else:
            (tdir / "main.c").write_text(app_c_source(deps))

    # 2. Generate GNU Makefile
    mk_lines = [
        f"CC := {gcc_path}",
        "OUT := _make_out",
        ".PHONY: all clean",
        "all: $(OUT)/cpp_app",
        "$(OUT):",
        "\t@mkdir -p $(OUT)",
        "clean:",
        "\t@rm -rf $(OUT)",
    ]
    for name, kind, deps in targets:
        src = f"libs/{name}/lib{name}.c" if kind == "so" else f"libs/{name}/main.c"
        out = f"$(OUT)/lib{name}.so" if kind == "so" else f"$(OUT)/{name}"
        dep_outs = " ".join(f"$(OUT)/lib{d}.so" for d in deps)
        inc_flags = " ".join([f"-Ilibs/{name}"] + [f"-Ilibs/{d}" for d in deps])
        link_flags = " ".join(f"-l{d}" for d in deps)
        mk_lines.append(f"{out}: {src} {dep_outs} | $(OUT)")
        if kind == "so":
            mk_lines.append(
                f"\t@$(CC) -O2 -shared -fPIC {inc_flags} $< -o $@ "
                f"-Wl,-soname,lib{name}.so -L$(OUT) -Wl,-rpath-link,$(OUT) -Wl,-rpath,'$$ORIGIN' {link_flags}"
            )
        else:
            mk_lines.append(
                f"\t@$(CC) -O2 {inc_flags} $< -o $@ "
                f"-L$(OUT) -Wl,-rpath-link,$(OUT) -Wl,-rpath,'$$ORIGIN' {link_flags}"
            )
    (root / "Makefile").write_text("\n".join(mk_lines) + "\n")

    # 3. Generate Ninja build.ninja
    ninja_lines = [
        f"cc = {gcc_path}",
        "builddir = _ninja_out",
        "",
        "rule cc_so",
        "  command = $cc -O2 -shared -fPIC $inc $in -o $out -Wl,-soname,$soname -L_ninja_out -Wl,-rpath-link,_ninja_out -Wl,-rpath,'$$ORIGIN' $libs",
        "  description = CC SO $soname",
        "",
        "rule cc_bin",
        "  command = $cc -O2 $inc $in -o $out -L_ninja_out -Wl,-rpath-link,_ninja_out -Wl,-rpath,'$$ORIGIN' $libs",
        "  description = CC BIN $out",
        "",
    ]
    for name, kind, deps in targets:
        src = f"libs/{name}/lib{name}.c" if kind == "so" else f"libs/{name}/main.c"
        out = f"_ninja_out/lib{name}.so" if kind == "so" else f"_ninja_out/{name}"
        dep_outs = " ".join(f"_ninja_out/lib{d}.so" for d in deps)
        inc_flags = " ".join([f"-Ilibs/{name}"] + [f"-Ilibs/{d}" for d in deps])
        link_flags = " ".join(f"-l{d}" for d in deps)
        rule = "cc_so" if kind == "so" else "cc_bin"
        ninja_lines.append(f"build {out}: {rule} {src}" + (f" | {dep_outs}" if dep_outs else ""))
        ninja_lines.append(f"  inc = {inc_flags}")
        ninja_lines.append(f"  libs = {link_flags}")
        if kind == "so":
            ninja_lines.append(f"  soname = lib{name}.so")
    ninja_lines.append("default _ninja_out/cpp_app")
    (root / "build.ninja").write_text("\n".join(ninja_lines) + "\n")

    # 4. Generate Bazel 7 workspace (Starlark gcc shared-lib rules, 100% offline)
    (root / "WORKSPACE").write_text('workspace(name = "cpp_abi_arena")\n')
    (root / "BUILD.bazel").write_text("# Root package\n")
    (root / "bazel_c.bzl").write_text(
        f"""CSharedLibInfo = provider(fields = ["lib_name", "so", "hdr", "transitive_sos"])

def _c_so_impl(ctx):
    so_name = "lib" + ctx.attr.lib_name + ".so"
    out = ctx.actions.declare_file(so_name)
    args = ctx.actions.args()
    args.add_all(["-O2", "-shared", "-fPIC"])
    args.add("-I" + ctx.file.hdr.dirname)
    direct_hdrs = [ctx.file.hdr]
    direct_sos = []
    trans = []
    for d in ctx.attr.deps:
        info = d[CSharedLibInfo]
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
        info = d[CSharedLibInfo]
        args.add(info.so.path)
        args.add("-Wl,-rpath,$ORIGIN/../" + info.lib_name)
    ctx.actions.run(
        executable = "{gcc_path}",
        arguments = [args],
        inputs = depset(direct = [ctx.file.src] + direct_hdrs, transitive = [all_sos]),
        outputs = [out],
        mnemonic = "GccSharedLib",
        use_default_shell_env = True,
    )
    return [
        DefaultInfo(files = depset([out])),
        CSharedLibInfo(
            lib_name = ctx.attr.lib_name,
            so = out,
            hdr = ctx.file.hdr,
            transitive_sos = depset(direct = [out], transitive = [all_sos]),
        ),
    ]

arena_c_so = rule(
    implementation = _c_so_impl,
    attrs = {{
        "lib_name": attr.string(mandatory = True),
        "src": attr.label(allow_single_file = True, mandatory = True),
        "hdr": attr.label(allow_single_file = True, mandatory = True),
        "deps": attr.label_list(providers = [CSharedLibInfo]),
    }},
)

def _c_bin_impl(ctx):
    out = ctx.actions.declare_file(ctx.attr.bin_name)
    args = ctx.actions.args()
    args.add("-O2")
    direct_hdrs = []
    direct_sos = []
    trans = []
    for d in ctx.attr.deps:
        info = d[CSharedLibInfo]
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
        # Bake $ORIGIN/../<lib> for every transitive shared library
        lib_dir_name = d.split("/")[-1]
        args.add("-Wl,-rpath,$ORIGIN/../" + lib_dir_name)
    for d in ctx.attr.deps:
        info = d[CSharedLibInfo]
        args.add(info.so.path)
    ctx.actions.run(
        executable = "{gcc_path}",
        arguments = [args],
        inputs = depset(direct = [ctx.file.src] + direct_hdrs, transitive = [all_sos]),
        outputs = [out],
        mnemonic = "GccBin",
        use_default_shell_env = True,
    )
    return [DefaultInfo(files = depset([out]), executable = out)]

arena_c_bin = rule(
    implementation = _c_bin_impl,
    executable = True,
    attrs = {{
        "bin_name": attr.string(mandatory = True),
        "src": attr.label(allow_single_file = True, mandatory = True),
        "deps": attr.label_list(providers = [CSharedLibInfo]),
    }},
)
"""
    )
    for name, kind, deps in targets:
        tdir = libs_dir / name
        deps_str = ", ".join(f'"//libs/{d}:{d}"' for d in deps)
        if kind == "so":
            (tdir / "BUILD.bazel").write_text(
                f'load("//:bazel_c.bzl", "arena_c_so")\n\n'
                f'arena_c_so(\n'
                f'    name = "{name}",\n'
                f'    lib_name = "{name}",\n'
                f'    src = "lib{name}.c",\n'
                f'    hdr = "{name}.h",\n'
                f'    deps = [{deps_str}],\n'
                f'    visibility = ["//visibility:public"],\n'
                f')\n'
            )
        else:
            (tdir / "BUILD.bazel").write_text(
                f'load("//:bazel_c.bzl", "arena_c_bin")\n\n'
                f'arena_c_bin(\n'
                f'    name = "{name}",\n'
                f'    bin_name = "{name}",\n'
                f'    src = "main.c",\n'
                f'    deps = [{deps_str}],\n'
                f'    visibility = ["//visibility:public"],\n'
                f')\n'
            )

    # 5. Generate Buck2 workspace (Starlark gcc shared-lib rules, 100% offline)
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
    (root / "buck_c.bzl").write_text(
        f"""CSharedLibInfo = provider(fields = {{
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

def _c_so_impl(ctx: AnalysisContext) -> list[Provider]:
    so_name = "lib" + ctx.attrs.lib_name + ".so"
    out = ctx.actions.declare_output(so_name)
    cmd = cmd_args([
        "{gcc_path}",
        "-O2", "-shared", "-fPIC",
        cmd_args(["-I", ctx.attrs.hdr], delimiter = "", parent = 1),
    ])
    trans = []
    trans_names = []
    for d in ctx.attrs.deps:
        info = d[CSharedLibInfo]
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
        info = d[CSharedLibInfo]
        cmd.add(info.so)
    ctx.actions.run(cmd, category = "gcc_so", identifier = ctx.attrs.lib_name)
    return [
        DefaultInfo(default_output = out),
        CSharedLibInfo(
            lib_name = ctx.attrs.lib_name,
            so = out,
            hdr = ctx.attrs.hdr,
            transitive_sos = _unique_artifacts(trans + [out]),
            transitive_names = _unique_strs(trans_names + [ctx.attrs.lib_name]),
        ),
    ]

arena_c_so = rule(
    impl = _c_so_impl,
    attrs = {{
        "lib_name": attrs.string(),
        "src": attrs.source(),
        "hdr": attrs.source(),
        "deps": attrs.list(attrs.dep(providers = [CSharedLibInfo]), default = []),
    }},
)

def _c_bin_impl(ctx: AnalysisContext) -> list[Provider]:
    out = ctx.actions.declare_output(ctx.attrs.bin_name)
    cmd = cmd_args(["{gcc_path}", "-O2"])
    trans = []
    trans_names = []
    for d in ctx.attrs.deps:
        info = d[CSharedLibInfo]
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
        info = d[CSharedLibInfo]
        cmd.add(info.so)
    ctx.actions.run(cmd, category = "gcc_bin", identifier = ctx.attrs.bin_name)
    return [DefaultInfo(default_output = out), RunInfo(args = cmd_args(out))]

arena_c_bin = rule(
    impl = _c_bin_impl,
    attrs = {{
        "bin_name": attrs.string(),
        "src": attrs.source(),
        "deps": attrs.list(attrs.dep(providers = [CSharedLibInfo]), default = []),
    }},
)
"""
    )
    for name, kind, deps in targets:
        tdir = libs_dir / name
        deps_str = ", ".join(f'"//libs/{d}:{d}"' for d in deps)
        if kind == "so":
            (tdir / "BUCK").write_text(
                f'load("//:buck_c.bzl", "arena_c_so")\n\n'
                f'arena_c_so(\n'
                f'    name = "{name}",\n'
                f'    lib_name = "{name}",\n'
                f'    src = "lib{name}.c",\n'
                f'    hdr = "{name}.h",\n'
                f'    deps = [{deps_str}],\n'
                f'    visibility = ["PUBLIC"],\n'
                f')\n'
            )
        else:
            (tdir / "BUCK").write_text(
                f'load("//:buck_c.bzl", "arena_c_bin")\n\n'
                f'arena_c_bin(\n'
                f'    name = "{name}",\n'
                f'    bin_name = "{name}",\n'
                f'    src = "main.c",\n'
                f'    deps = [{deps_str}],\n'
                f'    visibility = ["PUBLIC"],\n'
                f')\n'
            )

    # 6. Generate pure Nix `default.nix` (20 derivations, 100% offline, exact same gcc)
    sh_bin = which_or_none("sh") or "/bin/sh"
    host_path = os.environ.get("PATH", "/run/current-system/sw/bin")
    nix_defs = []
    for name, kind, deps in targets:
        dep_list = " ".join(deps)
        if kind == "so":
            nix_defs.append(
                f'  {name} = mkCLib {{ name = "{name}"; src = ./libs/{name}/lib{name}.c; '
                f'hdr = ./libs/{name}/{name}.h; deps = [ {dep_list} ]; }};'
            )
        else:
            nix_defs.append(
                f'  {name} = mkCBin {{ name = "{name}"; src = ./libs/{name}/main.c; deps = [ {dep_list} ]; }};'
            )
    nix_defs_str = "\n".join(nix_defs)
    (root / "default.nix").write_text(
        f"""let
  system = "x86_64-linux";
  gcc = "{gcc_path}";
  hostPath = "{host_path}";
  shBin = "{sh_bin}";

  mkCLib = {{ name, src, hdr, deps }}:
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
          cp "$hdr" "$out/include/${{name}}.h"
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
          "{gcc_path}" -O2 -shared -fPIC $INC_FLAGS "$src" -o "$out/lib/lib${{name}}.so" -Wl,-soname,"lib${{name}}.so" $RPATH_FLAGS $LINK_FLAGS
        ''
      ];
    }};

  mkCBin = {{ name, src, deps }}:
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
          "{gcc_path}" -O2 $INC_FLAGS "$src" -o "$out/bin/${{name}}" $RPATH_FLAGS $LINK_FLAGS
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


class MantleCAbiBuilder:
    """Wave-parallel C `.so` builder using real `mantle elf abi-diff` for ELF64 `.dynsym` early cutoff."""

    def __init__(
        self,
        ws: Path,
        out_dir: Path,
        gcc_bin: str,
        mantle_bin: str,
        targets: List[Tuple[str, str, List[str]]],
        waves: List[List[str]],
        env: Dict[str, str],
        max_workers: int,
    ) -> None:
        self.ws = ws
        self.out_dir = out_dir
        self.gcc_bin = gcc_bin
        self.mantle_bin = mantle_bin
        self.targets = {name: (kind, deps) for name, kind, deps in targets}
        self.waves = waves
        self.env = env
        self.max_workers = max_workers
        self.src_hashes: Dict[str, str] = {}

    def _source_files(self, name: str, kind: str) -> List[Path]:
        tdir = self.ws / "libs" / name
        if kind == "so":
            return [tdir / f"lib{name}.c", tdir / f"{name}.h"]
        return [tdir / "main.c"]

    def _inputs_hash(self, name: str, kind: str, deps: List[str]) -> str:
        h = hashlib.sha256()
        for p in self._source_files(name, kind):
            h.update(p.read_bytes())
        for d in deps:
            h.update((self.ws / "libs" / d / f"{d}.h").read_bytes())
        return h.hexdigest()

    def _compile_target(self, name: str, kind: str, deps: List[str], out_path: Path) -> None:
        src = (
            self.ws / "libs" / name / f"lib{name}.c"
            if kind == "so"
            else self.ws / "libs" / name / "main.c"
        )
        inc_flags = [f"-I{self.ws / 'libs' / name}"] + [f"-I{self.ws / 'libs' / d}" for d in deps]
        link_flags = [f"-l{d}" for d in deps]
        if kind == "so":
            cmd = [
                self.gcc_bin,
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
                self.gcc_bin,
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
        run_cmd(cmd, self.ws, self.env, check=True)

    def build(self) -> Tuple[float, Dict[str, Any]]:
        t0 = time.perf_counter()
        self.out_dir.mkdir(parents=True, exist_ok=True)
        rebuilt = 0
        abi_cutoffs = 0
        abi_changed_set = set()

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

            def _build_one(name: str) -> Tuple[str, bool, bool]:
                kind, deps = self.targets[name]
                out_path = self.out_dir / (f"lib{name}.so" if kind == "so" else name)
                cur_hash = self._inputs_hash(name, kind, deps)
                had_prev = out_path.exists() and kind == "so"
                if had_prev:
                    staged = self.out_dir / f"lib{name}.so.new"
                    self._compile_target(name, kind, deps, staged)
                    _, diff_p = run_cmd(
                        [self.mantle_bin, "elf", "abi-diff", "--json", str(out_path), str(staged)],
                        self.ws,
                        self.env,
                        check=True,
                    )
                    diff = json.loads(diff_p.stdout)
                    os.replace(staged, out_path)
                    self.src_hashes[name] = cur_hash
                    if diff.get("can_skip_downstream_rebuild"):
                        return (name, False, True)
                    return (name, True, False)
                else:
                    self._compile_target(name, kind, deps, out_path)
                    self.src_hashes[name] = cur_hash
                    return (name, True, False)

            if len(to_build) == 1:
                results = [_build_one(to_build[0])]
            else:
                with ThreadPoolExecutor(max_workers=min(self.max_workers, len(to_build))) as pool:
                    results = list(pool.map(_build_one, to_build))

            for name, abi_changed, cutoff in results:
                rebuilt += 1
                if abi_changed:
                    abi_changed_set.add(name)
                if cutoff:
                    abi_cutoffs += 1

        elapsed_ms = (time.perf_counter() - t0) * 1000.0
        return elapsed_ms, {
            "rebuilt": rebuilt,
            "total": len(self.targets),
            "abi_cutoffs": abi_cutoffs,
        }


def median_ms(fn: Callable[[], float], repeats: int) -> float:
    samples = [fn() for _ in range(repeats)]
    return round(statistics.median(samples), 2)


def run_cpp_abi_arena(
    mantle_bin: str,
    repeats: int,
    json_out: Optional[Path],
) -> Dict[str, Any]:
    gcc_bin = which_or_none("gcc")
    if not gcc_bin:
        raise RuntimeError("gcc not found on PATH")
    make_bin = which_or_none("make")
    ninja_bin = which_or_none("ninja")
    nix_bin = which_or_none("nix")
    buck2_bin = which_or_none("buck2")
    bazel_bin = which_or_none("bazel")

    # Ignore Mantle's compat shim if it happens to appear first on PATH
    if nix_bin:
        try:
            if "mantle-compat-shim" in Path(nix_bin).read_text(errors="ignore"):
                nix_bin = None
        except OSError:
            pass

    nproc = os.cpu_count() or 8
    nproc_str = str(nproc)
    targets, waves = build_dag_spec()

    results: Dict[str, Any] = {
        "meta": {
            "host": platform.node(),
            "os": f"{platform.system()} {platform.release()} ({platform.machine()})",
            "cpus": nproc,
            "target_count": len(targets),
            "repeats": repeats,
            "tools": {},
        },
        "scenarios": {
            "cold_build_ms": {},
            "noop_incremental_ms": {},
            "private_edit_abi_cutoff_ms": {},
        },
        "verified_binaries": {},
        "notes": {},
    }

    for name, bin_path, ver_args in [
        ("mantle", mantle_bin, ["--version"]),
        ("gcc", gcc_bin, ["--version"]),
        ("make", make_bin, ["--version"]),
        ("ninja", ninja_bin, ["--version"]),
        ("nix", nix_bin, ["--version"]),
        ("buck2", buck2_bin, ["--version"]),
        ("bazel", bazel_bin, ["--version"]),
    ]:
        if bin_path:
            _, p = run_cmd([bin_path] + ver_args, Path.cwd(), check=False)
            results["meta"]["tools"][name] = (p.stdout.strip() or p.stderr.strip()).splitlines()[0]

    with tempfile.TemporaryDirectory(prefix="mantle-cpp-abi-arena-") as tmp_str:
        tmp = Path(tmp_str)
        ws = tmp / "workspace"
        generate_workspace(ws, gcc_bin, targets)
        core_c = ws / "libs" / "core" / "libcore.c"
        env = os.environ.copy()
        edit_counter = [100]

        # =====================================================================
        # 1. MANTLE (wave-parallel gcc + `mantle elf abi-diff` early cutoff)
        # =====================================================================
        print("[cpp-abi] Benchmarking Mantle (gcc + mantle elf abi-diff early cutoff)...", file=sys.stderr)
        mantle_out = ws / "_mantle_out"
        builder = MantleCAbiBuilder(ws, mantle_out, gcc_bin, mantle_bin, targets, waves, env, nproc)

        cold_ms, cold_stats = builder.build()
        results["scenarios"]["cold_build_ms"]["mantle"] = round(cold_ms, 2)
        mantle_cold_val = verify_cpp_app(mantle_out / "cpp_app", env)
        results["notes"]["mantle_cold"] = f"rebuilt={cold_stats['rebuilt']}/{cold_stats['total']}"

        def mantle_noop() -> float:
            ms, st = builder.build()
            assert st["rebuilt"] == 0, f"expected 0 rebuilt on noop, got {st}"
            return ms

        results["scenarios"]["noop_incremental_ms"]["mantle"] = median_ms(mantle_noop, repeats)

        def mantle_edit() -> float:
            edit_counter[0] += 1
            core_c.write_text(core_c_source(edit_counter[0]))
            ms, st = builder.build()
            assert st["rebuilt"] == 1 and st["abi_cutoffs"] == 1, f"expected 1 rebuilt + 1 ABI cutoff, got {st}"
            results["notes"]["mantle_abi_cutoff"] = (
                f"rebuilt={st['rebuilt']}/{st['total']} skipped_downstream={st['total'] - st['rebuilt']} "
                f"(verified via mantle elf abi-diff)"
            )
            return ms

        results["scenarios"]["private_edit_abi_cutoff_ms"]["mantle"] = median_ms(mantle_edit, repeats)
        mantle_edit_val = verify_cpp_app(mantle_out / "cpp_app", env)
        assert mantle_edit_val != mantle_cold_val, f"mantle cpp_app did not update: {mantle_cold_val}"
        results["verified_binaries"]["mantle"] = {
            "cold_result": mantle_cold_val,
            "after_edit_result": mantle_edit_val,
            "changed": True,
        }
        core_c.write_text(core_c_source(1))

        # =====================================================================
        # 2. GNU MAKE
        # =====================================================================
        if make_bin:
            print("[cpp-abi] Benchmarking GNU Make...", file=sys.stderr)
            cold_ms, _ = run_cmd([make_bin, f"-j{nproc_str}"], ws, env)
            results["scenarios"]["cold_build_ms"]["make"] = round(cold_ms, 2)
            make_app = ws / "_make_out" / "cpp_app"
            make_cold_val = verify_cpp_app(make_app, env)
            assert make_cold_val == mantle_cold_val

            results["scenarios"]["noop_incremental_ms"]["make"] = median_ms(
                lambda: run_cmd([make_bin, f"-j{nproc_str}"], ws, env)[0],
                repeats,
            )

            def make_edit() -> float:
                edit_counter[0] += 1
                core_c.write_text(core_c_source(edit_counter[0]))
                return run_cmd([make_bin, f"-j{nproc_str}"], ws, env)[0]

            results["scenarios"]["private_edit_abi_cutoff_ms"]["make"] = median_ms(make_edit, repeats)
            make_edit_val = verify_cpp_app(make_app, env)
            assert make_edit_val != make_cold_val
            results["verified_binaries"]["make"] = {
                "cold_result": make_cold_val,
                "after_edit_result": make_edit_val,
                "changed": True,
            }
            core_c.write_text(core_c_source(1))

        # =====================================================================
        # 3. NINJA
        # =====================================================================
        if ninja_bin:
            print("[cpp-abi] Benchmarking Ninja...", file=sys.stderr)
            cold_ms, _ = run_cmd([ninja_bin, "-j", nproc_str], ws, env)
            results["scenarios"]["cold_build_ms"]["ninja"] = round(cold_ms, 2)
            ninja_app = ws / "_ninja_out" / "cpp_app"
            ninja_cold_val = verify_cpp_app(ninja_app, env)
            assert ninja_cold_val == mantle_cold_val

            results["scenarios"]["noop_incremental_ms"]["ninja"] = median_ms(
                lambda: run_cmd([ninja_bin, "-j", nproc_str], ws, env)[0],
                repeats,
            )

            def ninja_edit() -> float:
                edit_counter[0] += 1
                core_c.write_text(core_c_source(edit_counter[0]))
                return run_cmd([ninja_bin, "-j", nproc_str], ws, env)[0]

            results["scenarios"]["private_edit_abi_cutoff_ms"]["ninja"] = median_ms(ninja_edit, repeats)
            ninja_edit_val = verify_cpp_app(ninja_app, env)
            assert ninja_edit_val != ninja_cold_val
            results["verified_binaries"]["ninja"] = {
                "cold_result": ninja_cold_val,
                "after_edit_result": ninja_edit_val,
                "changed": True,
            }
            core_c.write_text(core_c_source(1))

        # =====================================================================
        # 4. NIX 2.36.0 (pure 20-derivation default.nix, daemon-less local store)
        # =====================================================================
        if nix_bin:
            print("[cpp-abi] Benchmarking Nix 2.36.0 (20-derivation mass-rebuild cascade)...", file=sys.stderr)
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
                nproc_str,
            ]

            def resolve_nix_bin(out_str: str) -> Path:
                p = Path(out_str) / "bin" / "cpp_app"
                if p.is_file():
                    return p
                return Path(out_str.replace("/nix/store", str(nix_local_store), 1)) / "bin" / "cpp_app"

            try:
                cold_ms, cold_p = run_cmd(
                    nix_base + ["build", "-f", "default.nix", "cpp_app", "--no-link", "--print-out-paths"],
                    ws,
                    env,
                )
                results["scenarios"]["cold_build_ms"]["nix"] = round(cold_ms, 2)
                nix_cold_out = cold_p.stdout.strip().splitlines()[-1]
                nix_cold_val = verify_cpp_app(resolve_nix_bin(nix_cold_out), env)
                assert nix_cold_val == mantle_cold_val

                results["scenarios"]["noop_incremental_ms"]["nix"] = median_ms(
                    lambda: run_cmd(nix_base + ["build", "-f", "default.nix", "cpp_app", "--no-link"], ws, env)[0],
                    repeats,
                )

                nix_last_out: List[str] = [""]

                def nix_edit() -> float:
                    edit_counter[0] += 1
                    core_c.write_text(core_c_source(edit_counter[0]))
                    ms, p = run_cmd(
                        nix_base + ["build", "-f", "default.nix", "cpp_app", "--no-link", "--print-out-paths"],
                        ws,
                        env,
                    )
                    nix_last_out[0] = p.stdout.strip().splitlines()[-1]
                    return ms

                results["scenarios"]["private_edit_abi_cutoff_ms"]["nix"] = median_ms(nix_edit, repeats)
                nix_edit_val = verify_cpp_app(resolve_nix_bin(nix_last_out[0]), env)
                assert nix_edit_val != nix_cold_val
                results["verified_binaries"]["nix"] = {
                    "cold_result": nix_cold_val,
                    "after_edit_result": nix_edit_val,
                    "changed": True,
                }
                core_c.write_text(core_c_source(1))
            finally:
                if nix_local_store.exists():
                    subprocess.run(["chmod", "-R", "u+w", str(nix_local_store)], check=False)

        # =====================================================================
        # 5. BUCK2 (live daemon + Starlark gcc shared-lib rules)
        # =====================================================================
        if buck2_bin:
            print("[cpp-abi] Benchmarking Buck2...", file=sys.stderr)
            b2 = [buck2_bin, "--isolation-dir", "cpp-abi-arena"]
            def buck2_verify() -> int:
                _, b2_out = run_cmd(
                    b2 + ["build", "//libs/...", "--show-full-simple-output"], ws, env
                )
                so_dirs = []
                app_path: Optional[Path] = None
                for line in b2_out.stdout.strip().splitlines():
                    p = Path(line.strip())
                    if p.name == "cpp_app":
                        app_path = p
                    elif p.suffix == ".so":
                        so_dirs.append(p.parent)
                assert app_path is not None, f"buck2 cpp_app not found in {b2_out.stdout!r}"
                return verify_cpp_app(app_path, env, extra_ld_dirs=so_dirs)

            try:
                cold_ms, _ = run_cmd(b2 + ["build", "//libs/cpp_app:cpp_app"], ws, env)
                results["scenarios"]["cold_build_ms"]["buck2"] = round(cold_ms, 2)
                b2_cold_val = buck2_verify()
                assert b2_cold_val == mantle_cold_val

                results["scenarios"]["noop_incremental_ms"]["buck2"] = median_ms(
                    lambda: run_cmd(b2 + ["build", "//libs/cpp_app:cpp_app"], ws, env)[0],
                    repeats,
                )

                def buck2_edit() -> float:
                    edit_counter[0] += 1
                    core_c.write_text(core_c_source(edit_counter[0]))
                    return run_cmd(b2 + ["build", "//libs/cpp_app:cpp_app"], ws, env)[0]

                results["scenarios"]["private_edit_abi_cutoff_ms"]["buck2"] = median_ms(buck2_edit, repeats)
                b2_edit_val = buck2_verify()
                assert b2_edit_val != b2_cold_val
                results["verified_binaries"]["buck2"] = {
                    "cold_result": b2_cold_val,
                    "after_edit_result": b2_edit_val,
                    "changed": True,
                }
                core_c.write_text(core_c_source(1))
            finally:
                run_cmd(b2 + ["kill"], ws, env, check=False)

        # =====================================================================
        # 6. BAZEL 7 (live JVM server + Starlark gcc shared-lib rules)
        # =====================================================================
        if bazel_bin:
            print("[cpp-abi] Benchmarking Bazel 7...", file=sys.stderr)
            bazel_out_base = tmp / "bazel_out"
            bz = [bazel_bin, f"--output_user_root={bazel_out_base}", "--nohome_rc"]
            bz_flags = ["--noenable_bzlmod", "--noshow_progress", f"--action_env=PATH={env.get('PATH', '')}"]
            try:
                cold_ms, _ = run_cmd(bz + ["build"] + bz_flags + ["//libs/cpp_app:cpp_app"], ws, env)
                results["scenarios"]["cold_build_ms"]["bazel"] = round(cold_ms, 2)
                bz_app = ws / "bazel-bin" / "libs" / "cpp_app" / "cpp_app"
                bz_cold_val = verify_cpp_app(bz_app, env)
                assert bz_cold_val == mantle_cold_val

                results["scenarios"]["noop_incremental_ms"]["bazel"] = median_ms(
                    lambda: run_cmd(bz + ["build"] + bz_flags + ["//libs/cpp_app:cpp_app"], ws, env)[0],
                    repeats,
                )

                def bazel_edit() -> float:
                    edit_counter[0] += 1
                    core_c.write_text(core_c_source(edit_counter[0]))
                    return run_cmd(bz + ["build"] + bz_flags + ["//libs/cpp_app:cpp_app"], ws, env)[0]

                results["scenarios"]["private_edit_abi_cutoff_ms"]["bazel"] = median_ms(bazel_edit, repeats)
                bz_edit_val = verify_cpp_app(bz_app, env)
                assert bz_edit_val != bz_cold_val
                results["verified_binaries"]["bazel"] = {
                    "cold_result": bz_cold_val,
                    "after_edit_result": bz_edit_val,
                    "changed": True,
                }
                core_c.write_text(core_c_source(1))
            finally:
                run_cmd(bz + ["shutdown"], ws, env, check=False)

    if json_out:
        json_out.write_text(json.dumps(results, indent=2) + "\n")
    return results


def render_markdown(results: Dict[str, Any]) -> str:
    meta = results["meta"]
    lines = [
        f"# Mantle C/C++ Shared-Library ABI Early-Cutoff Arena ({meta['target_count']}-Target `.so` Diamond)",
        "",
        f"- **Host**: `{meta['host']}` (`{meta['os']}`, `{meta['cpus']}` CPUs)",
        f"- **Graph**: `libcore.so` -> 3 layers x 6 `.so` libs -> `cpp_app` (`{meta['target_count']}` targets, real host `gcc -shared -fPIC`)",
        f"- **Repeats**: median of `{meta['repeats']}` runs per warm scenario (100% offline)",
        "",
        "## Tool Versions",
    ]
    for k, v in meta["tools"].items():
        lines.append(f"- **{k}**: `{v}`")
    lines.append("")

    titles = [
        ("cold_build_ms", "1. Cold 20-Target C `.so` Build"),
        ("noop_incremental_ms", "2. No-Op Incremental Build (0 Files Changed)"),
        ("private_edit_abi_cutoff_ms", "3. Private C Implementation Edit in `libcore.c` (`int core_val(void)` ABI Unchanged)"),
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
        lines.append("## End-to-End Runtime Verification (`cpp_app`)")
        lines.append("")
        lines.append("| Build System | Cold `abi_result` | After Private Edit | Output Updated? |")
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
    parser = argparse.ArgumentParser(description="Mantle C/C++ Shared-Library ABI Early-Cutoff Arena")
    parser.add_argument("--mantle-bin", default=which_or_none("mantle") or "/home/brittonr/.local/bin/mantle")
    parser.add_argument("--repeats", type=int, default=3)
    parser.add_argument("--json-out", type=Path, default=None)
    parser.add_argument("--md-out", type=Path, default=None)
    args = parser.parse_args()

    results = run_cpp_abi_arena(args.mantle_bin, args.repeats, args.json_out)
    md = render_markdown(results)
    if args.md_out:
        args.md_out.write_text(md)
    print(md)


if __name__ == "__main__":
    main()
