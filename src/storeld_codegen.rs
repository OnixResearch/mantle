//! Real `storeld` `O(store paths)` assembly trampoline codegen and minimal C
//! runtime loader (`dlopen` + `dl_iterate_phdr`, zero per-symbol GOT slots and
//! zero per-symbol `dlsym` calls).
//!
//! Emits:
//! - A standalone `.s` assembly file containing ONLY `L` hidden base-pointer slots
//!   (`__storeld_base_0..L-1`, 1 per immutable `.so` store path) and read-only PLT-free trampolines
//!   for every exported function symbol (`x86_64` and `aarch64`).
//! - A minimal C constructor (`loader.c`) that opens each of the `L` libraries once via `dlopen`
//!   (optionally expanding `$ORIGIN` via `/proc/self/exe`), recovers each library's ELF load bias
//!   (`dlpi_addr`) in a single `dl_iterate_phdr` sweep, and populates `__storeld_base_0..L-1`.
//! - Optional `.note.mantle.storeld` constant-memory ELF64 note stamping.

use std::fmt::Write as FmtWrite;
use std::fs;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;

pub use crunch_store::Elf64TargetArch;
use serde::Serialize;

use crate::elf_shrinkwrap::ElfStampReport;
use crate::elf_shrinkwrap::STORELD_SECTION_NAME;
use crate::elf_shrinkwrap::StoreldTable;
use crate::elf_shrinkwrap::build_storeld_table_for_elf64;
use crate::elf_shrinkwrap::build_storeld_table_for_libraries;
use crate::elf_shrinkwrap::stamp_elf_storeld_note_constant_memory;
use crate::errors::RunError;

/// JSON receipt schema for `mantle elf storeld-emit --json`.
pub const STORELD_EMIT_SCHEMA_V1: &str = "mantle.storeld-emit.v1";

/// JSON receipt schema for `mantle elf storeld-bench --json`.
pub const STORELD_BENCH_SCHEMA_V1: &str = "mantle.storeld-bench.v1";

/// Options controlling `storeld` assembly and C loader code generation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StoreldEmitOptions {
    pub arch: Elf64TargetArch,
    pub origin_relative: bool,
    pub origin_base_dir: Option<PathBuf>,
    pub out_asm: PathBuf,
    pub out_c_loader: PathBuf,
    pub stamp_binary: Option<PathBuf>,
}

/// Generated in-memory `storeld` codegen bundle.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GeneratedStoreldBundle {
    pub asm_source: String,
    pub c_loader_source: String,
    pub library_paths: Vec<String>,
    pub library_count: usize,
    pub symbol_count: usize,
}

/// Structured JSON receipt emitted by `mantle elf storeld-emit --json`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct StoreldEmitReport {
    pub schema: String,
    pub arch: Elf64TargetArch,
    pub origin_relative: bool,
    pub library_count: usize,
    pub base_pointer_slots: usize,
    pub symbol_count: usize,
    pub per_symbol_got_slots: usize,
    pub per_symbol_dlsym_calls: usize,
    pub out_asm: PathBuf,
    pub out_c_loader: PathBuf,
    pub library_paths: Vec<String>,
    pub stamp_section: Option<String>,
    pub stamp_report: Option<ElfStampReport>,
}

/// Structured JSON report emitted by `mantle elf storeld-bench --json`.
#[derive(Clone, Debug, Serialize)]
pub struct StoreldBenchReport {
    pub schema: String,
    pub arch: Elf64TargetArch,
    pub synthetic: bool,
    pub library_count: usize,
    pub base_pointer_slots: usize,
    pub symbol_count: usize,
    pub per_symbol_got_slots: usize,
    pub per_symbol_dlsym_calls: usize,
    pub codegen_elapsed_us: u128,
    pub live_run: Option<StoreldLiveBenchMetrics>,
}

/// Live execution benchmark metrics comparing `storeld` (`O(L)`) vs per-symbol
/// dynamic resolution (`O(S)`).
#[derive(Clone, Debug, Serialize)]
pub struct StoreldLiveBenchMetrics {
    pub iterations: usize,
    pub storeld_checksum: i64,
    pub baseline_checksum: i64,
    pub storeld_exec_us: u128,
    pub baseline_exec_us: u128,
    pub speedup_ratio: f64,
}

/// Generates the `.s` assembly trampolines and `loader.c` runtime constructor
/// in memory from a pre-resolved [`StoreldTable`].
pub fn generate_storeld_bundle(
    table: &StoreldTable,
    arch: Elf64TargetArch,
    origin_relative: bool,
    origin_base_dir: Option<&Path>,
) -> Result<GeneratedStoreldBundle, RunError> {
    let mut resolved_paths = Vec::with_capacity(table.libraries.len());
    for lib in &table.libraries {
        let p = if origin_relative {
            format_origin_relative_library_path(&lib.store_path, origin_base_dir)
        } else {
            lib.store_path.clone()
        };
        resolved_paths.push(p);
    }

    let asm_source = render_storeld_asm(table, arch)?;
    let c_loader_source = render_storeld_c_loader(&resolved_paths, origin_relative)?;

    Ok(GeneratedStoreldBundle {
        asm_source,
        c_loader_source,
        library_paths: resolved_paths,
        library_count: table.libraries.len(),
        symbol_count: table.symbol_count,
    })
}

/// Builds a [`StoreldTable`] from `--lib <so_path>...` and/or `--elf <binary>`
/// (using [`build_storeld_table_for_elf64`] when an ELF binary is supplied),
/// writes the emitted `.s` and `loader.c` artifacts to disk, and optionally
/// stamps `.note.mantle.storeld` into `--stamp-binary`.
pub fn emit_storeld_from_inputs(
    lib_paths: &[PathBuf],
    elf_binary: Option<&Path>,
    store_prefix: &str,
    opts: &StoreldEmitOptions,
) -> Result<StoreldEmitReport, RunError> {
    if lib_paths.is_empty() && elf_binary.is_none() {
        return Err(RunError::Build(
            "storeld-emit requires at least one --lib <SO_PATH> or --elf <BINARY>".to_string(),
        ));
    }

    let table = if !lib_paths.is_empty() {
        build_storeld_table_for_libraries(lib_paths, store_prefix)?
    } else {
        let elf_path =
            elf_binary.ok_or_else(|| RunError::Build("storeld-emit missing ELF binary input".to_string()))?;
        build_storeld_table_for_elf64(elf_path, store_prefix)?
    };

    emit_storeld_table(&table, opts)
}

/// Writes `.s` assembly + `loader.c` for an existing [`StoreldTable`] and
/// optionally stamps `.note.mantle.storeld` into `opts.stamp_binary`.
pub fn emit_storeld_table(table: &StoreldTable, opts: &StoreldEmitOptions) -> Result<StoreldEmitReport, RunError> {
    let inferred_base = opts.origin_base_dir.as_deref().or_else(|| opts.stamp_binary.as_deref().and_then(Path::parent));

    let bundle = generate_storeld_bundle(table, opts.arch, opts.origin_relative, inferred_base)?;

    if let Some(parent) = opts.out_asm.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|err| {
            RunError::Internal(format!("failed to create output directory for {}: {err}", opts.out_asm.display()))
        })?;
    }
    fs::write(&opts.out_asm, &bundle.asm_source).map_err(|err| {
        RunError::Internal(format!("failed to write storeld assembly {}: {err}", opts.out_asm.display()))
    })?;

    if let Some(parent) = opts.out_c_loader.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|err| {
            RunError::Internal(format!("failed to create output directory for {}: {err}", opts.out_c_loader.display()))
        })?;
    }
    fs::write(&opts.out_c_loader, &bundle.c_loader_source).map_err(|err| {
        RunError::Internal(format!("failed to write storeld C loader {}: {err}", opts.out_c_loader.display()))
    })?;

    let (stamp_section, stamp_report) = if let Some(ref binary_path) = opts.stamp_binary {
        let note_json = serde_json::to_vec(table)
            .map_err(|err| RunError::Internal(format!("failed to serialize storeld note JSON: {err}")))?;
        let report = stamp_elf_storeld_note_constant_memory(binary_path, &note_json)?;
        (Some(STORELD_SECTION_NAME.to_string()), Some(report))
    } else {
        (None, None)
    };

    Ok(StoreldEmitReport {
        schema: STORELD_EMIT_SCHEMA_V1.to_string(),
        arch: opts.arch,
        origin_relative: opts.origin_relative,
        library_count: bundle.library_count,
        base_pointer_slots: bundle.library_count,
        symbol_count: bundle.symbol_count,
        per_symbol_got_slots: 0,
        per_symbol_dlsym_calls: 0,
        out_asm: opts.out_asm.clone(),
        out_c_loader: opts.out_c_loader.clone(),
        library_paths: bundle.library_paths,
        stamp_section,
        stamp_report,
    })
}

/// Runs `mantle elf storeld-bench`, benchmarking `O(store paths)` codegen and
/// optionally compiling & executing a live `storeld` vs `dlsym` comparison.
pub fn run_storeld_bench(
    lib_paths: &[PathBuf],
    arch: Elf64TargetArch,
    store_prefix: &str,
    synthetic_libs: usize,
    symbols_per_lib: usize,
    iterations: usize,
    run_live: bool,
) -> Result<StoreldBenchReport, RunError> {
    if !lib_paths.is_empty() && !run_live {
        let t0 = Instant::now();
        let table = build_storeld_table_for_libraries(lib_paths, store_prefix)?;
        let bundle = generate_storeld_bundle(&table, arch, false, None)?;
        let elapsed_us = t0.elapsed().as_micros();
        return Ok(StoreldBenchReport {
            schema: STORELD_BENCH_SCHEMA_V1.to_string(),
            arch,
            synthetic: false,
            library_count: bundle.library_count,
            base_pointer_slots: bundle.library_count,
            symbol_count: bundle.symbol_count,
            per_symbol_got_slots: 0,
            per_symbol_dlsym_calls: 0,
            codegen_elapsed_us: elapsed_us,
            live_run: None,
        });
    }

    let num_libs = synthetic_libs.max(1);
    let syms_per_lib = symbols_per_lib.max(1);
    let iters = iterations.max(1);

    let temp = tempfile::tempdir()
        .map_err(|err| RunError::Internal(format!("failed to create storeld-bench tempdir: {err}")))?;

    let mut built_libs = Vec::with_capacity(num_libs);
    let mut all_sym_names = Vec::with_capacity(num_libs * syms_per_lib);

    for lib_idx in 0..num_libs {
        let c_path = temp.path().join(format!("libbench_{lib_idx}.c"));
        let so_path = temp.path().join(format!("libbench_{lib_idx}.so"));
        let mut src = String::new();
        for sym_idx in 0..syms_per_lib {
            let fn_name = format!("storeld_bench_fn_{lib_idx}_{sym_idx}");
            let addend = (lib_idx * 1000 + sym_idx + 1) as i64;
            let _ = writeln!(src, "long long {fn_name}(long long x) {{ return x + {addend}LL; }}");
            all_sym_names.push((lib_idx, fn_name));
        }
        fs::write(&c_path, src)
            .map_err(|err| RunError::Internal(format!("failed to write bench lib C source: {err}")))?;
        invoke_cc(&[
            "-O2",
            "-shared",
            "-fPIC",
            "-o",
            so_path.to_str().unwrap_or_default(),
            c_path.to_str().unwrap_or_default(),
        ])?;
        built_libs.push(so_path);
    }

    let t0 = Instant::now();
    let table = build_storeld_table_for_libraries(&built_libs, store_prefix)?;
    let asm_path = temp.path().join("storeld_trampolines.s");
    let loader_path = temp.path().join("storeld_loader.c");
    let opts = StoreldEmitOptions {
        arch,
        origin_relative: false,
        origin_base_dir: None,
        out_asm: asm_path.clone(),
        out_c_loader: loader_path.clone(),
        stamp_binary: None,
    };
    let report = emit_storeld_table(&table, &opts)?;
    let codegen_elapsed_us = t0.elapsed().as_micros();

    let live_run = if arch == host_elf64_arch() {
        Some(run_live_storeld_vs_dlsym_bench(
            temp.path(),
            &built_libs,
            &all_sym_names,
            &asm_path,
            &loader_path,
            iters,
        )?)
    } else {
        None
    };

    Ok(StoreldBenchReport {
        schema: STORELD_BENCH_SCHEMA_V1.to_string(),
        arch,
        synthetic: true,
        library_count: report.library_count,
        base_pointer_slots: report.base_pointer_slots,
        symbol_count: report.symbol_count,
        per_symbol_got_slots: 0,
        per_symbol_dlsym_calls: 0,
        codegen_elapsed_us,
        live_run,
    })
}

/// Returns the host's native [`Elf64TargetArch`].
pub const fn host_elf64_arch() -> Elf64TargetArch {
    #[cfg(target_arch = "aarch64")]
    {
        Elf64TargetArch::Aarch64
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        Elf64TargetArch::X86_64
    }
}

// ---------------------------------------------------------------------------
// Internal assembly & C loader rendering
// ---------------------------------------------------------------------------

fn render_storeld_asm(table: &StoreldTable, arch: Elf64TargetArch) -> Result<String, RunError> {
    let mut out = String::new();
    let _ = writeln!(out, "/* Generated by mantle storeld-codegen (mantle.storeld-asm.v1) */");
    let _ = writeln!(
        out,
        "/* arch={} libraries={} base_slots={} symbols={} per_symbol_got_slots=0 */",
        arch.as_str(),
        table.libraries.len(),
        table.libraries.len(),
        table.symbol_count
    );

    if arch == Elf64TargetArch::X86_64 {
        let _ = writeln!(out, ".intel_syntax noprefix");
    }

    let _ = writeln!(out, ".section .bss");
    let _ = writeln!(out, ".p2align 3");
    for idx in 0..table.libraries.len() {
        let slot = format!("__storeld_base_{idx}");
        let _ = writeln!(out, ".globl {slot}");
        let _ = writeln!(out, ".hidden {slot}");
        let _ = writeln!(out, ".type {slot}, @object");
        let _ = writeln!(out, ".size {slot}, 8");
        let _ = writeln!(out, "{slot}:");
        let _ = writeln!(out, "    .zero 8");
    }

    let _ = writeln!(out);
    let _ = writeln!(out, ".section .text");
    for (lib_idx, lib) in table.libraries.iter().enumerate() {
        let slot = format!("__storeld_base_{lib_idx}");
        for (sym_name, &offset) in &lib.symbols {
            validate_asm_symbol_name(sym_name)?;
            match arch {
                Elf64TargetArch::X86_64 => {
                    let _ = writeln!(out, ".globl {sym_name}");
                    let _ = writeln!(out, ".type {sym_name}, @function");
                    let _ = writeln!(out, ".p2align 4");
                    let _ = writeln!(out, "{sym_name}:");
                    let _ = writeln!(out, "    mov r11, [rip + {slot}]");
                    if offset <= 0x7fff_ffff {
                        let _ = writeln!(out, "    add r11, {offset:#x}");
                    } else {
                        let _ = writeln!(out, "    movabs r10, {offset:#x}");
                        let _ = writeln!(out, "    add r11, r10");
                    }
                    let _ = writeln!(out, "    jmp r11");
                    let _ = writeln!(out, ".size {sym_name}, . - {sym_name}");
                }
                Elf64TargetArch::Aarch64 => {
                    let _ = writeln!(out, ".globl {sym_name}");
                    let _ = writeln!(out, ".type {sym_name}, @function");
                    let _ = writeln!(out, ".p2align 2");
                    let _ = writeln!(out, "{sym_name}:");
                    let _ = writeln!(out, "    adrp x16, {slot}");
                    let _ = writeln!(out, "    ldr x16, [x16, :lo12:{slot}]");
                    if offset <= 4095 {
                        let _ = writeln!(out, "    add x16, x16, #{offset:#x}");
                    } else {
                        emit_aarch64_wide_offset(&mut out, offset);
                        let _ = writeln!(out, "    add x16, x16, x17");
                    }
                    let _ = writeln!(out, "    br x16");
                    let _ = writeln!(out, ".size {sym_name}, . - {sym_name}");
                }
            }
        }
    }

    let _ = writeln!(out);
    let _ = writeln!(out, ".section .note.GNU-stack,\"\",@progbits");
    Ok(out)
}

fn emit_aarch64_wide_offset(out: &mut String, offset: u64) {
    let chunk0 = offset & 0xffff;
    let chunk1 = (offset >> 16) & 0xffff;
    let chunk2 = (offset >> 32) & 0xffff;
    let chunk3 = (offset >> 48) & 0xffff;
    let _ = writeln!(out, "    movz x17, #{chunk0:#x}");
    if chunk1 != 0 {
        let _ = writeln!(out, "    movk x17, #{chunk1:#x}, lsl #16");
    }
    if chunk2 != 0 {
        let _ = writeln!(out, "    movk x17, #{chunk2:#x}, lsl #32");
    }
    if chunk3 != 0 {
        let _ = writeln!(out, "    movk x17, #{chunk3:#x}, lsl #48");
    }
}

fn render_storeld_c_loader(library_paths: &[String], origin_relative: bool) -> Result<String, RunError> {
    let mut out = String::new();
    let count = library_paths.len();

    let _ = writeln!(out, "/* Generated by mantle storeld-codegen: O(store paths) runtime loader */");
    let _ = writeln!(out, "#define _GNU_SOURCE");
    let _ = writeln!(out, "#include <dlfcn.h>");
    let _ = writeln!(out, "#include <limits.h>");
    let _ = writeln!(out, "#include <link.h>");
    let _ = writeln!(out, "#include <stdint.h>");
    let _ = writeln!(out, "#include <stdio.h>");
    let _ = writeln!(out, "#include <stdlib.h>");
    let _ = writeln!(out, "#include <string.h>");
    let _ = writeln!(out, "#include <sys/stat.h>");
    let _ = writeln!(out, "#include <unistd.h>");
    let _ = writeln!(out);

    for idx in 0..count {
        let _ = writeln!(out, "extern uintptr_t __storeld_base_{idx} __attribute__((visibility(\"hidden\")));");
    }
    let _ = writeln!(out);

    if count == 0 {
        let _ = writeln!(out, "__attribute__((constructor))");
        let _ = writeln!(out, "static void __storeld_init(void) {{}}");
        return Ok(out);
    }

    let _ = writeln!(out, "#define STORELD_LIB_COUNT {count}");
    let _ = writeln!(out);
    let _ = writeln!(out, "static uintptr_t *const __storeld_slots[STORELD_LIB_COUNT] = {{");
    for idx in 0..count {
        let _ = writeln!(out, "    &__storeld_base_{idx},");
    }
    let _ = writeln!(out, "}};");
    let _ = writeln!(out);

    let _ = writeln!(out, "static const char *const __storeld_paths[STORELD_LIB_COUNT] = {{");
    for path in library_paths {
        let escaped = escape_c_string(path);
        let _ = writeln!(out, "    \"{escaped}\",");
    }
    let _ = writeln!(out, "}};");
    let _ = writeln!(out);

    let _ = writeln!(
        out,
        r#"struct __storeld_target {{
    char resolved[PATH_MAX];
    dev_t dev;
    ino_t ino;
    int has_stat;
    int found;
}};

struct __storeld_ctx {{
    struct __storeld_target targets[STORELD_LIB_COUNT];
    size_t remaining;
}};

static int __storeld_phdr_cb(struct dl_phdr_info *info, size_t size, void *data) {{
    (void)size;
    struct __storeld_ctx *ctx = (struct __storeld_ctx *)data;
    if (info->dlpi_name == NULL || info->dlpi_name[0] == '\0') {{
        return 0;
    }}

    struct stat cand_st;
    int cand_has_stat = 0;

    for (size_t i = 0; i < STORELD_LIB_COUNT; ++i) {{
        if (ctx->targets[i].found) {{
            continue;
        }}
        int matched = (strcmp(info->dlpi_name, ctx->targets[i].resolved) == 0);
        if (!matched && ctx->targets[i].has_stat) {{
            if (!cand_has_stat) {{
                cand_has_stat = (stat(info->dlpi_name, &cand_st) == 0) ? 1 : -1;
            }}
            if (cand_has_stat == 1
                && cand_st.st_dev == ctx->targets[i].dev
                && cand_st.st_ino == ctx->targets[i].ino) {{
                matched = 1;
            }}
        }}
        if (matched) {{
            *__storeld_slots[i] = (uintptr_t)info->dlpi_addr;
            ctx->targets[i].found = 1;
            if (ctx->remaining > 0) {{
                ctx->remaining -= 1;
            }}
            if (ctx->remaining == 0) {{
                return 1;
            }}
        }}
    }}
    return 0;
}}"#
    );
    let _ = writeln!(out);

    if origin_relative {
        let _ = writeln!(
            out,
            r#"static void __storeld_resolve_origin_dir(char *buf, size_t cap) {{
    ssize_t n = readlink("/proc/self/exe", buf, cap - 1);
    if (n <= 0 || (size_t)n >= cap) {{
        fprintf(stderr, "storeld: failed to read /proc/self/exe for $ORIGIN resolution\n");
        abort();
    }}
    buf[n] = '\0';
    char *slash = strrchr(buf, '/');
    if (slash == NULL) {{
        fprintf(stderr, "storeld: /proc/self/exe has no directory separator\n");
        abort();
    }}
    if (slash == buf) {{
        buf[1] = '\0';
    }} else {{
        *slash = '\0';
    }}
}}

static void __storeld_expand_path(const char *origin_dir, const char *tpl, char *dst, size_t cap) {{
    const char *prefix = "$ORIGIN";
    const size_t prefix_len = 7;
    if (strncmp(tpl, prefix, prefix_len) == 0 && (tpl[prefix_len] == '/' || tpl[prefix_len] == '\0')) {{
        int written = snprintf(dst, cap, "%s%s", origin_dir, tpl + prefix_len);
        if (written < 0 || (size_t)written >= cap) {{
            fprintf(stderr, "storeld: expanded $ORIGIN library path exceeds PATH_MAX\n");
            abort();
        }}
    }} else {{
        int written = snprintf(dst, cap, "%s", tpl);
        if (written < 0 || (size_t)written >= cap) {{
            fprintf(stderr, "storeld: library path exceeds PATH_MAX\n");
            abort();
        }}
    }}
}}"#
        );
        let _ = writeln!(out);
    }

    let _ = writeln!(out, "__attribute__((constructor))");
    let _ = writeln!(out, "static void __storeld_init(void) {{");
    let _ = writeln!(out, "    struct __storeld_ctx ctx;");
    let _ = writeln!(out, "    memset(&ctx, 0, sizeof(ctx));");
    let _ = writeln!(out, "    ctx.remaining = STORELD_LIB_COUNT;");
    if origin_relative {
        let _ = writeln!(out, "    char origin_dir[PATH_MAX];");
        let _ = writeln!(out, "    __storeld_resolve_origin_dir(origin_dir, sizeof(origin_dir));");
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "    for (size_t i = 0; i < STORELD_LIB_COUNT; ++i) {{");
    if origin_relative {
        let _ = writeln!(out, "        char expanded[PATH_MAX];");
        let _ =
            writeln!(out, "        __storeld_expand_path(origin_dir, __storeld_paths[i], expanded, sizeof(expanded));");
        let _ = writeln!(out, "        const char *candidate = expanded;");
    } else {
        let _ = writeln!(out, "        const char *candidate = __storeld_paths[i];");
    }
    let _ = writeln!(out, "        char canon[PATH_MAX];");
    let _ = writeln!(out, "        const char *open_path = (realpath(candidate, canon) != NULL) ? canon : candidate;");
    let _ = writeln!(
        out,
        "        int written = snprintf(ctx.targets[i].resolved, sizeof(ctx.targets[i].resolved), \"%s\", open_path);"
    );
    let _ = writeln!(out, "        if (written < 0 || (size_t)written >= sizeof(ctx.targets[i].resolved)) {{");
    let _ = writeln!(out, "            fprintf(stderr, \"storeld: library path overflow for slot %zu\\n\", i);");
    let _ = writeln!(out, "            abort();");
    let _ = writeln!(out, "        }}");
    let _ = writeln!(out, "        struct stat st;");
    let _ = writeln!(out, "        if (stat(ctx.targets[i].resolved, &st) == 0) {{");
    let _ = writeln!(out, "            ctx.targets[i].dev = st.st_dev;");
    let _ = writeln!(out, "            ctx.targets[i].ino = st.st_ino;");
    let _ = writeln!(out, "            ctx.targets[i].has_stat = 1;");
    let _ = writeln!(out, "        }}");
    let _ = writeln!(out, "        void *handle = dlopen(ctx.targets[i].resolved, RTLD_NOW | RTLD_LOCAL);");
    let _ = writeln!(out, "        if (handle == NULL) {{");
    let _ = writeln!(
        out,
        "            fprintf(stderr, \"storeld: dlopen(%s) failed: %s\\n\", ctx.targets[i].resolved, dlerror());"
    );
    let _ = writeln!(out, "            abort();");
    let _ = writeln!(out, "        }}");
    let _ = writeln!(out, "    }}");
    let _ = writeln!(out);
    let _ = writeln!(out, "    dl_iterate_phdr(__storeld_phdr_cb, &ctx);");
    let _ = writeln!(out, "    if (ctx.remaining != 0) {{");
    let _ = writeln!(
        out,
        "        fprintf(stderr, \"storeld: failed to resolve %zu library base address(es) via dl_iterate_phdr\\n\", ctx.remaining);"
    );
    let _ = writeln!(out, "        abort();");
    let _ = writeln!(out, "    }}");
    let _ = writeln!(out, "}}");

    Ok(out)
}

fn format_origin_relative_library_path(raw_path: &str, origin_base_dir: Option<&Path>) -> String {
    if raw_path.starts_with("$ORIGIN/") || raw_path.starts_with("${ORIGIN}/") {
        return raw_path.replace("${ORIGIN}", "$ORIGIN");
    }
    if let Some(base_dir) = origin_base_dir
        && let Some(rel) = relative_path_between(base_dir, Path::new(raw_path))
    {
        return format!("$ORIGIN/{rel}");
    }
    for prefix in ["/nix/store/", "/mantle/store/"] {
        if let Some(rest) = raw_path.strip_prefix(prefix) {
            return format!("$ORIGIN/../../{rest}");
        }
    }
    let file_name = Path::new(raw_path)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| raw_path.to_string());
    format!("$ORIGIN/{file_name}")
}

fn relative_path_between(from_dir: &Path, to_file: &Path) -> Option<String> {
    let from_norm = normalize_lexical_components(from_dir);
    let to_norm = normalize_lexical_components(to_file);
    if from_norm.is_empty() || to_norm.is_empty() {
        return None;
    }
    let mut common = 0usize;
    while common < from_norm.len() && common < to_norm.len() && from_norm[common] == to_norm[common] {
        common += 1;
    }
    if common == 0 {
        return None;
    }
    let mut parts: Vec<String> = Vec::new();
    for _ in common..from_norm.len() {
        parts.push("..".to_string());
    }
    for seg in &to_norm[common..] {
        parts.push(seg.clone());
    }
    Some(parts.join("/"))
}

fn normalize_lexical_components(path: &Path) -> Vec<String> {
    let mut parts = Vec::new();
    for comp in path.components() {
        match comp {
            Component::RootDir => parts.push("/".to_string()),
            Component::Normal(os) => parts.push(os.to_string_lossy().into_owned()),
            Component::ParentDir => {
                if parts.len() > 1 {
                    parts.pop();
                }
            }
            Component::CurDir | Component::Prefix(_) => {}
        }
    }
    parts
}

fn validate_asm_symbol_name(name: &str) -> Result<(), RunError> {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return Err(RunError::Internal("empty storeld symbol name".to_string()));
    };
    if !(first.is_ascii_alphabetic() || first == b'_') || !bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err(RunError::Internal(format!("unsafe storeld assembly symbol name: {name:?}")));
    }
    Ok(())
}

fn escape_c_string(raw: &str) -> String {
    let mut escaped = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            c => escaped.push(c),
        }
    }
    escaped
}

fn invoke_cc(args: &[&str]) -> Result<(), RunError> {
    let output = Command::new("cc")
        .args(args)
        .output()
        .map_err(|err| RunError::Internal(format!("failed to invoke C compiler `cc`: {err}")))?;
    if !output.status.success() {
        return Err(RunError::Internal(format!(
            "cc {:?} failed (status={:?}): {}",
            args,
            output.status,
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(())
}

fn run_live_storeld_vs_dlsym_bench(
    dir: &Path,
    libs: &[PathBuf],
    syms: &[(usize, String)],
    asm_path: &Path,
    loader_path: &Path,
    iterations: usize,
) -> Result<StoreldLiveBenchMetrics, RunError> {
    // 1. Build storeld caller binary (NO -lbench, direct trampoline calls!).
    let storeld_main_c = dir.join("bench_storeld_main.c");
    let storeld_bin = dir.join("bench_storeld_bin");
    let mut s_src = String::from("#include <stdio.h>\n");
    for (_, name) in syms {
        let _ = writeln!(s_src, "extern long long {name}(long long x);");
    }
    let _ = writeln!(s_src, "int main(void) {{");
    let _ = writeln!(s_src, "    long long acc = 0;");
    let _ = writeln!(s_src, "    for (int it = 0; it < {iterations}; ++it) {{");
    for (_, name) in syms {
        let _ = writeln!(s_src, "        acc = {name}(acc);");
    }
    let _ = writeln!(s_src, "    }}");
    let _ = writeln!(s_src, "    printf(\"%lld\\n\", acc);");
    let _ = writeln!(s_src, "    return 0;");
    let _ = writeln!(s_src, "}}");
    fs::write(&storeld_main_c, s_src)
        .map_err(|err| RunError::Internal(format!("failed to write storeld bench main: {err}")))?;
    invoke_cc(&[
        "-O2",
        "-o",
        storeld_bin.to_str().unwrap_or_default(),
        storeld_main_c.to_str().unwrap_or_default(),
        loader_path.to_str().unwrap_or_default(),
        asm_path.to_str().unwrap_or_default(),
        "-ldl",
    ])?;

    // 2. Build baseline caller binary using per-symbol dlsym (O(S)).
    let base_main_c = dir.join("bench_dlsym_main.c");
    let base_bin = dir.join("bench_dlsym_bin");
    let mut b_src = String::from(
        "#include <dlfcn.h>\n#include <stdio.h>\n#include <stdlib.h>\ntypedef long long (*fn_t)(long long);\nint main(void) {\n",
    );
    for (idx, lib) in libs.iter().enumerate() {
        let esc = escape_c_string(&lib.to_string_lossy());
        let _ = writeln!(b_src, "    void *h_{idx} = dlopen(\"{esc}\", RTLD_NOW | RTLD_LOCAL); if (!h_{idx}) abort();");
    }
    let _ = writeln!(b_src, "    fn_t fns[{}];", syms.len());
    for (slot, (lib_idx, name)) in syms.iter().enumerate() {
        let _ = writeln!(b_src, "    fns[{slot}] = (fn_t)dlsym(h_{lib_idx}, \"{name}\"); if (!fns[{slot}]) abort();");
    }
    let _ = writeln!(b_src, "    long long acc = 0;");
    let _ = writeln!(b_src, "    for (int it = 0; it < {iterations}; ++it) {{");
    for slot in 0..syms.len() {
        let _ = writeln!(b_src, "        acc = fns[{slot}](acc);");
    }
    let _ = writeln!(b_src, "    }}");
    let _ = writeln!(b_src, "    printf(\"%lld\\n\", acc);");
    let _ = writeln!(b_src, "    return 0;");
    let _ = writeln!(b_src, "}}");
    fs::write(&base_main_c, b_src)
        .map_err(|err| RunError::Internal(format!("failed to write baseline bench main: {err}")))?;
    invoke_cc(&[
        "-O2",
        "-o",
        base_bin.to_str().unwrap_or_default(),
        base_main_c.to_str().unwrap_or_default(),
        "-ldl",
    ])?;

    let t_storeld = Instant::now();
    let out_storeld = Command::new(&storeld_bin)
        .output()
        .map_err(|err| RunError::Internal(format!("failed to execute storeld bench binary: {err}")))?;
    let storeld_exec_us = t_storeld.elapsed().as_micros();
    if !out_storeld.status.success() {
        return Err(RunError::Internal(format!(
            "storeld bench binary failed: {}",
            String::from_utf8_lossy(&out_storeld.stderr)
        )));
    }
    let storeld_checksum: i64 = String::from_utf8_lossy(&out_storeld.stdout)
        .trim()
        .parse()
        .map_err(|err| RunError::Internal(format!("invalid storeld bench checksum output: {err}")))?;

    let t_base = Instant::now();
    let out_base = Command::new(&base_bin)
        .output()
        .map_err(|err| RunError::Internal(format!("failed to execute baseline bench binary: {err}")))?;
    let baseline_exec_us = t_base.elapsed().as_micros();
    if !out_base.status.success() {
        return Err(RunError::Internal(format!(
            "baseline bench binary failed: {}",
            String::from_utf8_lossy(&out_base.stderr)
        )));
    }
    let baseline_checksum: i64 = String::from_utf8_lossy(&out_base.stdout)
        .trim()
        .parse()
        .map_err(|err| RunError::Internal(format!("invalid baseline bench checksum output: {err}")))?;

    if storeld_checksum != baseline_checksum {
        return Err(RunError::Internal(format!(
            "storeld bench checksum mismatch: storeld={storeld_checksum} != baseline={baseline_checksum}"
        )));
    }

    let speedup_ratio = if storeld_exec_us == 0 {
        1.0
    } else {
        (baseline_exec_us as f64) / (storeld_exec_us as f64)
    };

    Ok(StoreldLiveBenchMetrics {
        iterations,
        storeld_checksum,
        baseline_checksum,
        storeld_exec_us,
        baseline_exec_us,
        speedup_ratio,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::elf_shrinkwrap::STORELD_SCHEMA_V1;
    use crate::elf_shrinkwrap::StoreldLibraryEntry;
    use crate::elf_shrinkwrap::read_elf_storeld_note_constant_memory;

    #[test]
    fn aarch64_and_x86_64_asm_codegen_emit_only_l_base_slots_and_handle_wide_offsets() {
        let mut syms = BTreeMap::new();
        syms.insert("small_fn".to_string(), 0x240);
        syms.insert("wide_fn".to_string(), 0x12_3456);
        let table = StoreldTable {
            schema: STORELD_SCHEMA_V1.to_string(),
            libraries: vec![StoreldLibraryEntry {
                store_path: "/mantle/store/aaaa1111aaaa1111aaaa1111aaaa1111-demo/lib/libdemo.so".to_string(),
                store_hash: "aaaa1111aaaa1111aaaa1111aaaa1111".to_string(),
                symbols: syms,
            }],
            symbol_count: 2,
        };

        let arm_bundle =
            generate_storeld_bundle(&table, Elf64TargetArch::Aarch64, true, None).expect("aarch64 codegen");
        assert_eq!(arm_bundle.library_count, 1);
        assert_eq!(arm_bundle.symbol_count, 2);
        assert!(arm_bundle.asm_source.contains("adrp x16, __storeld_base_0"));
        assert!(arm_bundle.asm_source.contains("ldr x16, [x16, :lo12:__storeld_base_0]"));
        assert!(arm_bundle.asm_source.contains("add x16, x16, #0x240"));
        assert!(arm_bundle.asm_source.contains("movz x17, #0x3456"));
        assert!(arm_bundle.asm_source.contains("movk x17, #0x12, lsl #16"));
        assert!(arm_bundle.asm_source.contains("add x16, x16, x17"));
        assert!(arm_bundle.asm_source.contains("br x16"));
        assert!(!arm_bundle.asm_source.contains("__storeld_base_1"));
        assert!(!arm_bundle.c_loader_source.contains("dlsym("));
        assert!(arm_bundle.c_loader_source.contains("dl_iterate_phdr("));
        assert!(arm_bundle.c_loader_source.contains("/proc/self/exe"));
        assert!(
            arm_bundle
                .c_loader_source
                .contains("$ORIGIN/../../aaaa1111aaaa1111aaaa1111aaaa1111-demo/lib/libdemo.so")
        );

        let x86_bundle = generate_storeld_bundle(&table, Elf64TargetArch::X86_64, false, None).expect("x86_64 codegen");
        assert!(x86_bundle.asm_source.contains("mov r11, [rip + __storeld_base_0]"));
        assert!(x86_bundle.asm_source.contains("add r11, 0x240"));
        assert!(x86_bundle.asm_source.contains("add r11, 0x123456"));
        assert!(x86_bundle.asm_source.contains("jmp r11"));
        assert!(!x86_bundle.c_loader_source.contains("dlsym("));
    }

    #[test]
    fn end_to_end_storeld_real_so_compiles_executes_stamps_note_and_resolves_origin_across_two_dirs() {
        let temp = tempfile::tempdir().expect("tempdir");

        // Directory A: <dir_a>/lib/libmathdemo.so + <dir_a>/bin/caller
        let dir_a = temp.path().join("store_a");
        let dir_a_lib = dir_a.join("lib");
        let dir_a_bin = dir_a.join("bin");
        fs::create_dir_all(&dir_a_lib).expect("mkdir a/lib");
        fs::create_dir_all(&dir_a_bin).expect("mkdir a/bin");

        let lib1_c = temp.path().join("libmathdemo.c");
        let lib1_so = dir_a_lib.join("libmathdemo.so");
        fs::write(
            &lib1_c,
            r#"
long long storeld_add(long long a, long long b) { return a + b; }
long long storeld_mul(long long a, long long b) { return a * b; }
"#,
        )
        .expect("write lib1");
        invoke_cc(&[
            "-O2",
            "-shared",
            "-fPIC",
            "-o",
            lib1_so.to_str().expect("utf8"),
            lib1_c.to_str().expect("utf8"),
        ])
        .expect("compile libmathdemo.so");

        let lib2_c = temp.path().join("libmixdemo.c");
        let lib2_so = dir_a_lib.join("libmixdemo.so");
        fs::write(
            &lib2_c,
            r#"
long long storeld_mix(long long a, long long b, long long c) { return (a * 7) + (b * 13) - c; }
"#,
        )
        .expect("write lib2");
        invoke_cc(&[
            "-O2",
            "-shared",
            "-fPIC",
            "-o",
            lib2_so.to_str().expect("utf8"),
            lib2_c.to_str().expect("utf8"),
        ])
        .expect("compile libmixdemo.so");

        let asm_path = temp.path().join("stubs.s");
        let loader_path = temp.path().join("loader.c");
        let opts = StoreldEmitOptions {
            arch: host_elf64_arch(),
            origin_relative: true,
            origin_base_dir: Some(dir_a_bin.clone()),
            out_asm: asm_path.clone(),
            out_c_loader: loader_path.clone(),
            stamp_binary: None,
        };
        let emit_report = emit_storeld_from_inputs(&[lib1_so.clone(), lib2_so.clone()], None, "/mantle/store", &opts)
            .expect("emit storeld artifacts");

        assert_eq!(emit_report.library_count, 2);
        assert_eq!(emit_report.base_pointer_slots, 2);
        assert!(emit_report.symbol_count >= 3);
        assert_eq!(emit_report.per_symbol_got_slots, 0);
        assert_eq!(emit_report.per_symbol_dlsym_calls, 0);
        assert_eq!(emit_report.library_paths, vec![
            "$ORIGIN/../lib/libmathdemo.so".to_string(),
            "$ORIGIN/../lib/libmixdemo.so".to_string(),
        ]);

        let caller_c = temp.path().join("caller.c");
        fs::write(
            &caller_c,
            r#"
#include <stdio.h>
extern long long storeld_add(long long a, long long b);
extern long long storeld_mul(long long a, long long b);
extern long long storeld_mix(long long a, long long b, long long c);
int main(void) {
    long long s = storeld_add(19, 23);
    long long m = storeld_mul(6, 7);
    long long x = storeld_mix(10, 5, 3);
    printf("%lld,%lld,%lld\n", s, m, x);
    return 0;
}
"#,
        )
        .expect("write caller.c");

        let caller_a = dir_a_bin.join("caller");
        // Link ONLY caller.c + loader.c + stubs.s + -ldl (ZERO -lmathdemo / -lmixdemo!)
        invoke_cc(&[
            "-O2",
            "-o",
            caller_a.to_str().expect("utf8"),
            caller_c.to_str().expect("utf8"),
            loader_path.to_str().expect("utf8"),
            asm_path.to_str().expect("utf8"),
            "-ldl",
        ])
        .expect("compile & link storeld caller");

        // Stamp .note.mantle.storeld onto the compiled binary.
        let stamp_opts = StoreldEmitOptions {
            stamp_binary: Some(caller_a.clone()),
            ..opts
        };
        let stamped_report =
            emit_storeld_from_inputs(&[lib1_so.clone(), lib2_so.clone()], None, "/mantle/store", &stamp_opts)
                .expect("stamp .note.mantle.storeld");
        assert_eq!(stamped_report.stamp_section.as_deref(), Some(STORELD_SECTION_NAME));
        let note_bytes = read_elf_storeld_note_constant_memory(&caller_a)
            .expect("read storeld note")
            .expect("storeld note present");
        let parsed_note: serde_json::Value = serde_json::from_slice(&note_bytes).expect("valid storeld note JSON");
        assert_eq!(parsed_note["schema"], STORELD_SCHEMA_V1);

        // Execute in Directory A and verify exact return values: 19+23=42, 6*7=42, 10*7+5*13-3=132.
        let out_a = Command::new(&caller_a).output().expect("run caller in dir_a");
        assert!(out_a.status.success(), "caller_a failed: {}", String::from_utf8_lossy(&out_a.stderr));
        assert_eq!(String::from_utf8_lossy(&out_a.stdout).trim(), "42,42,132");

        // Copy the EXACT SAME UNMODIFIED binary + .so files into Directory B (completely different path),
        // then DELETE Directory A so it is impossible to accidentally load from Directory A!
        let dir_b = temp.path().join("completely_different_prefix_b");
        let dir_b_lib = dir_b.join("lib");
        let dir_b_bin = dir_b.join("bin");
        fs::create_dir_all(&dir_b_lib).expect("mkdir b/lib");
        fs::create_dir_all(&dir_b_bin).expect("mkdir b/bin");
        fs::copy(&lib1_so, dir_b_lib.join("libmathdemo.so")).expect("copy lib1");
        fs::copy(&lib2_so, dir_b_lib.join("libmixdemo.so")).expect("copy lib2");
        let caller_b = dir_b_bin.join("caller");
        fs::copy(&caller_a, &caller_b).expect("copy caller");

        fs::remove_dir_all(&dir_a).expect("delete dir_a to prove $ORIGIN isolation");

        let out_b = Command::new(&caller_b).output().expect("run caller in dir_b");
        assert!(
            out_b.status.success(),
            "caller_b failed after dir_a removal: {}",
            String::from_utf8_lossy(&out_b.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out_b.stdout).trim(), "42,42,132");
    }

    #[test]
    fn storeld_bench_runs_live_multi_library_comparison_with_matching_checksums() {
        let report = run_storeld_bench(&[], host_elf64_arch(), "/mantle/store", 2, 8, 200, true)
            .expect("live storeld bench should succeed");
        assert_eq!(report.schema, STORELD_BENCH_SCHEMA_V1);
        assert_eq!(report.library_count, 2);
        assert_eq!(report.base_pointer_slots, 2);
        assert_eq!(report.symbol_count, 16);
        assert_eq!(report.per_symbol_got_slots, 0);
        assert_eq!(report.per_symbol_dlsym_calls, 0);
        let live = report.live_run.expect("host live bench metrics present");
        assert_eq!(live.iterations, 200);
        assert_eq!(live.storeld_checksum, live.baseline_checksum);
        assert!(live.storeld_checksum > 0);
    }
}
