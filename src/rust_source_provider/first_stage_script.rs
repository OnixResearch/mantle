#![forbid(unsafe_code)]

//! Pure script generation, C runtime compat shims, and shell helpers for the mrustc first stage.

use super::*;

pub(super) fn full_source_host_tool_path(
    context: &FullSourceRustExecutionContext,
    role: FullSourceRustHostToolRole,
) -> Result<&Path, RustSourceProviderError> {
    let tool =
        context.host_tools.manifest.tools.iter().find(|tool| tool.role == role).ok_or_else(|| {
            RustSourceProviderError::Validate(format!("full-source host-tool role {role:?} is missing"))
        })?;
    let path = Path::new(&tool.path);
    if !path.is_absolute() {
        return Err(RustSourceProviderError::Validate(format!(
            "full-source host-tool role {role:?} path is not absolute"
        )));
    }
    Ok(path)
}

pub(super) fn full_source_busybox_applet_path(
    context: &FullSourceRustExecutionContext,
    applet: &str,
) -> Result<PathBuf, RustSourceProviderError> {
    let busybox = full_source_host_tool_path(context, FullSourceRustHostToolRole::Busybox)?;
    let parent = busybox.parent().ok_or_else(|| {
        RustSourceProviderError::Validate("full-source BusyBox path has no parent directory".to_string())
    })?;
    Ok(parent.join(applet))
}

pub(super) fn push_generated_script_shebang(
    script: &mut String,
    context: Option<&FullSourceRustExecutionContext>,
) -> Result<(), RustSourceProviderError> {
    if let Some(context) = context {
        let shell = full_source_busybox_applet_path(context, "sh")?;
        script.push_str("#!");
        script.push_str(&shell.display().to_string());
        script.push('\n');
    } else {
        script.push_str("#!/bin/sh\n");
    }
    Ok(())
}

struct ResolvedFullSourceToolPaths<'a> {
    make: &'a Path,
    cmake: &'a Path,
    python: &'a Path,
    perl: &'a Path,
    python_home: &'a Path,
    perl_library: PathBuf,
    busybox_dir: &'a Path,
    cmake_root: &'a Path,
    native_bin: PathBuf,
    controlled_path: String,
}

fn resolve_full_source_tool_paths(
    context: &FullSourceRustExecutionContext,
) -> Result<ResolvedFullSourceToolPaths<'_>, RustSourceProviderError> {
    let make = full_source_host_tool_path(context, FullSourceRustHostToolRole::Make)?;
    let cmake = full_source_host_tool_path(context, FullSourceRustHostToolRole::Cmake)?;
    let python = full_source_host_tool_path(context, FullSourceRustHostToolRole::Python)?;
    let perl = full_source_host_tool_path(context, FullSourceRustHostToolRole::Perl)?;
    let busybox = full_source_host_tool_path(context, FullSourceRustHostToolRole::Busybox)?;
    let busybox_dir = busybox
        .parent()
        .ok_or_else(|| RustSourceProviderError::Validate("full-source BusyBox path has no parent".to_string()))?;
    let make_dir = make
        .parent()
        .ok_or_else(|| RustSourceProviderError::Validate("full-source Make path has no parent".to_string()))?;
    let cmake_dir = cmake
        .parent()
        .ok_or_else(|| RustSourceProviderError::Validate("full-source CMake path has no parent".to_string()))?;
    let python_dir = python
        .parent()
        .ok_or_else(|| RustSourceProviderError::Validate("full-source Python path has no parent".to_string()))?;
    let perl_dir = perl
        .parent()
        .ok_or_else(|| RustSourceProviderError::Validate("full-source Perl path has no parent".to_string()))?;
    let python_home = python_dir.parent().ok_or_else(|| {
        RustSourceProviderError::Validate("full-source Python path has no installation root".to_string())
    })?;
    let perl_root = perl_dir.parent().ok_or_else(|| {
        RustSourceProviderError::Validate("full-source Perl path has no installation root".to_string())
    })?;
    let perl_library = perl_root.join(FULL_SOURCE_PERL_LIBRARY_RELATIVE_PATH);
    let cmake_root = cmake_dir.parent().ok_or_else(|| {
        RustSourceProviderError::Validate("full-source CMake path has no installation root".to_string())
    })?;
    let native_bin = context.native_provider_dir.join("bin");
    let controlled_path = [
        busybox_dir,
        make_dir,
        cmake_dir,
        python_dir,
        perl_dir,
        native_bin.as_path(),
    ]
    .iter()
    .map(|path| path.display().to_string())
    .collect::<Vec<_>>()
    .join(":");
    Ok(ResolvedFullSourceToolPaths {
        make,
        cmake,
        python,
        perl,
        python_home,
        perl_library,
        busybox_dir,
        cmake_root,
        native_bin,
        controlled_path,
    })
}

pub(super) fn push_full_source_tool_bindings(
    script: &mut String,
    context: &FullSourceRustExecutionContext,
) -> Result<(), RustSourceProviderError> {
    let tools = resolve_full_source_tool_paths(context)?;
    let zlib_header = tools.cmake_root.join("include/zlib.h");
    let zlib_library_dir = tools.cmake_root.join("lib");
    let linux_headers_include = context.linux_headers_root.join("include");
    let zlib_archive = zlib_library_dir.join("libz.a");
    let native_gcc = tools.native_bin.join("x86_64-linux-musl-gcc");
    let native_gxx = tools.native_bin.join("x86_64-linux-musl-g++");
    let native_ar = tools.native_bin.join("x86_64-linux-musl-ar");
    let native_ranlib = tools.native_bin.join("x86_64-linux-musl-ranlib");
    let assignments = [
        ("MAKE_PROGRAM", tools.make.display().to_string()),
        ("CMAKE_PROGRAM", tools.cmake.display().to_string()),
        ("MANTLE_PYTHON_PROGRAM", tools.python.display().to_string()),
        ("PERL_PROGRAM", tools.perl.display().to_string()),
        ("PYTHONHOME", tools.python_home.display().to_string()),
        ("PERL5LIB", tools.perl_library.display().to_string()),
        ("COPY_PROGRAM", tools.busybox_dir.join("cp").display().to_string()),
        ("SHELL_PROGRAM", tools.busybox_dir.join("sh").display().to_string()),
        ("CC_PROGRAM", native_gcc.display().to_string()),
        ("CXX_PROGRAM", native_gxx.display().to_string()),
        ("TARGET_CC_PROGRAM", native_gcc.display().to_string()),
        ("TARGET_CXX_PROGRAM", native_gxx.display().to_string()),
        ("TARGET_AR_PROGRAM", native_ar.display().to_string()),
        ("TARGET_RANLIB_PROGRAM", native_ranlib.display().to_string()),
        ("MANTLE_TARGET_CC", native_gcc.display().to_string()),
        ("MANTLE_TARGET_TOOLCHAIN_ROOT", context.native_provider_dir.display().to_string()),
        ("SOURCE_ROOT", context.native_provider_dir.display().to_string()),
        ("PATH", tools.controlled_path),
    ];
    script.push_str("MANTLE_FULL_SOURCE_BOUND=true\n");
    for (name, value) in assignments {
        push_fmt(script, format_args!("{name}={}\n", shell_quote(&value)));
    }
    script
        .push_str("SHELL=\"$SHELL_PROGRAM\"\nCONFIG_SHELL=\"$SHELL_PROGRAM\"\nGNUMAKEFLAGS=\"SHELL=$SHELL_PROGRAM\"\n");
    script.push_str("PKG_CONFIG_PROGRAM=\n");
    let library_assignments = [
        ("MANTLE_ZLIB_HEADER", zlib_header.display().to_string()),
        ("MANTLE_ZLIB_ARCHIVE", zlib_archive.display().to_string()),
        ("LIBRARY_PATH", zlib_library_dir.display().to_string()),
        ("ZLIB_CFLAGS", format!("-I{}", tools.cmake_root.join("include").display())),
        ("ZLIB_LIBS", zlib_archive.display().to_string()),
        ("MANTLE_LINUX_HEADERS_ROOT", context.linux_headers_root.display().to_string()),
        ("MANTLE_LINUX_HEADERS_CFLAGS", format!("-I{}", linux_headers_include.display())),
    ];
    for (name, value) in library_assignments {
        push_fmt(script, format_args!("{name}={}\n", shell_quote(&value)));
    }
    script.push_str("export PATH PYTHONHOME PERL5LIB LIBRARY_PATH MAKE_PROGRAM CMAKE_PROGRAM MANTLE_PYTHON_PROGRAM PERL_PROGRAM COPY_PROGRAM SHELL_PROGRAM SHELL CONFIG_SHELL GNUMAKEFLAGS CC_PROGRAM CXX_PROGRAM TARGET_CC_PROGRAM TARGET_CXX_PROGRAM TARGET_AR_PROGRAM TARGET_RANLIB_PROGRAM MANTLE_TARGET_CC MANTLE_TARGET_TOOLCHAIN_ROOT SOURCE_ROOT MANTLE_ZLIB_HEADER MANTLE_ZLIB_ARCHIVE ZLIB_CFLAGS ZLIB_LIBS MANTLE_LINUX_HEADERS_ROOT MANTLE_LINUX_HEADERS_CFLAGS\n");
    script
        .push_str("printf '%s\\n' 'using receipt-bound full-source Rust host tools with ambient discovery disabled'\n");
    Ok(())
}

pub(super) fn first_stage_boundary_script(
    boundary: &RustSourceProviderFirstStageBoundary,
) -> Result<String, RustSourceProviderError> {
    let build_sources = first_stage_build_sources(boundary)?;
    let patch_plan = first_stage_patch_plan(boundary)?;
    let mut script = String::new();
    push_generated_script_shebang(&mut script, boundary.full_source_context.as_ref())?;
    push_first_stage_script_header(&mut script, boundary, &build_sources, boundary.full_source_context.is_some());
    if let Some(context) = boundary.full_source_context.as_ref() {
        push_full_source_tool_bindings(&mut script, context)?;
    }
    push_first_stage_source_checks(&mut script, boundary);
    push_first_stage_env_scrub(&mut script);
    push_first_stage_tool_checks(&mut script, boundary.full_source_context.as_ref());
    push_first_stage_build_commands(&mut script, &patch_plan, boundary.full_source_context.is_some())?;
    Ok(script)
}

pub(super) fn push_first_stage_script_header(
    script: &mut String,
    boundary: &RustSourceProviderFirstStageBoundary,
    build_sources: &RustSourceProviderFirstStageBuildSources,
    full_source_bound: bool,
) {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    script.push_str("set -eu\n");
    script.push_str(&format!("STAGE_ID={}\n", shell_quote(&boundary.stage_id)));
    script.push_str(&format!("RUSTC_VERSION={}\n", shell_quote(&boundary.rust_version)));
    script.push_str(&format!("RUSTC_HOST_TRIPLE={}\n", shell_quote(&boundary.host_triple)));
    script.push_str(&format!("RUSTC_TARGET={}\n", shell_quote(&boundary.host_triple)));
    script.push_str(&format!("RUSTC_PROVIDER_TARGET_TRIPLE={}\n", shell_quote(&boundary.target_triple)));
    script.push_str(&format!("MRUSTC_TARGET_VER={}\n", shell_quote(&boundary.mrustc_target_version)));
    script.push_str(&format!("SOURCE_DIR={}\n", shell_quote(&boundary.source_dir.display().to_string())));
    script.push_str(&format!("BUILD_DIR={}\n", shell_quote(&boundary.build_dir.display().to_string())));
    script.push_str(&format!("OUTPUT_DIR={}\n", shell_quote(&boundary.output_dir.display().to_string())));
    script.push_str(&format!("ARCHIVE_DIR={}\n", shell_quote(&boundary.archive_dir.display().to_string())));
    script.push_str(&format!("MRUSTC_SOURCE_ID={}\n", shell_quote(&build_sources.mrustc_id)));
    script.push_str(&format!("RUST_SOURCE_ID={}\n", shell_quote(&build_sources.rust_id)));
    script.push_str(&format!("MRUSTC_SOURCE={}\n", shell_quote(&build_sources.mrustc_path.display().to_string())));
    script.push_str(&format!("RUST_SOURCE={}\n", shell_quote(&build_sources.rust_path.display().to_string())));
    script.push_str(&format!(
        "MRUSTC_ARCHIVE={}\n",
        shell_quote(&build_sources.mrustc_archive_path.display().to_string())
    ));
    script.push_str(&format!("RUST_ARCHIVE={}\n", shell_quote(&build_sources.rust_archive_path.display().to_string())));
    script
        .push_str(&format!("SOURCE_MANIFEST={}\n", shell_quote(&boundary.sources_manifest_path.display().to_string())));
    script.push_str(&format!("MAKE_PROGRAM={}\n", shell_quote(FIRST_STAGE_MAKE_PROGRAM)));
    script.push_str(&format!("PARLEVEL={FIRST_STAGE_JOB_COUNT}\n"));
    script.push_str("export PARLEVEL\n");
    if !full_source_bound {
        script.push_str(&format!("MAKE_FALLBACK_GLOB={}\n", shell_quote(FIRST_STAGE_MAKE_FALLBACK_GLOB)));
    }
    script.push_str(&format!("COPY_PROGRAM={}\n", shell_quote(FIRST_STAGE_COPY_PROGRAM)));
    script.push_str(&format!("PKG_CONFIG_PROGRAM={}\n", shell_quote(FIRST_STAGE_PKG_CONFIG_PROGRAM)));
    script.push_str(&format!("CMAKE_PROGRAM={}\n", shell_quote(FIRST_STAGE_CMAKE_PROGRAM)));
    script.push_str(&format!("CC_PROGRAM={}\n", shell_quote(FIRST_STAGE_CC_PROGRAM)));
    script.push_str(&format!("CXX_PROGRAM={}\n", shell_quote(FIRST_STAGE_CXX_PROGRAM)));
    script.push_str(&format!("HOST_GNU_TRIPLE={}\n", shell_quote(FIRST_STAGE_HOST_GNU_TRIPLE)));
    if !full_source_bound {
        script.push_str(&format!("CMAKE_FALLBACK_GLOB={}\n", shell_quote(FIRST_STAGE_CMAKE_FALLBACK_GLOB)));
        script.push_str(&format!("GCC_FALLBACK_GLOB={}\n", shell_quote(FIRST_STAGE_GCC_FALLBACK_GLOB)));
        script.push_str(&format!(
            "ZLIB_PKG_CONFIG_FALLBACK_GLOB={}\n",
            shell_quote(FIRST_STAGE_ZLIB_PKG_CONFIG_FALLBACK_GLOB)
        ));
    }
    script.push_str(&format!("MRUSTC_CXXFLAGS={}\n", shell_quote(FIRST_STAGE_CXXFLAGS)));
    script.push_str(&format!("TARGET_CC_PROGRAM={}\n", shell_quote(FIRST_STAGE_TARGET_CC_PROGRAM)));
    script.push_str(&format!("TARGET_CXX_PROGRAM={}\n", shell_quote(FIRST_STAGE_TARGET_CXX_PROGRAM)));
    script.push_str(&format!("TARGET_AR_PROGRAM={}\n", shell_quote(FIRST_STAGE_TARGET_AR_PROGRAM)));
    script.push_str(&format!("TARGET_RANLIB_PROGRAM={}\n", shell_quote(FIRST_STAGE_TARGET_RANLIB_PROGRAM)));
    if !full_source_bound {
        script.push_str(&format!(
            "TARGET_CC_PROGRAM_CANDIDATES={}\n",
            shell_quote(&musl_target_tool_program_candidates_shell_words("gcc"))
        ));
    }
    script.push_str(&format!("TARGET_MUSL_TOOL_PREFIXES={}\n", shell_quote(&musl_target_tool_prefixes_shell_words())));
    script.push_str(&format!(
        "TARGET_MUSL_MACHINE_ALIASES={}\n",
        shell_quote(&musl_target_machine_aliases_shell_words())
    ));
    script.push_str(&format!("TARGET_MUSL_SOURCE_ROOT_SYSROOT={}\n", shell_quote(FIRST_STAGE_SOURCE_ROOT_MUSL_PREFIX)));
    if !full_source_bound {
        script.push_str(&format!(
            "TARGET_MUSL_GCC_FALLBACK_GLOB={}\n",
            shell_quote(FIRST_STAGE_TARGET_MUSL_GCC_FALLBACK_GLOB)
        ));
    }
}

pub(super) fn push_first_stage_source_checks(script: &mut String, boundary: &RustSourceProviderFirstStageBoundary) {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    script.push_str("printf '%s\\n' \"mantle rust source first stage: $STAGE_ID\"\n");
    script.push_str(&format!(
        "if [ ! -f \"$SOURCE_MANIFEST\" ]; then printf '%s\\n' {} >&2; exit {}; fi\n",
        shell_quote("missing verified source manifest"),
        FIRST_STAGE_MISSING_SOURCE_EXIT_CODE
    ));
    for source in &boundary.sources {
        script.push_str(&format!(
            "if [ ! -d \"$SOURCE_DIR\"/{id} ]; then printf '%s\\n' {message} >&2; exit {missing}; fi\n",
            id = shell_quote(&source.id),
            message = shell_quote(&format!(
                "missing verified source '{}' from {} with sha256 {}",
                source.id, source.url, source.sha256_hex
            )),
            missing = FIRST_STAGE_MISSING_SOURCE_EXIT_CODE,
        ));
    }
    push_required_shell_var_file_check(
        script,
        "MRUSTC_ARCHIVE",
        "missing verified mrustc archive",
        FIRST_STAGE_MISSING_SOURCE_EXIT_CODE,
    );
    push_required_shell_var_file_check(
        script,
        "RUST_ARCHIVE",
        "missing verified Rust archive",
        FIRST_STAGE_MISSING_SOURCE_EXIT_CODE,
    );
    push_mrustc_source_file_check(script, FIRST_STAGE_MAKEFILE, "mrustc source has no Makefile");
    push_mrustc_source_file_check(script, FIRST_STAGE_MINICARGO_MAKEFILE, "mrustc source has no minicargo.mk");
}

pub(super) fn push_first_stage_env_scrub(script: &mut String) {
    script.push_str("printf '%s\\n' 'scrubbing inherited Cargo/build-script environment'\n");
    for var_name in FIRST_STAGE_ENV_SCRUB_VARS {
        script.push_str(&format!("unset {var_name}\n"));
    }
}

pub(super) fn push_first_stage_tool_checks(
    script: &mut String,
    full_source_context: Option<&FullSourceRustExecutionContext>,
) {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    if full_source_context.is_some() {
        for (shell_var, message) in [
            ("MAKE_PROGRAM", "receipt-bound make is required for mrustc first stage"),
            ("COPY_PROGRAM", "receipt-bound cp is required for mrustc first stage"),
            ("CMAKE_PROGRAM", "receipt-bound cmake is required for mrustc first stage"),
            ("CC_PROGRAM", "receipt-bound cc is required for mrustc first stage"),
            ("CXX_PROGRAM", "receipt-bound c++ is required for mrustc first stage"),
            ("SHELL_PROGRAM", "receipt-bound shell is required for mrustc first stage"),
            ("MANTLE_PYTHON_PROGRAM", "receipt-bound Python is required for Rust bootstrap"),
            ("PERL_PROGRAM", "receipt-bound Perl is required for Rust bootstrap"),
        ] {
            script.push_str(&format!(
                "if [ ! -x \"${shell_var}\" ]; then printf '%s\\n' {} >&2; exit {FIRST_STAGE_BUILD_FAILED_EXIT_CODE}; fi\n",
                shell_quote(message)
            ));
        }
        for (shell_var, message) in [
            ("MANTLE_ZLIB_HEADER", "receipt-bound zlib header is required for mrustc first stage"),
            ("MANTLE_ZLIB_ARCHIVE", "receipt-bound zlib archive is required for mrustc first stage"),
        ] {
            script.push_str(&format!(
                "if [ ! -f \"${shell_var}\" ]; then printf '%s\\n' {} >&2; exit {FIRST_STAGE_BUILD_FAILED_EXIT_CODE}; fi\n",
                shell_quote(message)
            ));
        }
        for (shell_var, message) in [
            ("PERL5LIB", "receipt-bound Perl library is required for Rust bootstrap"),
            ("LIBRARY_PATH", "receipt-bound zlib library directory is required for mrustc first stage"),
        ] {
            script.push_str(&format!(
                "if [ ! -d \"${shell_var}\" ]; then printf '%s\\n' {} >&2; exit {FIRST_STAGE_BUILD_FAILED_EXIT_CODE}; fi\n",
                shell_quote(message)
            ));
        }
        return;
    }
    script.push_str(
        "if ! command -v \"$MAKE_PROGRAM\" >/dev/null 2>&1; then for candidate in $MAKE_FALLBACK_GLOB; do if [ -x \"$candidate\" ]; then MAKE_PROGRAM=\"$candidate\"; break; fi; done; fi\n",
    );
    script.push_str(
        "if command -v \"$MAKE_PROGRAM\" >/dev/null 2>&1; then make_dir=$(dirname \"$(command -v \"$MAKE_PROGRAM\")\"); case \":$PATH:\" in *\":$make_dir:\"*) ;; *) PATH=\"$make_dir:$PATH\"; export PATH;; esac; fi\n",
    );
    script.push_str(
        "if ! command -v \"$CMAKE_PROGRAM\" >/dev/null 2>&1; then for candidate in $CMAKE_FALLBACK_GLOB; do if [ -x \"$candidate\" ]; then CMAKE_PROGRAM=\"$candidate\"; break; fi; done; fi\n",
    );
    script.push_str(
        "if command -v \"$CMAKE_PROGRAM\" >/dev/null 2>&1; then cmake_dir=$(dirname \"$(command -v \"$CMAKE_PROGRAM\")\"); case \":$PATH:\" in *\":$cmake_dir:\"*) ;; *) PATH=\"$cmake_dir:$PATH\"; export PATH;; esac; fi\n",
    );
    push_first_stage_gcc_toolchain(script);
    push_required_shell_command_check(script, "MAKE_PROGRAM", "make is required for mrustc first stage");
    push_required_shell_command_check(script, "COPY_PROGRAM", "cp is required for mrustc first stage");
    push_required_shell_command_check(script, "CMAKE_PROGRAM", "cmake is required for mrustc first stage");
    push_required_shell_command_check(script, "CC_PROGRAM", "cc is required for mrustc first stage");
    push_required_shell_command_check(script, "CXX_PROGRAM", "c++ is required for mrustc first stage");
    push_first_stage_zlib_flags(script);
}

pub(super) fn push_first_stage_gcc_toolchain(script: &mut String) {
    script.push_str("for candidate in $GCC_FALLBACK_GLOB; do\n");
    script.push_str("  candidate_dir=$(dirname \"$candidate\")\n");
    script.push_str("  candidate_gcc=\"$candidate_dir/gcc\"\n");
    script.push_str("  if [ ! -x \"$candidate\" ] || [ ! -x \"$candidate_gcc\" ]; then continue; fi\n");
    script.push_str("  candidate_machine=$(\"$candidate_gcc\" -dumpmachine 2>/dev/null || true)\n");
    script.push_str("  if [ \"$candidate_machine\" != \"$HOST_GNU_TRIPLE\" ]; then continue; fi\n");
    script.push_str(
        "  case \":$PATH:\" in *\":$candidate_dir:\"*) ;; *) PATH=\"$candidate_dir:$PATH\"; export PATH;; esac\n",
    );
    script.push_str("  CC_PROGRAM=\"$candidate_gcc\"\n");
    script.push_str("  CXX_PROGRAM=\"$candidate\"\n");
    script.push_str("  printf '%s\\n' \"using GCC toolchain: $candidate_dir ($candidate_machine)\"\n");
    script.push_str("  break\n");
    script.push_str("done\n");
}

pub(super) fn push_first_stage_zlib_flags(script: &mut String) {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    script.push_str(concat!(
        "ZLIB_CFLAGS=\n",
        "ZLIB_LIBS=\n",
        "if command -v \"$PKG_CONFIG_PROGRAM\" >/dev/null 2>&1; then\n",
        "  if ! \"$PKG_CONFIG_PROGRAM\" --exists zlib >/dev/null 2>&1; then\n",
        "    for pc_dir in $ZLIB_PKG_CONFIG_FALLBACK_GLOB; do if [ -f \"$pc_dir/zlib.pc\" ]; then PKG_CONFIG_PATH=\"${PKG_CONFIG_PATH:+$PKG_CONFIG_PATH:}$pc_dir\"; export PKG_CONFIG_PATH; break; fi; done\n",
        "  fi\n",
        "  if \"$PKG_CONFIG_PROGRAM\" --exists zlib >/dev/null 2>&1; then\n",
        "    ZLIB_CFLAGS=$(\"$PKG_CONFIG_PROGRAM\" --cflags zlib)\n",
        "    ZLIB_LIBS=$(\"$PKG_CONFIG_PROGRAM\" --libs zlib)\n",
        "    printf '%s\\n' \"using zlib pkg-config flags: $ZLIB_CFLAGS $ZLIB_LIBS\"\n",
        "  else\n",
        "    printf '%s\\n' 'zlib pkg-config metadata not found; continuing without zlib flags'\n",
        "  fi\n",
        "else\n",
        "  printf '%s\\n' 'pkg-config not found; continuing without zlib flags'\n",
        "fi\n",
    ));
}

pub(super) fn push_first_stage_minicargo_workspace_boundary(script: &mut String) {
    let workspace_members_line = format!("members = [\"{FIRST_STAGE_PROC_MACRO_WORKSPACE_MEMBER}\"]");
    let workspace_resolver_line = format!("resolver = \"{FIRST_STAGE_MINICARGO_WORKSPACE_RESOLVER}\"");
    script.push_str("printf '%s\\n' 'writing minicargo workspace boundary'\n");
    script.push_str(&format!("printf '%s\\n' '[workspace]' > {FIRST_STAGE_WORKSPACE_BOUNDARY_FILE}\n"));
    script.push_str(&format!(
        "printf '%s\\n' {} >> {FIRST_STAGE_WORKSPACE_BOUNDARY_FILE}\n",
        shell_quote(&workspace_members_line)
    ));
    script.push_str(&format!(
        "printf '%s\\n' {} >> {FIRST_STAGE_WORKSPACE_BOUNDARY_FILE}\n",
        shell_quote(&workspace_resolver_line)
    ));
}

pub(super) struct TargetRuntimeCSourceSpec<'a> {
    pub(super) source_var: &'a str,
    pub(super) source_file: &'a str,
    pub(super) object_var: &'a str,
    pub(super) object_file: &'a str,
    pub(super) heredoc_tag: &'a str,
    pub(super) body_segments: &'a [&'a str],
}

pub(super) fn push_target_runtime_c_source_heredoc(script: &mut String, spec: &TargetRuntimeCSourceSpec<'_>) {
    push_fmt(
        script,
        format_args!(
            concat!(
                "{src_var}=\"$target_runtime_dir/{src_file}\"\n",
                "{obj_var}=\"$target_runtime_dir/{obj_file}\"\n",
                "cat > \"${src_var}\" <<'{tag}'\n",
            ),
            src_var = spec.source_var,
            src_file = spec.source_file,
            obj_var = spec.object_var,
            obj_file = spec.object_file,
            tag = spec.heredoc_tag,
        ),
    );
    for segment in spec.body_segments {
        script.push_str(segment);
    }
    push_fmt(script, format_args!("{}\n", spec.heredoc_tag));
}

pub(super) fn push_first_stage_target_musl_lfs_compat(script: &mut String) {
    let tls_define =
        format!("#define MANTLE_PTHREAD_TLS_KEY_CAPACITY {}u\n\n", FIRST_STAGE_TARGET_MUSL_TLS_KEY_CAPACITY);
    push_target_runtime_c_source_heredoc(script, &TargetRuntimeCSourceSpec {
        source_var: "target_lfs_compat_source",
        source_file: FIRST_STAGE_TARGET_MUSL_LFS_COMPAT_SOURCE,
        object_var: "target_lfs_compat_object",
        object_file: FIRST_STAGE_TARGET_MUSL_LFS_COMPAT_OBJECT,
        heredoc_tag: "MANTLE_MUSL_LFS_COMPAT_C",
        body_segments: &[
            FIRST_STAGE_TARGET_MUSL_LFS_COMPAT_HEADER_TEXT,
            &tls_define,
            FIRST_STAGE_TARGET_MUSL_LFS_COMPAT_BODY_TEXT,
        ],
    });
    push_fmt(
        script,
        format_args!(
            "\"$target_cc_path\" -D{FIRST_STAGE_TARGET_LARGEFILE64_FEATURE_DEFINE} {FIRST_STAGE_TARGET_NO_ASYNC_UNWIND_TABLES_FLAG} -fPIC -c \"$target_lfs_compat_source\" -o \"$target_lfs_compat_object\"\n"
        ),
    );
}

const FIRST_STAGE_TARGET_MUSL_LFS_COMPAT_HEADER_TEXT: &str = r#"#define _LARGEFILE64_SOURCE 1
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <stdarg.h>
#include <stddef.h>
#include <stdint.h>
#include <sys/mman.h>
#include <sys/sendfile.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <unistd.h>

#ifdef fstat64
#undef fstat64
#endif
#ifdef fstatat64
#undef fstatat64
#endif
#ifdef ftruncate64
#undef ftruncate64
#endif
#ifdef sendfile64
#undef sendfile64
#endif
#ifdef lseek64
#undef lseek64
#endif
#ifdef lstat64
#undef lstat64
#endif
#ifdef mmap64
#undef mmap64
#endif
#ifdef open64
#undef open64
#endif
#ifdef openat64
#undef openat64
#endif
#ifdef pread64
#undef pread64
#endif
#ifdef pwrite64
#undef pwrite64
#endif
#ifdef readdir64
#undef readdir64
#endif
#ifdef stat64
#undef stat64
#endif

"#;

const FIRST_STAGE_TARGET_MUSL_LFS_COMPAT_BODY_TEXT: &str = r#"typedef void (*mantle_pthread_tls_destructor)(void *);

static int mantle_pthread_tls_used[MANTLE_PTHREAD_TLS_KEY_CAPACITY];
static mantle_pthread_tls_destructor mantle_pthread_tls_destructors[MANTLE_PTHREAD_TLS_KEY_CAPACITY];
static __thread void *mantle_pthread_tls_values[MANTLE_PTHREAD_TLS_KEY_CAPACITY];
static unsigned int mantle_pthread_tls_next_key;

static int mantle_pthread_tls_key_is_valid(pthread_key_t key) {
    unsigned int index = (unsigned int)key;
    if (index >= MANTLE_PTHREAD_TLS_KEY_CAPACITY) {
        return 0;
    }
    if (__sync_add_and_fetch(&mantle_pthread_tls_used[index], 0) == 0) {
        return 0;
    }
    return 1;
}

int __wrap_pthread_key_create(pthread_key_t *key, void (*destructor)(void *)) {
    if (key == NULL) {
        return EINVAL;
    }
    for (unsigned int offset = 0; offset < MANTLE_PTHREAD_TLS_KEY_CAPACITY; offset++) {
        unsigned int candidate = (mantle_pthread_tls_next_key + offset) % MANTLE_PTHREAD_TLS_KEY_CAPACITY;
        if (__sync_bool_compare_and_swap(&mantle_pthread_tls_used[candidate], 0, 1) != 0) {
            mantle_pthread_tls_destructors[candidate] = destructor;
            *key = (pthread_key_t)candidate;
            mantle_pthread_tls_next_key = (candidate + 1) % MANTLE_PTHREAD_TLS_KEY_CAPACITY;
            return 0;
        }
    }
    return EAGAIN;
}

int __wrap_pthread_key_delete(pthread_key_t key) {
    if (mantle_pthread_tls_key_is_valid(key) == 0) {
        return EINVAL;
    }
    unsigned int index = (unsigned int)key;
    mantle_pthread_tls_values[index] = NULL;
    mantle_pthread_tls_destructors[index] = NULL;
    __sync_lock_release(&mantle_pthread_tls_used[index]);
    return 0;
}

void *__wrap_pthread_getspecific(pthread_key_t key) {
    if (mantle_pthread_tls_key_is_valid(key) == 0) {
        return NULL;
    }
    return mantle_pthread_tls_values[(unsigned int)key];
}

int __wrap_pthread_setspecific(pthread_key_t key, const void *value) {
    if (mantle_pthread_tls_key_is_valid(key) == 0) {
        return EINVAL;
    }
    mantle_pthread_tls_values[(unsigned int)key] = (void *)value;
    return 0;
}

int backtrace(void **buffer, int size) {
    (void)buffer;
    (void)size;
    return 0;
}

void backtrace_symbols_fd(void *const *buffer, int size, int fd) {
    (void)buffer;
    (void)size;
    (void)fd;
}

static int mantle_open_flags_need_mode(int flags) {
    if ((flags & O_CREAT) != 0) {
        return 1;
    }
#ifdef O_TMPFILE
    if ((flags & O_TMPFILE) == O_TMPFILE) {
        return 1;
    }
#endif
    return 0;
}

int fstat64(int fd, struct stat *buf) {
    return fstat(fd, buf);
}

int fstatat64(int dirfd, const char *pathname, struct stat *buf, int flags) {
    return fstatat(dirfd, pathname, buf, flags);
}

int ftruncate64(int fd, off_t length) {
    return ftruncate(fd, length);
}

ssize_t sendfile64(int out_fd, int in_fd, off_t *offset, size_t count) {
    return sendfile(out_fd, in_fd, offset, count);
}

off_t lseek64(int fd, off_t offset, int whence) {
    return lseek(fd, offset, whence);
}

int lstat64(const char *pathname, struct stat *buf) {
    return lstat(pathname, buf);
}

void *mmap64(void *addr, size_t length, int prot, int flags, int fd, off_t offset) {
    return mmap(addr, length, prot, flags, fd, offset);
}

int open64(const char *pathname, int flags, ...) {
    mode_t mode = 0;
    if (mantle_open_flags_need_mode(flags) != 0) {
        va_list ap;
        va_start(ap, flags);
        mode = va_arg(ap, mode_t);
        va_end(ap);
        return open(pathname, flags, mode);
    }
    return open(pathname, flags);
}

int openat64(int dirfd, const char *pathname, int flags, ...) {
    mode_t mode = 0;
    if (mantle_open_flags_need_mode(flags) != 0) {
        va_list ap;
        va_start(ap, flags);
        mode = va_arg(ap, mode_t);
        va_end(ap);
        return openat(dirfd, pathname, flags, mode);
    }
    return openat(dirfd, pathname, flags);
}

ssize_t pread64(int fd, void *buf, size_t count, off_t offset) {
    return pread(fd, buf, count, offset);
}

ssize_t pwrite64(int fd, const void *buf, size_t count, off_t offset) {
    return pwrite(fd, buf, count, offset);
}

struct dirent *readdir64(DIR *dirp) {
    return readdir(dirp);
}

int stat64(const char *pathname, struct stat *buf) {
    return stat(pathname, buf);
}
"#;

pub(super) fn push_first_stage_target_musl_libatomic_shim(script: &mut String) {
    push_target_runtime_c_source_heredoc(script, &TargetRuntimeCSourceSpec {
        source_var: "target_libatomic_source",
        source_file: FIRST_STAGE_TARGET_MUSL_LIBATOMIC_SHIM_SOURCE,
        object_var: "target_libatomic_object",
        object_file: FIRST_STAGE_TARGET_MUSL_LIBATOMIC_SHIM_OBJECT,
        heredoc_tag: "MANTLE_MUSL_LIBATOMIC_C",
        body_segments: &[FIRST_STAGE_TARGET_MUSL_LIBATOMIC_SOURCE_TEXT],
    });
    push_fmt(
        script,
        format_args!(
            concat!(
                "\"$target_cc_path\" -fPIC {no_unwind} -c \"$target_libatomic_source\" -o \"$target_libatomic_object\"\n",
                "rm -f \"$target_runtime_dir/{archive}\"; \"$target_alias_dir/ar\" rcs \"$target_runtime_dir/{archive}\" \"$target_libatomic_object\"\n",
                "\"$target_alias_dir/ranlib\" \"$target_runtime_dir/{archive}\"\n",
            ),
            no_unwind = FIRST_STAGE_TARGET_NO_ASYNC_UNWIND_TABLES_FLAG,
            archive = FIRST_STAGE_TARGET_MUSL_LIBATOMIC_STATIC_ARCHIVE,
        ),
    );
}

const FIRST_STAGE_TARGET_MUSL_LIBATOMIC_SOURCE_TEXT: &str = r#"typedef unsigned char mantle_atomic_u8;

enum {
    ATOMIC_WIDTH_BYTES = sizeof(unsigned __int128),
    ATOMIC_LOCK_FREE = 0,
    ATOMIC_LOCK_HELD = 1,
};

static volatile int mantle_atomic_lock = ATOMIC_LOCK_FREE;

static void mantle_atomic_lock_acquire(void) {
    while (__sync_lock_test_and_set(&mantle_atomic_lock, ATOMIC_LOCK_HELD) != ATOMIC_LOCK_FREE) {
    }
}

static void mantle_atomic_lock_release(void) {
    __sync_lock_release(&mantle_atomic_lock);
}

_Bool __atomic_compare_exchange_16(
    volatile void *mem,
    void *expected,
    unsigned __int128 desired,
    _Bool weak,
    int success_memorder,
    int failure_memorder
) {
    (void)weak;
    (void)success_memorder;
    (void)failure_memorder;

    volatile mantle_atomic_u8 *actual_bytes = (volatile mantle_atomic_u8 *)mem;
    mantle_atomic_u8 *expected_bytes = (mantle_atomic_u8 *)expected;
    mantle_atomic_u8 *desired_bytes = (mantle_atomic_u8 *)&desired;
    mantle_atomic_u8 observed_bytes[ATOMIC_WIDTH_BYTES];
    _Bool matches = 1;

    mantle_atomic_lock_acquire();
    for (unsigned int byte_index = 0; byte_index < ATOMIC_WIDTH_BYTES; byte_index += 1) {
        observed_bytes[byte_index] = actual_bytes[byte_index];
        if (observed_bytes[byte_index] != expected_bytes[byte_index]) {
            matches = 0;
        }
    }
    if (matches) {
        for (unsigned int byte_index = 0; byte_index < ATOMIC_WIDTH_BYTES; byte_index += 1) {
            actual_bytes[byte_index] = desired_bytes[byte_index];
        }
    } else {
        for (unsigned int byte_index = 0; byte_index < ATOMIC_WIDTH_BYTES; byte_index += 1) {
            expected_bytes[byte_index] = observed_bytes[byte_index];
        }
    }
    mantle_atomic_lock_release();
    return matches;
}
"#;

pub(super) fn push_first_stage_target_libgcc_shared_copy(script: &mut String) {
    push_target_libgcc_shared_copy(
        script,
        "",
        "\"$target_musl_crt_dir\"",
        "TARGET_MUSL_SOURCE_ROOT_SYSROOT",
        "$COPY_PROGRAM",
    );
}

pub(super) fn push_first_stage_target_linker_wrapper(script: &mut String, full_source_bound: bool) {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    push_first_stage_target_linker_discovery(script, full_source_bound);
    push_first_stage_target_linker_runtime(script);
    push_first_stage_target_cc_wrapper(script, full_source_bound);
    push_first_stage_target_companion_wrappers(script, full_source_bound);
}

pub(super) fn push_first_stage_target_linker_discovery(script: &mut String, full_source_bound: bool) {
    push_fmt(
        script,
        format_args!(
            "if [ \"$RUSTC_TARGET\" = \"$RUSTC_PROVIDER_TARGET_TRIPLE\" ] && [ \"$RUSTC_TARGET\" = \"{FIRST_STAGE_MUSL_TRIPLE}\" ]; then\n"
        ),
    );
    push_first_stage_target_gcc_selection(script, full_source_bound);
    push_first_stage_target_toolchain_root_validation(script);
    push_first_stage_target_crt_discovery(script);
}

fn push_first_stage_target_gcc_selection(script: &mut String, full_source_bound: bool) {
    if full_source_bound {
        push_fmt(
            script,
            format_args!(
                concat!(
                    "if [ ! -x \"$TARGET_CC_PROGRAM\" ]; then printf '%s\\n' 'receipt-bound x86_64 musl target gcc is missing' >&2; exit {exit}; fi\n",
                    "target_cc_path=\"$TARGET_CC_PROGRAM\"\n",
                    "target_toolchain_root=\"$MANTLE_TARGET_TOOLCHAIN_ROOT\"\n",
                ),
                exit = FIRST_STAGE_BUILD_FAILED_EXIT_CODE,
            ),
        );
    } else {
        push_first_stage_target_toolchain_root_preference(script);
        push_fmt(
            script,
            format_args!(
                concat!(
                    "if ! command -v \"$TARGET_CC_PROGRAM\" >/dev/null 2>&1; then for candidate_name in $TARGET_CC_PROGRAM_CANDIDATES; do if command -v \"$candidate_name\" >/dev/null 2>&1; then TARGET_CC_PROGRAM=\"$candidate_name\"; break; fi; done; fi\n",
                    "if ! command -v \"$TARGET_CC_PROGRAM\" >/dev/null 2>&1; then for candidate in $TARGET_MUSL_GCC_FALLBACK_GLOB; do if [ -x \"$candidate\" ]; then TARGET_CC_PROGRAM=\"$candidate\"; break; fi; done; fi\n",
                    "if ! command -v \"$TARGET_CC_PROGRAM\" >/dev/null 2>&1; then printf '%s\\n' 'x86_64 musl target gcc is required for run_rustc target linking' >&2; exit {exit}; fi\n",
                    "target_cc_path=$(command -v \"$TARGET_CC_PROGRAM\")\n",
                ),
                exit = FIRST_STAGE_BUILD_FAILED_EXIT_CODE,
            ),
        );
    }
    push_fmt(
        script,
        format_args!(
            concat!(
                "target_cc_machine=$(\"$target_cc_path\" -dumpmachine 2>/dev/null || true)\n",
                "case \" $TARGET_MUSL_MACHINE_ALIASES \" in *\" $target_cc_machine \"*) ;; *) printf '%s\\n' \"target gcc machine expected one of: $TARGET_MUSL_MACHINE_ALIASES; got $target_cc_machine\" >&2; exit {exit} ;; esac\n",
                "target_tool_dir=$(dirname \"$target_cc_path\")\n",
                "target_wrapper_root=$(dirname \"$target_tool_dir\")\n",
                "target_cc_basename=${{target_cc_path##*/}}\n",
                "case \"$target_cc_basename\" in *-gcc) target_tool_prefix=${{target_cc_basename%-gcc}} ;; *) target_tool_prefix= ;; esac\n",
                "if [ -z \"$target_tool_prefix\" ]; then printf '%s\\n' \"target gcc name does not end in -gcc: $target_cc_basename\" >&2; exit {exit}; fi\n",
                "target_cxx_program=$target_tool_prefix-g++\n",
                "target_ar_program=$target_tool_prefix-ar\n",
                "target_ranlib_program=$target_tool_prefix-ranlib\n",
                "target_objcopy_program=$target_tool_prefix-objcopy\n",
            ),
            exit = FIRST_STAGE_BUILD_FAILED_EXIT_CODE,
        ),
    );
}

fn push_first_stage_target_crt_discovery(script: &mut String) {
    push_fmt(
        script,
        format_args!(
            concat!(
                "target_nix_support=\"$target_wrapper_root/{support}\"\n",
                "target_orig_libc_file=\"$target_nix_support/{orig_libc}\"\n",
                "target_orig_cc_file=\"$target_nix_support/{orig_cc}\"\n",
                "if [ -f \"$target_orig_libc_file\" ] && [ -f \"$target_orig_cc_file\" ]; then\n",
                "  target_libc_root=$(cat \"$target_orig_libc_file\")\n",
                "  target_orig_cc_root=$(cat \"$target_orig_cc_file\")\n",
                "  target_gcc_crt_machine=$RUSTC_TARGET\n",
                "else\n",
                "  target_libc_root=\"$target_wrapper_root/$TARGET_MUSL_SOURCE_ROOT_SYSROOT\"\n",
                "  target_orig_cc_root=\"$target_wrapper_root\"\n",
                "  target_gcc_crt_machine=$target_cc_machine\n",
                "fi\n",
                "target_musl_crt_dir=\"$target_libc_root/lib\"\n",
                "target_gcc_version=$(\"$target_cc_path\" -dumpfullversion 2>/dev/null || \"$target_cc_path\" -dumpversion 2>/dev/null || true)\n",
                "target_gcc_crt_dir=\"$target_orig_cc_root/lib/gcc/$target_gcc_crt_machine/$target_gcc_version\"\n",
                "if [ ! -f \"$target_gcc_crt_dir/crtbeginS.o\" ]; then for candidate_dir in \"$target_orig_cc_root\"/lib/gcc/\"$target_gcc_crt_machine\"/*; do if [ -f \"$candidate_dir/crtbeginS.o\" ]; then target_gcc_crt_dir=\"$candidate_dir\"; break; fi; done; fi\n",
                "if [ ! -f \"$target_musl_crt_dir/crt1.o\" ] || [ ! -f \"$target_musl_crt_dir/{pie_crt}\" ] || [ ! -f \"$target_musl_crt_dir/rcrt1.o\" ] || [ ! -f \"$target_musl_crt_dir/crti.o\" ] || [ ! -f \"$target_musl_crt_dir/crtn.o\" ] || [ ! -f \"$target_gcc_crt_dir/crtbeginS.o\" ] || [ ! -f \"$target_gcc_crt_dir/libgcc.a\" ]; then printf '%s\\n' 'target gcc toolchain does not expose musl/gcc CRT and unwinder objects' >&2; exit {exit}; fi\n",
            ),
            support = FIRST_STAGE_TARGET_NIX_SUPPORT_DIR,
            orig_libc = FIRST_STAGE_TARGET_NIX_ORIG_LIBC_FILE,
            orig_cc = FIRST_STAGE_TARGET_NIX_ORIG_CC_FILE,
            pie_crt = FIRST_STAGE_TARGET_MUSL_DYNAMIC_PIE_CRT_OBJECT,
            exit = FIRST_STAGE_BUILD_FAILED_EXIT_CODE,
        ),
    );
}

pub(super) fn push_first_stage_target_linker_runtime(script: &mut String) {
    push_fmt(
        script,
        format_args!(
            concat!(
                "export {host_role}=1\n",
                "export COPY_PROGRAM\n",
                "target_alias_dir=\"$BUILD_DIR/{alias_dir}\"\n",
                "target_runtime_dir=\"$BUILD_DIR/{runtime_dir}\"\n",
            ),
            host_role = FIRST_STAGE_TARGET_NIX_CC_WRAPPER_HOST_ROLE_VAR,
            alias_dir = FIRST_STAGE_TARGET_LINKER_ALIAS_DIR,
            runtime_dir = FIRST_STAGE_TARGET_LINKER_RUNTIME_DIR,
        ),
    );
    let objcopy_check = format!(
        "if [ ! -x \"$target_tool_dir/$target_objcopy_program\" ]; then printf '%s\\n' 'target gcc toolchain does not expose objcopy for CRT normalization' >&2; exit {FIRST_STAGE_BUILD_FAILED_EXIT_CODE}; fi\n"
    );
    push_target_crt_and_unwind_staging(script, &TargetCrtStagingSpec {
        indent: "",
        copy_cmd: "$COPY_PROGRAM",
        musl_lib_prefix: "$target_musl_crt_dir",
        pre_objcopy_check: Some(&objcopy_check),
    });
    push_fmt(
        script,
        format_args!(
            concat!(
                "rm -f \"$target_runtime_dir/libgcc.a\"; $COPY_PROGRAM \"$target_gcc_crt_dir/libgcc.a\" \"$target_runtime_dir/libgcc.a\"\n",
                "rm -f \"$target_runtime_dir/libgcc_s.a\" \"$target_runtime_dir/{libgcc_so}\" \"$target_runtime_dir/{libgcc_so1}\"\n",
                "$COPY_PROGRAM \"$target_gcc_crt_dir/libgcc.a\" \"$target_runtime_dir/libgcc_s.a\"\n",
            ),
            libgcc_so = FIRST_STAGE_TARGET_MUSL_LIBGCC_SHARED_OBJECT,
            libgcc_so1 = FIRST_STAGE_TARGET_MUSL_LIBGCC_VERSIONED_SHARED_OBJECT,
        ),
    );
    push_first_stage_target_libgcc_shared_copy(script);
    push_first_stage_target_musl_lfs_compat(script);
}

pub(crate) fn push_first_stage_target_cc_wrapper(script: &mut String, full_source_bound: bool) {
    let shebang = if full_source_bound {
        "\"#!$SHELL_PROGRAM\""
    } else {
        "'#!/bin/sh'"
    };
    let link_dispatch_line = format!(
        "'if [ \"$link_command\" = true ] && [ \"$dynamic_rustc_link\" = true ]; then set -- \"$@\" \"$target_runtime_dir/{FIRST_STAGE_TARGET_MUSL_LFS_COMPAT_OBJECT}\" -no-pie -Wl,-Bdynamic \"-Wl,-dynamic-linker,$target_runtime_dir/{FIRST_STAGE_TARGET_MUSL_LIBC_SHARED_OBJECT}\" {FIRST_STAGE_TARGET_MUSL_PTHREAD_TLS_WRAP_FLAGS} -Wl,--start-group -latomic -lunwind -lgcc -Wl,--end-group; elif [ \"$link_command\" = true ] && [ \"$static_support_link\" = true ]; then set -- \"$@\" \"$target_runtime_dir/{FIRST_STAGE_TARGET_MUSL_LFS_COMPAT_OBJECT}\" -static {FIRST_STAGE_TARGET_MUSL_PTHREAD_TLS_WRAP_FLAGS} -Wl,--start-group -latomic -lunwind -lgcc -Wl,--end-group; fi'"
    );
    push_target_cc_wrapper(script, &TargetCcWrapperSpec {
        indent: "",
        shebang_expr: shebang,
        arg_scan_lines: &[
            "'static_pie_normalized=false'",
            "'output_path='",
            "'previous_arg='",
            "'rustc_main_response_file=false'",
            "'shared_link=false'",
            "'for arg in \"$@\"; do'",
            "'  if [ \"$previous_arg\" = \"-o\" ]; then output_path=\"$arg\"; previous_arg=; continue; fi'",
            "'  case \"$arg\" in'",
            "'    -static-pie) static_pie_normalized=true ;;'",
            "'    -shared|-dynamiclib) shared_link=true ;;'",
            "'    -o) previous_arg=-o ;;'",
            "'    @*/output/rustc-build/rustc_main_cmd.txt|@output/rustc-build/rustc_main_cmd.txt) rustc_main_response_file=true ;;'",
            "'  esac'",
            "'done'",
            "'dynamic_rustc_link=false'",
            "'if [ \"$rustc_main_response_file\" = true ]; then dynamic_rustc_link=true; fi'",
            "'case \"$output_path\" in'",
            "'  */output/rustc|output/rustc|*/output/rustc-build/rustc_main|output/rustc-build/rustc_main) dynamic_rustc_link=true ;;'",
            "'esac'",
        ],
        static_remap_lines: &[
            "'    -static) if [ \"$shared_link\" = true ]; then continue; else mapped_arg=\"$arg\"; fi ;;'",
        ],
        link_phase_lines: &[
            "'link_command=true'",
            "'static_support_link=true'",
            "'for arg in \"$@\"; do'",
            "'  case \"$arg\" in'",
            "'    -c|-S|-E) link_command=false ;;'",
            "'    -shared|-dynamiclib) static_support_link=false ;;'",
            "'  esac'",
            "'done'",
            &link_dispatch_line,
        ],
    });
}

pub(super) fn push_first_stage_target_companion_wrappers(script: &mut String, full_source_bound: bool) {
    let shebang = if full_source_bound {
        "\"#!$SHELL_PROGRAM\""
    } else {
        "'#!/bin/sh'"
    };
    push_fmt(
        script,
        format_args!(
            concat!(
                "if [ -x \"$target_tool_dir/$target_cxx_program\" ]; then printf '%s\\n' {shebang} > \"$target_alias_dir/c++\"; printf '%s\\n' 'set -eu' >> \"$target_alias_dir/c++\"; printf '%s\\n' \"MANTLE_TARGET_CC_PATH=\\\"$target_tool_dir/$target_cxx_program\\\"\" >> \"$target_alias_dir/c++\"; printf '%s\\n' 'export MANTLE_TARGET_CC_PATH' >> \"$target_alias_dir/c++\"; printf '%s\\n' \"exec \\\"$target_alias_dir/cc\\\" \\\"\\$@\\\"\" >> \"$target_alias_dir/c++\"; chmod +x \"$target_alias_dir/c++\"; fi\n",
                "PATH=\"$target_alias_dir:$PATH\"\n",
                "export PATH\n",
                "for target_tool in ar ranlib; do case \"$target_tool\" in ar) target_program=\"$target_ar_program\" ;; ranlib) target_program=\"$target_ranlib_program\" ;; esac; if [ -x \"$target_tool_dir/$target_program\" ]; then printf '%s\\n' {shebang} > \"$target_alias_dir/$target_tool\"; printf '%s\\n' \"exec \\\"$target_tool_dir/$target_program\\\" \\\"\\$@\\\"\" >> \"$target_alias_dir/$target_tool\"; chmod +x \"$target_alias_dir/$target_tool\"; fi; done\n",
                "export {mrustc_cc}=\"$target_alias_dir/cc\"\n",
                "export {cargo_cc}=\"$target_alias_dir/cc\"\n",
                "if [ -x \"$target_alias_dir/c++\" ]; then export {cargo_cxx}=\"$target_alias_dir/c++\"; fi\n",
                "if [ -x \"$target_alias_dir/ar\" ]; then export {cargo_ar}=\"$target_alias_dir/ar\"; fi\n",
                "if [ -x \"$target_alias_dir/ranlib\" ]; then export {cargo_ranlib}=\"$target_alias_dir/ranlib\"; fi\n",
                "export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER=\"$target_alias_dir/cc\"\n",
                "printf '%s\\n' \"using target linker wrapper: $target_alias_dir/cc -> $target_cc_path ($target_cc_machine); runtime CRT/unwind dir: $target_runtime_dir\"\n",
                "else\n",
                "  printf '%s\\n' \"using compiler-host linker for $RUSTC_TARGET; target sysroot remains $RUSTC_PROVIDER_TARGET_TRIPLE\"\n",
                "fi\n",
            ),
            shebang = shebang,
            mrustc_cc = FIRST_STAGE_TARGET_MRUSTC_CC_ENV_VAR,
            cargo_cc = FIRST_STAGE_TARGET_CARGO_CC_ENV_VAR,
            cargo_cxx = FIRST_STAGE_TARGET_CARGO_CXX_ENV_VAR,
            cargo_ar = FIRST_STAGE_TARGET_CARGO_AR_ENV_VAR,
            cargo_ranlib = FIRST_STAGE_TARGET_CARGO_RANLIB_ENV_VAR,
        ),
    );
}

pub(super) fn push_first_stage_musl_host_llvm_runtime(script: &mut String, full_source_bound: bool) {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    script.push_str(&format!(
        "if [ \"$RUSTC_HOST_TRIPLE\" = \"{FIRST_STAGE_MUSL_TRIPLE}\" ] && [ \"$RUSTC_PROVIDER_TARGET_TRIPLE\" = \"{FIRST_STAGE_MUSL_TRIPLE}\" ]; then\n"
    ));
    script.push_str("printf '%s\\n' 'preparing source-root musl LLVM host compiler runtime'\n");
    script.push_str("RUSTC_TARGET=\"$RUSTC_HOST_TRIPLE\"\n");
    push_first_stage_target_linker_wrapper(script, full_source_bound);
    script.push_str(&format!(
        "if [ ! -x \"$target_alias_dir/cc\" ] || [ ! -x \"$target_alias_dir/c++\" ] || [ ! -x \"$target_alias_dir/ar\" ] || [ ! -x \"$target_alias_dir/ranlib\" ]; then printf '%s\\n' 'source-root musl LLVM host wrapper tools are incomplete' >&2; exit {FIRST_STAGE_BUILD_FAILED_EXIT_CODE}; fi\n"
    ));
    push_first_stage_target_musl_libatomic_shim(script);
    script.push_str("MINICARGO_FLAGS=\"${MINICARGO_FLAGS:-} --target $RUSTC_HOST_TRIPLE\"\n");
    script.push_str("export MINICARGO_FLAGS\n");
    script.push_str(&format!(
        "target_static_stdcxx_archive=\"$target_musl_crt_dir/{FIRST_STAGE_TARGET_MUSL_LIBSTDCXX_STATIC_ARCHIVE}\"\n"
    ));
    script.push_str(&format!(
        "if [ ! -f \"$target_static_stdcxx_archive\" ]; then target_static_stdcxx_archive=\"$target_orig_cc_root/$TARGET_MUSL_SOURCE_ROOT_SYSROOT/lib/{FIRST_STAGE_TARGET_MUSL_LIBSTDCXX_STATIC_ARCHIVE}\"; fi\n"
    ));
    script.push_str("if [ -f \"$target_static_stdcxx_archive\" ]; then\n");
    script.push_str(&format!(
        "  rm -f \"$target_runtime_dir/{FIRST_STAGE_TARGET_MUSL_LIBSTDCXX_STATIC_ARCHIVE}\"; $COPY_PROGRAM \"$target_static_stdcxx_archive\" \"$target_runtime_dir/{FIRST_STAGE_TARGET_MUSL_LIBSTDCXX_STATIC_ARCHIVE}\"\n"
    ));
    script.push_str(&format!(
        "  LLVM_STATIC_STDCPP=\"$target_runtime_dir/{FIRST_STAGE_TARGET_MUSL_LIBSTDCXX_STATIC_ARCHIVE}\"\n"
    ));
    script.push_str("else\n");
    script.push_str(&format!(
        "  if [ ! -f \"$target_orig_cc_file\" ]; then printf '%s\\n' 'source-root musl libstdc++.a missing for LLVM host build' >&2; exit {FIRST_STAGE_BUILD_FAILED_EXIT_CODE}; fi\n"
    ));
    script.push_str("  printf '%s\\n' 'source-root musl libstdc++.a unavailable; continuing only for wrapper-backed synthetic route without LLVM_STATIC_STDCPP'\n");
    script.push_str("fi\n");
    script.push_str("CC_PROGRAM=\"$target_alias_dir/cc\"\n");
    script.push_str("CXX_PROGRAM=\"$target_alias_dir/c++\"\n");
    script.push_str("AR=\"$target_alias_dir/ar\"\n");
    script.push_str("RANLIB=\"$target_alias_dir/ranlib\"\n");
    script.push_str("CMAKE_C_COMPILER=\"$target_alias_dir/cc\"\n");
    script.push_str("CMAKE_CXX_COMPILER=\"$target_alias_dir/c++\"\n");
    script.push_str("CMAKE_AR=\"$target_alias_dir/ar\"\n");
    script.push_str("CMAKE_RANLIB=\"$target_alias_dir/ranlib\"\n");
    script.push_str("CMAKE_C_COMPILER_AR=\"$target_alias_dir/ar\"\n");
    script.push_str("CMAKE_CXX_COMPILER_AR=\"$target_alias_dir/ar\"\n");
    script.push_str("CMAKE_C_COMPILER_RANLIB=\"$target_alias_dir/ranlib\"\n");
    script.push_str("CMAKE_CXX_COMPILER_RANLIB=\"$target_alias_dir/ranlib\"\n");
    script.push_str("MRUSTC_CXXFLAGS=\"$MRUSTC_CXXFLAGS -static-libstdc++ -static-libgcc\"\n");
    if !full_source_bound {
        script.push_str("ZLIB_CFLAGS=\n");
        script.push_str("ZLIB_LIBS=\n");
    }
    script.push_str("CC=\"$CC_PROGRAM\"\n");
    script.push_str("CXX=\"$CXX_PROGRAM\"\n");
    script.push_str("CFLAGS=\"$ZLIB_CFLAGS\"\n");
    script.push_str("CPPFLAGS=\"$ZLIB_CFLAGS\"\n");
    script.push_str("CXXFLAGS=\"$MRUSTC_CXXFLAGS $ZLIB_CFLAGS\"\n");
    script.push_str("LDFLAGS=\"$ZLIB_LIBS\"\n");
    script.push_str("LIBS=\"$ZLIB_LIBS\"\n");
    script.push_str("if [ -n \"${LLVM_LINKER_FLAGS:-}\" ]; then LLVM_LINKER_FLAGS=\"-L$target_runtime_dir -lgcc -lunwind $LLVM_LINKER_FLAGS\"; else LLVM_LINKER_FLAGS=\"-L$target_runtime_dir -lgcc -lunwind\"; fi\n");
    script.push_str("export CC_PROGRAM CXX_PROGRAM CC CXX CFLAGS CPPFLAGS CXXFLAGS LDFLAGS LIBS AR RANLIB CMAKE_C_COMPILER CMAKE_CXX_COMPILER CMAKE_AR CMAKE_RANLIB CMAKE_C_COMPILER_AR CMAKE_CXX_COMPILER_AR CMAKE_C_COMPILER_RANLIB CMAKE_CXX_COMPILER_RANLIB LLVM_STATIC_STDCPP LLVM_LINKER_FLAGS\n");
    script.push_str(
        "printf '%s\\n' \"using source-root musl LLVM host wrappers: CC=$CC_PROGRAM CXX=$CXX_PROGRAM LLVM_STATIC_STDCPP=${LLVM_STATIC_STDCPP:-} LLVM_LINKER_FLAGS=$LLVM_LINKER_FLAGS\"\n",
    );
    script.push_str("fi\n");
}

pub(super) fn push_first_stage_build_commands(
    script: &mut String,
    patch_plan: &RustBootstrapPatchPlan,
    full_source_bound: bool,
) -> Result<(), RustSourceProviderError> {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    push_first_stage_build_pipeline(script, patch_plan, full_source_bound)?;
    push_first_stage_product_checks(script)
}

pub(super) fn push_first_stage_authenticated_version_metadata(script: &mut String) {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    let replacement = r#"	$V$(CXX) -o $@ -c $< $(CXXFLAGS) $(CPPFLAGS) -MMD -MP -MF $@.dep -D VERSION_GIT_FULLHASH=\"authenticated-mrustc-0.12.0\" -D VERSION_GIT_BRANCH=\"v0.12.0\" -D VERSION_GIT_SHORTHASH=\"v0.12.0\" -D VERSION_BUILDTIME=\"1970-01-01T00:00:00Z\" -D VERSION_GIT_ISDIRTY=0"#;
    script.push_str("mrustc_makefile=Makefile\n");
    script.push_str("mrustc_version_tmp=\"$BUILD_DIR/mrustc-authenticated-version.mk\"\n");
    script.push_str("mrustc_version_matches=0\n");
    script.push_str(&format!("mrustc_version_replacement={}\n", shell_quote(replacement)));
    script.push_str(": > \"$mrustc_version_tmp\"\n");
    script.push_str("while IFS= read -r line; do\n");
    script.push_str("  if [ \"$line\" = \"$mrustc_version_replacement\" ]; then\n");
    script.push_str("    mrustc_version_matches=$((mrustc_version_matches + 1))\n");
    script.push_str("    printf '%s\\n' \"$line\" >> \"$mrustc_version_tmp\"\n");
    script.push_str("  else\n");
    script.push_str("    case \"$line\" in\n");
    script.push_str("      *'-D VERSION_GIT_FULLHASH='*'-D VERSION_GIT_ISDIRTY='*) mrustc_version_matches=$((mrustc_version_matches + 1)); printf '%s\\n' \"$mrustc_version_replacement\" >> \"$mrustc_version_tmp\" ;;\n");
    script.push_str("      *) printf '%s\\n' \"$line\" >> \"$mrustc_version_tmp\" ;;\n");
    script.push_str("    esac\n");
    script.push_str("  fi\n");
    script.push_str("done < \"$mrustc_makefile\"\n");
    script.push_str(&format!(
        "if [ \"$mrustc_version_matches\" -ne 1 ]; then printf '%s\\n' 'mrustc Makefile must expose exactly one authenticated version metadata rule' >&2; exit {FIRST_STAGE_BUILD_FAILED_EXIT_CODE}; fi\n"
    ));
    script.push_str("$COPY_PROGRAM \"$mrustc_version_tmp\" \"$mrustc_makefile\"\n");
    script.push_str("rm -f \"$mrustc_version_tmp\"\n");
}

pub(super) fn push_first_stage_mrustc_ivar_bounds_fix(script: &mut String) {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    push_first_stage_exact_source_rewrite(
        script,
        "src/hir_typeck/expr_cs.cpp",
        "                                context.possible_ivar_vals[te->index].force_disable = true;",
        &[
            "                                if(te->index >= context.possible_ivar_vals.size()) {",
            "                                    context.possible_ivar_vals.resize(te->index + 1);",
            "                                }",
            "                                context.possible_ivar_vals[te->index].force_disable = true;",
        ],
        "mrustc-ivar-bounds",
    );
}

pub(super) fn push_generated_scratch_temp_environment(script: &mut String) {
    assert!(!GENERATED_SCRIPT_TEMP_DIR.is_empty());
    debug_assert!(!script.contains('\0'));
    script.push_str(&format!("TEMP_ROOT=\"$BUILD_DIR/{GENERATED_SCRIPT_TEMP_DIR}\"\n"));
    script.push_str("mkdir -p \"$BUILD_DIR\" \"$TEMP_ROOT\"\n");
    script.push_str("export TMPDIR=\"$TEMP_ROOT\"\nexport TMP=\"$TEMP_ROOT\"\nexport TEMP=\"$TEMP_ROOT\"\nexport TEMPDIR=\"$TEMP_ROOT\"\n");
    assert!(script.contains("export TMPDIR=\"$TEMP_ROOT\""));
}

fn push_first_stage_build_environment(script: &mut String, full_source_bound: bool) {
    script.push_str(
        "printf '%s\\n' \"verified sources manifest: $SOURCE_MANIFEST\"\nprintf '%s\\n' \"build dir: $BUILD_DIR\"\nprintf '%s\\n' \"output dir: $OUTPUT_DIR\"\n",
    );
    push_generated_scratch_temp_environment(script);
    script.push_str("$COPY_PROGRAM \"$RUST_ARCHIVE\" \"$MRUSTC_SOURCE/rustc-${RUSTC_VERSION}-src.tar.gz\"\n");
    script.push_str("cd \"$MRUSTC_SOURCE\"\n");
    if full_source_bound {
        push_first_stage_authenticated_version_metadata(script);
        push_first_stage_mrustc_ivar_bounds_fix(script);
    }
    push_first_stage_minicargo_workspace_boundary(script);
    script.push_str(concat!(
        "export RUSTC_TARGET MRUSTC_TARGET_VER RUSTC_VERSION\n",
        "export RUSTC_INSTALL_BINDIR=bin\n",
        "export OUTDIR_SUF=\n",
        "export CARGO_CFG_RUSTIX_NO_LINUX_RAW=1\n",
        "export CC=\"$CC_PROGRAM\"\n",
        "export CXX=\"$CXX_PROGRAM\"\n",
    ));
    if full_source_bound {
        script.push_str(concat!(
            "export CFLAGS=\"$ZLIB_CFLAGS $MANTLE_LINUX_HEADERS_CFLAGS\"\n",
            "export CPPFLAGS=\"$ZLIB_CFLAGS $MANTLE_LINUX_HEADERS_CFLAGS\"\n",
            "export CXXFLAGS=\"$MRUSTC_CXXFLAGS $ZLIB_CFLAGS $MANTLE_LINUX_HEADERS_CFLAGS\"\n",
        ));
    } else {
        script.push_str(concat!(
            "export CFLAGS=\"$ZLIB_CFLAGS\"\n",
            "export CPPFLAGS=\"$ZLIB_CFLAGS\"\n",
            "export CXXFLAGS=\"$MRUSTC_CXXFLAGS $ZLIB_CFLAGS\"\n",
        ));
    }
    script.push_str("export LDFLAGS=\"$ZLIB_LIBS\"\nexport LIBS=\"$ZLIB_LIBS\"\n");
}

pub(super) fn push_first_stage_build_pipeline(
    script: &mut String,
    patch_plan: &RustBootstrapPatchPlan,
    full_source_bound: bool,
) -> Result<(), RustSourceProviderError> {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    push_first_stage_build_environment(script, full_source_bound);
    push_first_stage_patch_plan_operations(
        script,
        patch_plan,
        RustBootstrapPatchPhase::BeforeFirstStageMainMake,
        full_source_bound,
    )?;
    script.push_str(&format!(
        "$MAKE_PROGRAM {FIRST_STAGE_MAKE_PARALLEL_ARG} CC=\"$CC\" CXX=\"$CXX\" CXXFLAGS=\"$CXXFLAGS\" LDFLAGS=\"$LDFLAGS\" LIBS=\"$LIBS\"\n"
    ));
    script.push_str(&format!(
        "$MAKE_PROGRAM {FIRST_STAGE_MAKE_PARALLEL_ARG} -f {FIRST_STAGE_MINICARGO_MAKEFILE} {FIRST_STAGE_MINICARGO_BINARY}\n"
    ));
    push_first_stage_patch_plan_operations(
        script,
        patch_plan,
        RustBootstrapPatchPhase::AfterFirstStageMinicargo,
        full_source_bound,
    )?;
    if full_source_bound {
        push_first_stage_busybox_patch_normalization(script);
    }
    script.push_str(&format!(
        "$MAKE_PROGRAM {FIRST_STAGE_MAKE_PARALLEL_ARG} -f {FIRST_STAGE_MINICARGO_MAKEFILE} RUSTCSRC\n"
    ));
    if full_source_bound {
        push_first_stage_busybox_patch_replacements(script);
    }
    push_first_stage_patch_plan_operations(
        script,
        patch_plan,
        RustBootstrapPatchPhase::AfterFirstStageRustSourceExtract,
        full_source_bound,
    )?;
    script.push_str(&format!(
        "$MAKE_PROGRAM {FIRST_STAGE_MAKE_PARALLEL_ARG} -f {FIRST_STAGE_MINICARGO_MAKEFILE} {FIRST_STAGE_TRANSLATED_RUSTC_BINARY}\n"
    ));
    script.push_str(&format!(
        "$MAKE_PROGRAM {FIRST_STAGE_MAKE_PARALLEL_ARG} -f {FIRST_STAGE_MINICARGO_MAKEFILE} {FIRST_STAGE_TRANSLATED_CARGO_BINARY}\n"
    ));
    for phase in [
        RustBootstrapPatchPhase::AfterFirstStageTranslatedCargo,
        RustBootstrapPatchPhase::FirstStageRunRustcHost,
        RustBootstrapPatchPhase::FirstStageRunRustcTarget,
    ] {
        push_first_stage_patch_plan_operations(script, patch_plan, phase, full_source_bound)?;
    }
    Ok(())
}

pub(super) fn push_first_stage_busybox_patch_normalization(script: &mut String) {
    push_fmt(
        script,
        format_args!(
            concat!(
                "mrustc_patch_file=rustc-${{RUSTC_VERSION}}-src.patch\n",
                "mrustc_patch_tmp=\"$BUILD_DIR/rustc-source-busybox.patch\"\n",
                "mrustc_patch_skip=false\nmrustc_patch_skipped=0\n",
                ": > \"$mrustc_patch_tmp\"\n",
                "while IFS= read -r line || [ -n \"$line\" ]; do\n",
                "  case \"$line\" in\n",
                "    '--- compiler/rustc_errors/src/lib.rs'|'--- compiler/rustc_middle/src/ty/sty.rs') mrustc_patch_skip=true; mrustc_patch_skipped=$((mrustc_patch_skipped + 1)) ;;\n",
                "    '--- '*) mrustc_patch_skip=false; printf '%s\\n' \"$line\" >> \"$mrustc_patch_tmp\" ;;\n",
                "    *) if [ \"$mrustc_patch_skip\" = false ]; then printf '%s\\n' \"$line\" >> \"$mrustc_patch_tmp\"; fi ;;\n",
                "  esac\n",
                "done < \"$mrustc_patch_file\"\n",
                "if [ \"$mrustc_patch_skipped\" -ne {skipped} ]; then printf '%s\\n' 'mrustc Rust patch lacks the exact BusyBox-incompatible section set' >&2; exit {exit}; fi\n",
                "$COPY_PROGRAM \"$mrustc_patch_tmp\" \"$mrustc_patch_file\"\n",
                "rm -f \"$mrustc_patch_tmp\"\n",
            ),
            skipped = FIRST_STAGE_BUSYBOX_PATCH_SKIPPED_SECTION_COUNT,
            exit = FIRST_STAGE_BUILD_FAILED_EXIT_CODE,
        ),
    );
}

pub(super) fn push_first_stage_busybox_patch_replacements(script: &mut String) {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    push_first_stage_exact_source_rewrite(
        script,
        "rustc-${RUSTC_VERSION}-src/compiler/rustc_errors/src/lib.rs",
        "rustc_data_structures::static_assert_size!(PResult<'_, bool>, 24);",
        &[
            "#[cfg(not(rust_compiler=\"mrustc\"))]",
            "rustc_data_structures::static_assert_size!(PResult<'_, bool>, 24);",
        ],
        "rustc-errors-presult",
    );
    push_first_stage_exact_source_rewrite(
        script,
        "rustc-${RUSTC_VERSION}-src/compiler/rustc_middle/src/ty/sty.rs",
        "        self.split_last().unwrap().1",
        &["        (**self).split_last().unwrap().1"],
        "rustc-middle-tys-inputs",
    );
}

pub(super) fn push_first_stage_exact_source_rewrite(
    script: &mut String,
    source_path: &str,
    original_line: &str,
    replacement_lines: &[&str],
    label: &str,
) {
    debug_assert!(!source_path.is_empty());
    debug_assert!(!replacement_lines.is_empty());
    let prefix = label.replace('-', "_");
    script.push_str(&format!("{prefix}_source={source_path}\n"));
    script.push_str(&format!("{prefix}_tmp=\"$BUILD_DIR/{label}.tmp\"\n{prefix}_matches=0\n"));
    script.push_str(&format!(": > \"${{{prefix}_tmp}}\"\nwhile IFS= read -r line || [ -n \"$line\" ]; do\n"));
    script.push_str(&format!("  if [ \"$line\" = {} ]; then\n", shell_quote(original_line)));
    for replacement_line in replacement_lines {
        script.push_str(&format!("    printf '%s\\n' {} >> \"${{{prefix}_tmp}}\"\n", shell_quote(replacement_line)));
    }
    script.push_str(&format!("    {prefix}_matches=$((\u{24}{{{prefix}_matches}} + 1))\n  else\n    printf '%s\\n' \"$line\" >> \"${{{prefix}_tmp}}\"\n  fi\ndone < \"${{{prefix}_source}}\"\n"));
    script.push_str(&format!("if [ \"${{{prefix}_matches}}\" -ne 1 ]; then printf '%s\\n' 'authenticated Rust source rewrite {label} did not match exactly once' >&2; exit {FIRST_STAGE_BUILD_FAILED_EXIT_CODE}; fi\n"));
    script.push_str(&format!(
        "$COPY_PROGRAM \"${{{prefix}_tmp}}\" \"${{{prefix}_source}}\"\nrm -f \"${{{prefix}_tmp}}\"\n"
    ));
}

pub(super) fn push_first_stage_product_checks(script: &mut String) -> Result<(), RustSourceProviderError> {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    push_required_relative_file_check(script, FIRST_STAGE_MRUSTC_BINARY, "mrustc build did not produce bin/mrustc");
    push_required_relative_file_check(
        script,
        FIRST_STAGE_MINICARGO_BINARY,
        "mrustc build did not produce bin/minicargo",
    );
    push_required_relative_file_check(
        script,
        FIRST_STAGE_TRANSLATED_RUSTC_BINARY,
        "mrustc build did not produce output/rustc",
    );
    push_required_relative_file_check(
        script,
        FIRST_STAGE_TRANSLATED_CARGO_BINARY,
        "mrustc build did not produce output/cargo",
    );
    push_required_relative_file_check(
        script,
        FIRST_STAGE_PREFIX_RUSTC_BINARY,
        "mrustc run_rustc did not produce prefix rustc",
    );
    push_required_relative_file_check(
        script,
        FIRST_STAGE_PREFIX_CARGO_BINARY,
        "mrustc run_rustc did not produce prefix cargo",
    );
    script.push_str("printf '%s\\n' \"Rust 1.90 first-stage products ready\"\n");
    Ok(())
}

pub(super) fn push_first_stage_patch_plan_operations(
    script: &mut String,
    patch_plan: &RustBootstrapPatchPlan,
    phase: RustBootstrapPatchPhase,
    full_source_bound: bool,
) -> Result<(), RustSourceProviderError> {
    for operation in patch_plan.operations.iter().filter(|operation| operation.phase == phase) {
        push_first_stage_patch_plan_operation(script, operation, full_source_bound)?;
    }
    Ok(())
}

pub(super) fn push_first_stage_patch_plan_operation(
    script: &mut String,
    operation: &RustBootstrapPatchOperation,
    full_source_bound: bool,
) -> Result<(), RustSourceProviderError> {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    match operation.kind {
        RustBootstrapPatchOperationKind::MinicargoBuildOutDir => push_first_stage_minicargo_build_out_dir_patch(script),
        RustBootstrapPatchOperationKind::MinicargoRustcThreads => {
            push_first_stage_minicargo_rustc_threads_patch(script)
        }
        RustBootstrapPatchOperationKind::MinicargoLlvmStaticArchiveTargets => {
            push_first_stage_minicargo_llvm_backtrace_patch(script)
        }
        RustBootstrapPatchOperationKind::SourceRootMuslLlvmRuntime => {
            push_first_stage_musl_host_llvm_runtime(script, full_source_bound)
        }
        RustBootstrapPatchOperationKind::RustExplicitSysroot => push_first_stage_rustc_explicit_sysroot_patch(script),
        RustBootstrapPatchOperationKind::RustcDriverRlib => push_first_stage_musl_rustc_driver_rlib_patch(script),
        RustBootstrapPatchOperationKind::RunRustcHostRuntime => {
            push_first_stage_run_rustc_host(script, full_source_bound)
        }
        RustBootstrapPatchOperationKind::RunRustcTargetRustlib => {
            push_first_stage_run_rustc_target(script, full_source_bound)
        }
        RustBootstrapPatchOperationKind::ProviderContractAssertion => {}
        unsupported => {
            return Err(RustSourceProviderError::Validate(format!(
                "unsupported first-stage script patch operation {unsupported:?}"
            )));
        }
    }
    Ok(())
}

pub(super) fn push_first_stage_minicargo_build_out_dir_patch(script: &mut String) {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    script.push_str(&format!("if [ \"$RUSTC_HOST_TRIPLE\" = \"{FIRST_STAGE_MUSL_TRIPLE}\" ]; then\n"));
    script.push_str("printf '%s\\n' 'normalizing minicargo build-script OUT_DIR for static musl compiler host'\n");
    script.push_str(&format!("minicargo_build_source={FIRST_STAGE_MINICARGO_BUILD_SOURCE}\n"));
    script.push_str(&format!(
        "if [ ! -f \"$minicargo_build_source\" ]; then printf '%s\\n' 'minicargo build.cpp missing before musl host OUT_DIR normalization' >&2; exit {FIRST_STAGE_BUILD_FAILED_EXIT_CODE}; fi\n"
    ));
    script.push_str("minicargo_out_dir_tmp=\"$BUILD_DIR/minicargo-build.cpp\"\n");
    script.push_str(&format!(
        "minicargo_out_dir_original={}\n",
        shell_quote(FIRST_STAGE_MINICARGO_OUT_DIR_ORIGINAL_LINE)
    ));
    script.push_str(&format!("minicargo_out_dir_marker={}\n", shell_quote(FIRST_STAGE_MINICARGO_OUT_DIR_PATCH_MARKER)));
    script
        .push_str(&format!("minicargo_out_dir_patch_line={}\n", shell_quote(FIRST_STAGE_MINICARGO_OUT_DIR_PATCH_LINE)));
    script.push_str("minicargo_out_dir_replaced=false\n");
    script.push_str("minicargo_out_dir_seen=false\n");
    script.push_str("minicargo_out_dir_pending=false\n");
    script.push_str(": > \"$minicargo_out_dir_tmp\"\n");
    script.push_str("while IFS= read -r line || [ -n \"$line\" ]; do\n");
    script.push_str("  if [ \"$minicargo_out_dir_pending\" = true ]; then\n");
    script.push_str("    if [ \"$line\" = \"$minicargo_out_dir_marker\" ]; then\n");
    script.push_str("      minicargo_out_dir_seen=true\n");
    script.push_str("    else\n");
    script.push_str("      printf '%s\\n' \"$minicargo_out_dir_marker\" >> \"$minicargo_out_dir_tmp\"\n");
    script.push_str("      printf '%s\\n' \"$minicargo_out_dir_patch_line\" >> \"$minicargo_out_dir_tmp\"\n");
    script.push_str("      printf '%s\\n' '    }' >> \"$minicargo_out_dir_tmp\"\n");
    script.push_str("      minicargo_out_dir_replaced=true\n");
    script.push_str("    fi\n");
    script.push_str("    minicargo_out_dir_pending=false\n");
    script.push_str("  fi\n");
    script.push_str("  if [ \"$line\" = \"$minicargo_out_dir_original\" ]; then\n");
    script.push_str("    printf '%s\\n' \"$line\" >> \"$minicargo_out_dir_tmp\"\n");
    script.push_str("    minicargo_out_dir_pending=true\n");
    script.push_str("  else\n");
    script.push_str("    printf '%s\\n' \"$line\" >> \"$minicargo_out_dir_tmp\"\n");
    script.push_str("  fi\n");
    script.push_str("done < \"$minicargo_build_source\"\n");
    script.push_str("if [ \"$minicargo_out_dir_pending\" = true ]; then\n");
    script.push_str("  printf '%s\\n' \"$minicargo_out_dir_marker\" >> \"$minicargo_out_dir_tmp\"\n");
    script.push_str("  printf '%s\\n' \"$minicargo_out_dir_patch_line\" >> \"$minicargo_out_dir_tmp\"\n");
    script.push_str("  printf '%s\\n' '    }' >> \"$minicargo_out_dir_tmp\"\n");
    script.push_str("  minicargo_out_dir_replaced=true\n");
    script.push_str("fi\n");
    script.push_str(&format!(
        "if [ \"$minicargo_out_dir_replaced\" = false ] && [ \"$minicargo_out_dir_seen\" = false ]; then printf '%s\\n' 'minicargo build.cpp lacks expected OUT_DIR line for musl host normalization' >&2; exit {FIRST_STAGE_BUILD_FAILED_EXIT_CODE}; fi\n"
    ));
    script.push_str("$COPY_PROGRAM \"$minicargo_out_dir_tmp\" \"$minicargo_build_source\"\n");
    script.push_str("rm -f \"$minicargo_out_dir_tmp\"\n");
    script.push_str("fi\n");
}

pub(super) fn first_stage_minicargo_makefile_llvm_config_build_patched_line() -> String {
    format!(
        "{FIRST_STAGE_MINICARGO_MAKEFILE_LLVM_CONFIG_BUILD_PATCHED_PREFIX} {FIRST_STAGE_MINICARGO_MAKEFILE_LLVM_STATIC_ARCHIVE_TARGETS}"
    )
}

pub(super) fn push_first_stage_minicargo_llvm_backtrace_patch(script: &mut String) {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    script.push_str(&format!("if [ \"$RUSTC_HOST_TRIPLE\" = \"{FIRST_STAGE_MUSL_TRIPLE}\" ]; then\n"));
    script.push_str("printf '%s\\n' 'disabling LLVM shared-tool and execinfo backtraces for source-root musl host'\n");
    script.push_str(&format!("minicargo_makefile={FIRST_STAGE_MINICARGO_MAKEFILE}\n"));
    script.push_str(&format!(
        "if [ ! -f \"$minicargo_makefile\" ]; then printf '%s\\n' 'minicargo Makefile missing before LLVM normalization' >&2; exit {FIRST_STAGE_BUILD_FAILED_EXIT_CODE}; fi\n"
    ));
    script.push_str("minicargo_llvm_tmp=\"$BUILD_DIR/minicargo-llvm-backtrace.mk\"\n");
    script.push_str("minicargo_llvm_options_replaced=false\n");
    script.push_str("minicargo_llvm_options_seen_patched=false\n");
    script.push_str("minicargo_llvm_config_replaced=false\n");
    script.push_str("minicargo_llvm_config_seen_patched=false\n");
    script.push_str(&format!(
        "minicargo_llvm_options_original={}\n",
        shell_quote(FIRST_STAGE_MINICARGO_MAKEFILE_LLVM_BACKTRACE_ORIGINAL_LINE)
    ));
    script.push_str(&format!(
        "minicargo_llvm_options_patched={}\n",
        shell_quote(FIRST_STAGE_MINICARGO_MAKEFILE_LLVM_BACKTRACE_PATCHED_LINE)
    ));
    script.push_str(&format!(
        "minicargo_llvm_config_original={}\n",
        shell_quote(FIRST_STAGE_MINICARGO_MAKEFILE_LLVM_CONFIG_BUILD_ORIGINAL_LINE)
    ));
    let minicargo_llvm_config_patched = first_stage_minicargo_makefile_llvm_config_build_patched_line();
    script.push_str(&format!("minicargo_llvm_config_patched={}\n", shell_quote(&minicargo_llvm_config_patched)));
    script.push_str("while IFS= read -r line; do\n");
    script.push_str("  if [ \"$line\" = \"$minicargo_llvm_options_original\" ]; then\n");
    script.push_str("    printf '%s\\n' \"$minicargo_llvm_options_patched\" >> \"$minicargo_llvm_tmp\"\n");
    script.push_str("    minicargo_llvm_options_replaced=true\n");
    script.push_str("  elif [ \"$line\" = \"$minicargo_llvm_config_original\" ]; then\n");
    script.push_str("    printf '%s\\n' \"$minicargo_llvm_config_patched\" >> \"$minicargo_llvm_tmp\"\n");
    script.push_str("    minicargo_llvm_config_replaced=true\n");
    script.push_str("  else\n");
    script.push_str("    if [ \"$line\" = \"$minicargo_llvm_options_patched\" ]; then minicargo_llvm_options_seen_patched=true; fi\n");
    script.push_str(
        "    if [ \"$line\" = \"$minicargo_llvm_config_patched\" ]; then minicargo_llvm_config_seen_patched=true; fi\n",
    );
    script.push_str("    printf '%s\\n' \"$line\" >> \"$minicargo_llvm_tmp\"\n");
    script.push_str("  fi\n");
    script.push_str("done < \"$minicargo_makefile\"\n");
    script.push_str(&format!(
        "if [ \"$minicargo_llvm_options_replaced\" = false ] && [ \"$minicargo_llvm_options_seen_patched\" = false ]; then printf '%s\\n' 'minicargo Makefile lacks expected LLVM CMake options line for musl normalization' >&2; exit {FIRST_STAGE_BUILD_FAILED_EXIT_CODE}; fi\n"
    ));
    script.push_str(&format!(
        "if [ \"$minicargo_llvm_config_replaced\" = false ] && [ \"$minicargo_llvm_config_seen_patched\" = false ]; then printf '%s\\n' 'minicargo Makefile lacks expected llvm-config build line for musl normalization' >&2; exit {FIRST_STAGE_BUILD_FAILED_EXIT_CODE}; fi\n"
    ));
    script.push_str("$COPY_PROGRAM \"$minicargo_llvm_tmp\" \"$minicargo_makefile\"\n");
    script.push_str("rm -f \"$minicargo_llvm_tmp\"\n");
    script.push_str("fi\n");
}

pub(super) fn push_first_stage_minicargo_rustc_threads_patch(script: &mut String) {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    script.push_str(&format!("if [ \"$RUSTC_HOST_TRIPLE\" = \"{FIRST_STAGE_MUSL_TRIPLE}\" ]; then\n"));
    script.push_str("printf '%s\\n' 'normalizing minicargo rustc worker threads for static musl compiler host'\n");
    script.push_str(&format!("minicargo_threads_source={FIRST_STAGE_MINICARGO_BUILD_SOURCE}\n"));
    script.push_str(&format!(
        "if [ ! -f \"$minicargo_threads_source\" ]; then printf '%s\\n' 'minicargo build.cpp missing before rustc thread normalization' >&2; exit {FIRST_STAGE_BUILD_FAILED_EXIT_CODE}; fi\n"
    ));
    script.push_str("minicargo_threads_tmp=\"$BUILD_DIR/minicargo-rustc-threads-build.cpp\"\n");
    script.push_str(&format!(
        "minicargo_threads_anchor={}\n",
        shell_quote(FIRST_STAGE_MINICARGO_RUSTC_FORCE_UNSTABLE_LINE)
    ));
    script.push_str(&format!(
        "minicargo_threads_marker_line={}\n",
        shell_quote(FIRST_STAGE_MINICARGO_RUSTC_THREADS_MARKER_LINE)
    ));
    script.push_str(&format!(
        "minicargo_threads_flag_line={}\n",
        shell_quote(FIRST_STAGE_MINICARGO_RUSTC_THREADS_FLAG_LINE)
    ));
    script.push_str(&format!(
        "minicargo_threads_value_line={}\n",
        shell_quote(FIRST_STAGE_MINICARGO_RUSTC_THREADS_VALUE_LINE)
    ));
    script.push_str("minicargo_threads_inserted=false\n");
    script.push_str("minicargo_threads_pending=false\n");
    script.push_str("minicargo_threads_seen=false\n");
    script.push_str(": > \"$minicargo_threads_tmp\"\n");
    script.push_str("while IFS= read -r line || [ -n \"$line\" ]; do\n");
    script.push_str("  if [ \"$minicargo_threads_pending\" = true ]; then\n");
    script.push_str("    if [ \"$line\" = \"$minicargo_threads_marker_line\" ]; then\n");
    script.push_str("      minicargo_threads_seen=true\n");
    script.push_str("    else\n");
    script.push_str("      printf '%s\\n' \"$minicargo_threads_marker_line\" >> \"$minicargo_threads_tmp\"\n");
    script.push_str("      printf '%s\\n' \"$minicargo_threads_flag_line\" >> \"$minicargo_threads_tmp\"\n");
    script.push_str("      printf '%s\\n' \"$minicargo_threads_value_line\" >> \"$minicargo_threads_tmp\"\n");
    script.push_str("      minicargo_threads_inserted=true\n");
    script.push_str("    fi\n");
    script.push_str("    minicargo_threads_pending=false\n");
    script.push_str("  fi\n");
    script.push_str("  printf '%s\\n' \"$line\" >> \"$minicargo_threads_tmp\"\n");
    script.push_str("  if [ \"$line\" = \"$minicargo_threads_anchor\" ]; then minicargo_threads_pending=true; fi\n");
    script.push_str("done < \"$minicargo_threads_source\"\n");
    script.push_str("if [ \"$minicargo_threads_pending\" = true ]; then\n");
    script.push_str("  printf '%s\\n' \"$minicargo_threads_marker_line\" >> \"$minicargo_threads_tmp\"\n");
    script.push_str("  printf '%s\\n' \"$minicargo_threads_flag_line\" >> \"$minicargo_threads_tmp\"\n");
    script.push_str("  printf '%s\\n' \"$minicargo_threads_value_line\" >> \"$minicargo_threads_tmp\"\n");
    script.push_str("  minicargo_threads_inserted=true\n");
    script.push_str("fi\n");
    script.push_str(&format!(
        "if [ \"$minicargo_threads_inserted\" = false ] && [ \"$minicargo_threads_seen\" = false ]; then printf '%s\\n' 'minicargo build.cpp lacks expected rustc force-unstable line for thread normalization' >&2; exit {FIRST_STAGE_BUILD_FAILED_EXIT_CODE}; fi\n"
    ));
    script.push_str("$COPY_PROGRAM \"$minicargo_threads_tmp\" \"$minicargo_threads_source\"\n");
    script.push_str("rm -f \"$minicargo_threads_tmp\"\n");
    script.push_str("fi\n");
}

pub(super) fn push_first_stage_rustc_explicit_sysroot_patch(script: &mut String) {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    script.push_str(&format!("if [ \"$RUSTC_HOST_TRIPLE\" = \"{FIRST_STAGE_MUSL_TRIPLE}\" ]; then\n"));
    script.push_str("printf '%s\\n' 'normalizing Rust explicit sysroot handling for static musl rustc'\n");
    script.push_str(&format!("rustc_config_source={FIRST_STAGE_RUSTC_CONFIG_SOURCE}\n"));
    script.push_str(&format!(
        "if [ ! -f \"$rustc_config_source\" ]; then printf '%s\\n' 'rustc_session config.rs missing before sysroot normalization' >&2; exit {FIRST_STAGE_BUILD_FAILED_EXIT_CODE}; fi\n"
    ));
    script.push_str("rustc_config_tmp=\"$BUILD_DIR/rustc-session-config-sysroot.rs\"\n");
    script.push_str(&format!(
        "rustc_sysroot_original_line={}\n",
        shell_quote(FIRST_STAGE_RUSTC_CONFIG_SYSROOT_ORIGINAL_LINE)
    ));
    script.push_str(&format!(
        "rustc_sysroot_replacement_line_1={}\n",
        shell_quote(FIRST_STAGE_RUSTC_CONFIG_SYSROOT_REPLACEMENT_LINE_1)
    ));
    script.push_str(&format!(
        "rustc_sysroot_replacement_line_2={}\n",
        shell_quote(FIRST_STAGE_RUSTC_CONFIG_SYSROOT_REPLACEMENT_LINE_2)
    ));
    script.push_str(&format!(
        "rustc_sysroot_replacement_line_3={}\n",
        shell_quote(FIRST_STAGE_RUSTC_CONFIG_SYSROOT_REPLACEMENT_LINE_3)
    ));
    script.push_str(&format!(
        "rustc_sysroot_replacement_line_4={}\n",
        shell_quote(FIRST_STAGE_RUSTC_CONFIG_SYSROOT_REPLACEMENT_LINE_4)
    ));
    script.push_str("rustc_sysroot_replaced=false\n");
    script.push_str("rustc_sysroot_seen=false\n");
    script.push_str(": > \"$rustc_config_tmp\"\n");
    script.push_str("while IFS= read -r line || [ -n \"$line\" ]; do\n");
    script.push_str("  if [ \"$line\" = \"$rustc_sysroot_original_line\" ]; then\n");
    script.push_str("    printf '%s\\n' \"$rustc_sysroot_replacement_line_1\" >> \"$rustc_config_tmp\"\n");
    script.push_str("    printf '%s\\n' \"$rustc_sysroot_replacement_line_2\" >> \"$rustc_config_tmp\"\n");
    script.push_str("    printf '%s\\n' \"$rustc_sysroot_replacement_line_3\" >> \"$rustc_config_tmp\"\n");
    script.push_str("    printf '%s\\n' \"$rustc_sysroot_replacement_line_4\" >> \"$rustc_config_tmp\"\n");
    script.push_str("    rustc_sysroot_replaced=true\n");
    script.push_str("  else\n");
    script.push_str("    printf '%s\\n' \"$line\" >> \"$rustc_config_tmp\"\n");
    script.push_str("    if [ \"$line\" = \"$rustc_sysroot_replacement_line_1\" ]; then rustc_sysroot_seen=true; fi\n");
    script.push_str("  fi\n");
    script.push_str("done < \"$rustc_config_source\"\n");
    script.push_str(&format!(
        "if [ \"$rustc_sysroot_replaced\" = false ] && [ \"$rustc_sysroot_seen\" = false ]; then printf '%s\\n' 'rustc_session Sysroot::new no longer has expected default_sysroot shape' >&2; exit {FIRST_STAGE_BUILD_FAILED_EXIT_CODE}; fi\n"
    ));
    script.push_str("$COPY_PROGRAM \"$rustc_config_tmp\" \"$rustc_config_source\"\n");
    script.push_str("rm -f \"$rustc_config_tmp\"\n");
    script.push_str("fi\n");
}

pub(super) fn push_first_stage_musl_rustc_driver_rlib_patch(script: &mut String) {
    push_musl_rustc_driver_rlib_patch(script, &MuslRustcDriverRlibPatchSpec {
        host_var: "RUSTC_HOST_TRIPLE",
        indent: "",
        label_prefix: "",
        manifest_expr: FIRST_STAGE_RUSTC_DRIVER_MANIFEST,
        tmp_expr: "\"$BUILD_DIR/rustc-driver-Cargo.toml\"",
        exit_code: FIRST_STAGE_BUILD_FAILED_EXIT_CODE,
        commit_cmd: "$COPY_PROGRAM \"$rustc_driver_manifest_tmp\" \"$rustc_driver_manifest\"\nrm -f \"$rustc_driver_manifest_tmp\"\n",
    });
}

pub(super) fn push_first_stage_run_rustc_host(script: &mut String, full_source_bound: bool) {
    script.push_str("RUSTC_TARGET=\"$RUSTC_HOST_TRIPLE\"\n");
    push_first_stage_target_linker_wrapper(script, full_source_bound);
    push_first_stage_musl_proc_macro_runtime(script);
    push_first_stage_run_rustc_dylib_ext(script);
    script.push_str(&format!(
        "if [ -n \"$RUN_RUSTC_DYLIB_EXT\" ]; then $MAKE_PROGRAM {FIRST_STAGE_MAKE_PARALLEL_ARG} -C {FIRST_STAGE_RUN_RUSTC_DIR} DYLIB_EXT=\"$RUN_RUSTC_DYLIB_EXT\"; else $MAKE_PROGRAM {FIRST_STAGE_MAKE_PARALLEL_ARG} -C {FIRST_STAGE_RUN_RUSTC_DIR}; fi\n"
    ));
}

pub(super) fn push_first_stage_musl_proc_macro_runtime(script: &mut String) {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    push_first_stage_musl_proc_macro_runtime_setup(script);
    push_first_stage_musl_proc_macro_runtime_patch(script);
}

pub(super) fn push_first_stage_musl_proc_macro_runtime_setup(script: &mut String) {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    script.push_str(&format!(
        "if [ \"$RUSTC_TARGET\" = \"{FIRST_STAGE_MUSL_TRIPLE}\" ] && [ \"$RUSTC_PROVIDER_TARGET_TRIPLE\" = \"{FIRST_STAGE_MUSL_TRIPLE}\" ]; then\n"
    ));
    script.push_str("printf '%s\\n' 'preparing source-root musl proc-macro runtime search path'\n");
    script.push_str(&format!(
        "target_musl_shared_libc=\"$target_musl_crt_dir/{FIRST_STAGE_TARGET_MUSL_LIBC_SHARED_OBJECT}\"\n"
    ));
    script.push_str(&format!(
        "if [ ! -f \"$target_musl_shared_libc\" ]; then printf '%s\\n' 'source-root musl libc.so missing for proc-macro runtime' >&2; exit {FIRST_STAGE_BUILD_FAILED_EXIT_CODE}; fi\n"
    ));
    script.push_str(&format!(
        "rm -f \"$target_runtime_dir/{FIRST_STAGE_TARGET_MUSL_LIBC_SHARED_OBJECT}\"; $COPY_PROGRAM \"$target_musl_shared_libc\" \"$target_runtime_dir/{FIRST_STAGE_TARGET_MUSL_LIBC_SHARED_OBJECT}\"\n"
    ));
    script.push_str(&format!("run_rustc_makefile={FIRST_STAGE_RUN_RUSTC_DIR}/Makefile\n"));
    script.push_str(&format!(
        "if [ ! -f \"$run_rustc_makefile\" ]; then printf '%s\\n' 'mrustc run_rustc Makefile missing before proc-macro runtime normalization' >&2; exit {FIRST_STAGE_BUILD_FAILED_EXIT_CODE}; fi\n"
    ));
    script.push_str("run_rustc_ld_tmp=\"$BUILD_DIR/run-rustc-Makefile\"\n");
    script
        .push_str(&format!("run_rustc_ld_original_line={}\n", shell_quote(FIRST_STAGE_RUN_RUSTC_LD_LIBRARY_PATH_LINE)));
    script.push_str(&format!(
        "run_rustc_ld_runtime_line=\"{}\"\n",
        FIRST_STAGE_RUN_RUSTC_RUNTIME_LD_LIBRARY_PATH_TEMPLATE
    ));
    script
        .push_str(&format!("run_rustc_stage2_original_line={}\n", shell_quote(FIRST_STAGE_RUN_RUSTC_STAGE2_ENV_LINE)));
    script.push_str(&format!(
        "run_rustc_stage2_runtime_line={}\n",
        shell_quote(FIRST_STAGE_RUN_RUSTC_STAGE2_RUNTIME_ENV_LINE)
    ));
    script.push_str(&format!("run_rustc_final_original_line={}\n", shell_quote(FIRST_STAGE_RUN_RUSTC_FINAL_ENV_LINE)));
    script.push_str(&format!(
        "run_rustc_final_prefix2_line={}\n",
        shell_quote(FIRST_STAGE_RUN_RUSTC_FINAL_PREFIX2_ENV_LINE)
    ));
    script.push_str("run_rustc_ld_replaced=false\n");
    script.push_str("run_rustc_ld_seen_runtime=false\n");
    script.push_str("run_rustc_stage2_replaced=false\n");
    script.push_str("run_rustc_stage2_seen_runtime=false\n");
    script.push_str("run_rustc_final_replaced=false\n");
    script.push_str("run_rustc_final_seen_prefix2=false\n");
}

pub(super) fn push_first_stage_replaced_or_seen_guards(script: &mut String, guards: &[(&str, &str, &str)]) {
    for &(replaced_var, seen_var, message) in guards {
        push_fmt(
            script,
            format_args!(
                "if [ \"${replaced_var}\" = false ] && [ \"${seen_var}\" = false ]; then printf '%s\\n' '{message}' >&2; exit {FIRST_STAGE_BUILD_FAILED_EXIT_CODE}; fi\n"
            ),
        );
    }
}

pub(super) fn push_first_stage_musl_proc_macro_runtime_patch(script: &mut String) {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    script.push_str(concat!(
        ": > \"$run_rustc_ld_tmp\"\n",
        "while IFS= read -r line || [ -n \"$line\" ]; do\n",
        "  if [ \"$line\" = \"$run_rustc_ld_original_line\" ]; then\n",
        "    printf '%s\\n' \"$run_rustc_ld_runtime_line\" >> \"$run_rustc_ld_tmp\"\n",
        "    run_rustc_ld_replaced=true\n",
        "  elif [ \"$line\" = \"$run_rustc_ld_runtime_line\" ]; then\n",
        "    printf '%s\\n' \"$line\" >> \"$run_rustc_ld_tmp\"\n",
        "    run_rustc_ld_seen_runtime=true\n",
        "  elif [ \"$line\" = \"$run_rustc_stage2_original_line\" ]; then\n",
        "    printf '%s\\n' \"$run_rustc_stage2_runtime_line\" >> \"$run_rustc_ld_tmp\"\n",
        "    run_rustc_stage2_replaced=true\n",
        "  elif [ \"$line\" = \"$run_rustc_stage2_runtime_line\" ]; then\n",
        "    printf '%s\\n' \"$line\" >> \"$run_rustc_ld_tmp\"\n",
        "    run_rustc_stage2_seen_runtime=true\n",
        "  elif [ \"$line\" = \"$run_rustc_final_original_line\" ]; then\n",
        "    printf '%s\\n' \"$run_rustc_final_prefix2_line\" >> \"$run_rustc_ld_tmp\"\n",
        "    run_rustc_final_replaced=true\n",
        "  elif [ \"$line\" = \"$run_rustc_final_prefix2_line\" ]; then\n",
        "    printf '%s\\n' \"$line\" >> \"$run_rustc_ld_tmp\"\n",
        "    run_rustc_final_seen_prefix2=true\n",
        "  else\n",
        "    printf '%s\\n' \"$line\" >> \"$run_rustc_ld_tmp\"\n",
        "  fi\n",
        "done < \"$run_rustc_makefile\"\n",
    ));
    push_first_stage_replaced_or_seen_guards(script, &[
        (
            "run_rustc_ld_replaced",
            "run_rustc_ld_seen_runtime",
            "mrustc run_rustc Makefile lacks expected LD_LIBRARY_PATH line for proc-macro runtime normalization",
        ),
        (
            "run_rustc_stage2_replaced",
            "run_rustc_stage2_seen_runtime",
            "mrustc run_rustc Makefile lacks expected stage2 Cargo env line for runtime normalization",
        ),
        (
            "run_rustc_final_replaced",
            "run_rustc_final_seen_prefix2",
            "mrustc run_rustc Makefile lacks expected final rustc Cargo env line for prefix-2 host normalization",
        ),
    ]);
    script.push_str("$COPY_PROGRAM \"$run_rustc_ld_tmp\" \"$run_rustc_makefile\"\nrm -f \"$run_rustc_ld_tmp\"\n");
    push_first_stage_run_rustc_static_sysroot_patch(script);
    push_first_stage_run_rustc_cargo_all_static_patch(script);
    script.push_str("fi\n");
}

pub(super) fn push_first_stage_run_rustc_cargo_all_static_patch(script: &mut String) {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    script.push_str("printf '%s\\n' 'normalizing run_rustc Cargo static feature set for source-root musl host'\n");
    script.push_str("run_rustc_cargo_tmp=\"$BUILD_DIR/run-rustc-cargo-all-static-Makefile\"\n");
    script
        .push_str(&format!("run_rustc_cargo_original_line={}\n", shell_quote(FIRST_STAGE_RUN_RUSTC_CARGO_BUILD_LINE)));
    script.push_str(&format!(
        "run_rustc_cargo_patched_line={}\n",
        shell_quote(FIRST_STAGE_RUN_RUSTC_CARGO_BUILD_ALL_STATIC_LINE)
    ));
    script.push_str("run_rustc_cargo_replaced=false\n");
    script.push_str("run_rustc_cargo_seen_patched=false\n");
    script.push_str(": > \"$run_rustc_cargo_tmp\"\n");
    script.push_str("while IFS= read -r line || [ -n \"$line\" ]; do\n");
    script.push_str("  if [ \"$line\" = \"$run_rustc_cargo_original_line\" ]; then\n");
    script.push_str("    printf '%s\\n' \"$run_rustc_cargo_patched_line\" >> \"$run_rustc_cargo_tmp\"\n");
    script.push_str("    run_rustc_cargo_replaced=true\n");
    script.push_str("  elif [ \"$line\" = \"$run_rustc_cargo_patched_line\" ]; then\n");
    script.push_str("    printf '%s\\n' \"$line\" >> \"$run_rustc_cargo_tmp\"\n");
    script.push_str("    run_rustc_cargo_seen_patched=true\n");
    script.push_str("  else\n");
    script.push_str("    printf '%s\\n' \"$line\" >> \"$run_rustc_cargo_tmp\"\n");
    script.push_str("  fi\n");
    script.push_str("done < \"$run_rustc_makefile\"\n");
    script.push_str(&format!(
        "if [ \"$run_rustc_cargo_replaced\" = false ] && [ \"$run_rustc_cargo_seen_patched\" = false ]; then printf '%s\\n' 'mrustc run_rustc Makefile lacks expected Cargo build line for all-static normalization' >&2; exit {FIRST_STAGE_BUILD_FAILED_EXIT_CODE}; fi\n"
    ));
    script.push_str("$COPY_PROGRAM \"$run_rustc_cargo_tmp\" \"$run_rustc_makefile\"\n");
    script.push_str("rm -f \"$run_rustc_cargo_tmp\"\n");
}

pub(super) fn push_first_stage_run_rustc_static_sysroot_patch(script: &mut String) {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    push_first_stage_run_rustc_static_sysroot_setup(script);
    push_first_stage_run_rustc_static_sysroot_rewrite(script);
}

pub(super) fn push_first_stage_run_rustc_static_sysroot_setup(script: &mut String) {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    script.push_str("printf '%s\\n' 'normalizing run_rustc static rustc sysroot wrappers'\n");
    script.push_str("run_rustc_sysroot_tmp=\"$BUILD_DIR/run-rustc-sysroot-Makefile\"\n");
    script.push_str(&format!("run_rustc_stage1_rule={}\n", shell_quote(FIRST_STAGE_RUN_RUSTC_STAGE1_RUSTC_RULE_LINE)));
    script.push_str(&format!("run_rustc_stage2_rule={}\n", shell_quote(FIRST_STAGE_RUN_RUSTC_STAGE2_RUSTC_RULE_LINE)));
    script.push_str(&format!("run_rustc_copy_line={}\n", shell_quote(FIRST_STAGE_RUN_RUSTC_COPY_PREREQ_LINE)));
    script.push_str(&format!(
        "run_rustc_stage_symlink_line={}\n",
        shell_quote(FIRST_STAGE_RUN_RUSTC_STAGE_SYSROOT_SYMLINK_LINE)
    ));
    script.push_str("run_rustc_stage1_wrapper_line=\"\tprintf '#!/bin/sh\\nLD_LIBRARY_PATH=\\\"$target_runtime_dir:\\$(abspath \\$(PREFIX_2)lib):\\$(abspath \\$(LIBDIR))\\\" \\\"$target_runtime_dir/libc.so\\\" \\\"\\$\\$0.bin\\\" --sysroot \\\"\\$(abspath \\$(PREFIX_S))\\\" \\\"\\$\\$@\\\"\\n' >\\$@\"\n");
    script.push_str("run_rustc_stage2_wrapper_line=\"\tprintf '#!/bin/sh\\nLD_LIBRARY_PATH=\\\"$target_runtime_dir:\\$(abspath \\$(PREFIX_2)lib):\\$(abspath \\$(LIBDIR))\\\" \\\"$target_runtime_dir/libc.so\\\" \\\"\\$\\$0.bin\\\" --sysroot \\\"\\$(abspath \\$(PREFIX_2))\\\" \\\"\\$\\$@\\\"\\n' >\\$@\"\n");
    script.push_str(&format!("run_rustc_chmod_line={}\n", shell_quote(FIRST_STAGE_RUN_RUSTC_CHMOD_LINE)));
    script
        .push_str(&format!("run_rustc_final_wrapper_line={}\n", shell_quote(FIRST_STAGE_RUN_RUSTC_FINAL_WRAPPER_LINE)));
    script.push_str(&format!(
        "run_rustc_final_symlink_line={}\n",
        shell_quote(FIRST_STAGE_RUN_RUSTC_FINAL_SYSROOT_SYMLINK_LINE)
    ));
    script.push_str(&format!(
        "run_rustc_final_sysroot_wrapper_line={}\n",
        shell_quote(FIRST_STAGE_RUN_RUSTC_FINAL_SYSROOT_WRAPPER_LINE)
    ));
    script.push_str("run_rustc_rule_context=\n");
    script.push_str("run_rustc_stage1_wrapper_replaced=false\n");
    script.push_str("run_rustc_stage1_wrapper_seen=false\n");
    script.push_str("run_rustc_stage2_wrapper_replaced=false\n");
    script.push_str("run_rustc_stage2_wrapper_seen=false\n");
    script.push_str("run_rustc_final_symlink_seen=false\n");
    script.push_str("run_rustc_final_wrapper_replaced=false\n");
    script.push_str("run_rustc_final_wrapper_seen=false\n");
    script.push_str(": > \"$run_rustc_sysroot_tmp\"\n");
}

const FIRST_STAGE_RUN_RUSTC_STATIC_SYSROOT_REWRITE_LOOP: &str = concat!(
    "while IFS= read -r line || [ -n \"$line\" ]; do\n",
    "  if [ \"$line\" = \"$run_rustc_stage1_rule\" ]; then\n",
    "    run_rustc_rule_context=stage1\n",
    "    printf '%s\\n' \"$line\" >> \"$run_rustc_sysroot_tmp\"\n",
    "  elif [ \"$line\" = \"$run_rustc_stage2_rule\" ]; then\n",
    "    run_rustc_rule_context=stage2\n",
    "    printf '%s\\n' \"$line\" >> \"$run_rustc_sysroot_tmp\"\n",
    "  elif [ \"$line\" = \"$run_rustc_copy_line\" ] && [ \"$run_rustc_rule_context\" = stage1 ]; then\n",
    "    printf '%s\\n' \"$run_rustc_stage_symlink_line\" >> \"$run_rustc_sysroot_tmp\"\n",
    "    printf '%s\\n' \"$run_rustc_stage1_wrapper_line\" >> \"$run_rustc_sysroot_tmp\"\n",
    "    printf '%s\\n' \"$run_rustc_chmod_line\" >> \"$run_rustc_sysroot_tmp\"\n",
    "    run_rustc_stage1_wrapper_replaced=true\n",
    "    run_rustc_rule_context=\n",
    "  elif [ \"$line\" = \"$run_rustc_copy_line\" ] && [ \"$run_rustc_rule_context\" = stage2 ]; then\n",
    "    printf '%s\\n' \"$run_rustc_stage_symlink_line\" >> \"$run_rustc_sysroot_tmp\"\n",
    "    printf '%s\\n' \"$run_rustc_stage2_wrapper_line\" >> \"$run_rustc_sysroot_tmp\"\n",
    "    printf '%s\\n' \"$run_rustc_chmod_line\" >> \"$run_rustc_sysroot_tmp\"\n",
    "    run_rustc_stage2_wrapper_replaced=true\n",
    "    run_rustc_rule_context=\n",
    "  elif [ \"$line\" = \"$run_rustc_stage1_wrapper_line\" ]; then\n",
    "    printf '%s\\n' \"$line\" >> \"$run_rustc_sysroot_tmp\"\n",
    "    run_rustc_stage1_wrapper_seen=true\n",
    "    run_rustc_rule_context=\n",
    "  elif [ \"$line\" = \"$run_rustc_stage2_wrapper_line\" ]; then\n",
    "    printf '%s\\n' \"$line\" >> \"$run_rustc_sysroot_tmp\"\n",
    "    run_rustc_stage2_wrapper_seen=true\n",
    "    run_rustc_rule_context=\n",
    "  elif [ \"$line\" = \"$run_rustc_final_wrapper_line\" ]; then\n",
    "    printf '%s\\n' \"$run_rustc_final_symlink_line\" >> \"$run_rustc_sysroot_tmp\"\n",
    "    printf '%s\\n' \"$run_rustc_final_sysroot_wrapper_line\" >> \"$run_rustc_sysroot_tmp\"\n",
    "    run_rustc_final_symlink_seen=true\n",
    "    run_rustc_final_wrapper_replaced=true\n",
    "    run_rustc_rule_context=\n",
    "  elif [ \"$line\" = \"$run_rustc_final_symlink_line\" ]; then\n",
    "    printf '%s\\n' \"$line\" >> \"$run_rustc_sysroot_tmp\"\n",
    "    run_rustc_final_symlink_seen=true\n",
    "    run_rustc_rule_context=\n",
    "  elif [ \"$line\" = \"$run_rustc_final_sysroot_wrapper_line\" ]; then\n",
    "    printf '%s\\n' \"$line\" >> \"$run_rustc_sysroot_tmp\"\n",
    "    run_rustc_final_wrapper_seen=true\n",
    "    run_rustc_rule_context=\n",
    "  else\n",
    "    printf '%s\\n' \"$line\" >> \"$run_rustc_sysroot_tmp\"\n",
    "  fi\n",
    "done < \"$run_rustc_makefile\"\n",
);

pub(super) fn push_first_stage_run_rustc_static_sysroot_rewrite(script: &mut String) {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    script.push_str(FIRST_STAGE_RUN_RUSTC_STATIC_SYSROOT_REWRITE_LOOP);
    push_first_stage_replaced_or_seen_guards(script, &[
        (
            "run_rustc_stage1_wrapper_replaced",
            "run_rustc_stage1_wrapper_seen",
            "mrustc run_rustc Makefile lacks expected stage1 rustc copy rule for sysroot normalization",
        ),
        (
            "run_rustc_stage2_wrapper_replaced",
            "run_rustc_stage2_wrapper_seen",
            "mrustc run_rustc Makefile lacks expected stage2 rustc copy rule for sysroot normalization",
        ),
    ]);
    push_fmt(
        script,
        format_args!(
            "if [ \"$run_rustc_final_symlink_seen\" = false ]; then printf '%s\\n' 'mrustc run_rustc Makefile lacks expected final rustc symlink rule for sysroot normalization' >&2; exit {FIRST_STAGE_BUILD_FAILED_EXIT_CODE}; fi\n"
        ),
    );
    push_first_stage_replaced_or_seen_guards(script, &[(
        "run_rustc_final_wrapper_replaced",
        "run_rustc_final_wrapper_seen",
        "mrustc run_rustc Makefile lacks expected final rustc wrapper for sysroot normalization",
    )]);
    script.push_str(
        "$COPY_PROGRAM \"$run_rustc_sysroot_tmp\" \"$run_rustc_makefile\"\nrm -f \"$run_rustc_sysroot_tmp\"\n",
    );
}

pub(super) fn push_first_stage_run_rustc_target(script: &mut String, full_source_bound: bool) {
    debug_assert!(script.len() <= script.capacity());
    debug_assert!(!script.contains('\0'));
    script.push_str("if [ \"$RUSTC_PROVIDER_TARGET_TRIPLE\" != \"$RUSTC_HOST_TRIPLE\" ]; then\n");
    script.push_str("RUSTC_TARGET=\"$RUSTC_PROVIDER_TARGET_TRIPLE\"\n");
    push_first_stage_target_linker_wrapper(script, full_source_bound);
    push_first_stage_run_rustc_dylib_ext(script);
    script.push_str(&format!("target_outdir_suffix={FIRST_STAGE_TARGET_OUTDIR_SUFFIX}-\"$RUSTC_TARGET\"\n"));
    script.push_str(&format!("target_prefix_s={FIRST_STAGE_TARGET_PREFIX_S_DIR}\n"));
    script.push_str("target_libdir=\"$target_prefix_s/lib/rustlib/$RUSTC_TARGET/lib\"\n");
    script.push_str("target_libstd=\"$target_libdir/libstd.rlib\"\n");
    script.push_str("target_minicargo_flags=\"--target $RUSTC_TARGET\"\n");
    script.push_str("target_bin_dir=\"$target_prefix_s/bin\"\n");
    script.push_str("target_std_env_arch=${RUSTC_TARGET%%-*}\n");
    script.push_str("target_sysroot_source=\"rustc-${RUSTC_VERSION}-src/library/sysroot\"\n");
    script.push_str("mkdir -p \"$target_bin_dir\" \"$target_libdir\"\n");
    script.push_str("$COPY_PROGRAM output/rustc \"$target_bin_dir/rustc\"\n");
    script.push_str("$COPY_PROGRAM output/cargo \"$target_bin_dir/cargo\"\n");
    script.push_str("chmod +x \"$target_bin_dir/rustc\" \"$target_bin_dir/cargo\"\n");
    script.push_str(
        "STD_ENV_ARCH=\"$target_std_env_arch\" MRUSTC_PATH=\"$(pwd)/$target_bin_dir/rustc\" bin/minicargo --vendor-dir \"rustc-${RUSTC_VERSION}-src/vendor\" --script-overrides \"script-overrides/stable-${RUSTC_VERSION}-linux/\" --output-dir \"$target_libdir\" $target_minicargo_flags \"$target_sysroot_source\"\n",
    );
    script.push_str(&format!(
        "if [ ! -f \"$target_libstd\" ]; then printf '%s\\n' 'target rustlib build did not produce libstd.rlib' >&2; exit {FIRST_STAGE_BUILD_FAILED_EXIT_CODE}; fi\n"
    ));
    script.push_str(&format!("prefix_target_libdir={FIRST_STAGE_PREFIX_DIR}/lib/rustlib/\"$RUSTC_TARGET\"/lib\n"));
    script.push_str("mkdir -p \"$prefix_target_libdir\"\n");
    script.push_str("$COPY_PROGRAM \"$target_libdir\"/* \"$prefix_target_libdir/\"\n");
    script.push_str("RUSTC_TARGET=\"$RUSTC_HOST_TRIPLE\"\n");
    script.push_str("else\n");
    script.push_str("  printf '%s\\n' 'compiler host and provider target triples are identical; using host rustlib for target role'\n");
    script.push_str("fi\n");
}

pub(super) fn push_first_stage_run_rustc_dylib_ext(script: &mut String) {
    script.push_str(&format!(
        "if [ \"$RUSTC_TARGET\" = \"{FIRST_STAGE_MUSL_TRIPLE}\" ]; then RUN_RUSTC_DYLIB_EXT={FIRST_STAGE_STATIC_MUSL_DYLIB_EXT}; else RUN_RUSTC_DYLIB_EXT=; fi\n"
    ));
}

pub(super) struct ShellCheckSubject<'a>(&'a str);

impl<'a> From<&'a str> for ShellCheckSubject<'a> {
    fn from(value: &'a str) -> Self {
        Self(value)
    }
}

pub(super) struct ShellCheckMessage<'a>(&'a str);

impl<'a> From<&'a str> for ShellCheckMessage<'a> {
    fn from(value: &'a str) -> Self {
        Self(value)
    }
}

pub(super) fn push_mrustc_source_file_check<'a>(
    script: &mut String,
    file_name: impl Into<ShellCheckSubject<'a>>,
    message: impl Into<ShellCheckMessage<'a>>,
) {
    let file_name = file_name.into().0;
    let message = message.into().0;
    script.push_str(&format!(
        "if [ ! -f \"$MRUSTC_SOURCE/{file_name}\" ]; then printf '%s\\n' {} >&2; exit {}; fi\n",
        shell_quote(message),
        FIRST_STAGE_BUILD_FAILED_EXIT_CODE
    ));
}

pub(super) fn push_required_shell_var_file_check<'a>(
    script: &mut String,
    shell_var: impl Into<ShellCheckSubject<'a>>,
    message: impl Into<ShellCheckMessage<'a>>,
    exit_code: i32,
) {
    let shell_var = shell_var.into().0;
    let message = message.into().0;
    script.push_str(&format!(
        "if [ ! -f \"${shell_var}\" ]; then printf '%s\\n' {} >&2; exit {exit_code}; fi\n",
        shell_quote(message)
    ));
}

pub(super) fn push_required_shell_var_dir_check<'a>(
    script: &mut String,
    shell_var: impl Into<ShellCheckSubject<'a>>,
    message: impl Into<ShellCheckMessage<'a>>,
    exit_code: i32,
) {
    let shell_var = shell_var.into().0;
    let message = message.into().0;
    script.push_str(&format!(
        "if [ ! -d \"${shell_var}\" ]; then printf '%s\\n' {} >&2; exit {exit_code}; fi\n",
        shell_quote(message)
    ));
}

pub(super) fn push_required_shell_path_file_check<'a>(
    script: &mut String,
    shell_expr: impl Into<ShellCheckSubject<'a>>,
    message: impl Into<ShellCheckMessage<'a>>,
    exit_code: i32,
) {
    let shell_expr = shell_expr.into().0;
    let message = message.into().0;
    script.push_str(&format!(
        "if [ ! -f {shell_expr} ]; then printf '%s\\n' {} >&2; exit {exit_code}; fi\n",
        shell_quote(message)
    ));
}

pub(super) fn push_required_shell_path_dir_check<'a>(
    script: &mut String,
    shell_expr: impl Into<ShellCheckSubject<'a>>,
    message: impl Into<ShellCheckMessage<'a>>,
    exit_code: i32,
) {
    let shell_expr = shell_expr.into().0;
    let message = message.into().0;
    script.push_str(&format!(
        "if [ ! -d {shell_expr} ]; then printf '%s\\n' {} >&2; exit {exit_code}; fi\n",
        shell_quote(message)
    ));
}

pub(super) fn push_required_relative_file_check<'a>(
    script: &mut String,
    relative_path: impl Into<ShellCheckSubject<'a>>,
    message: impl Into<ShellCheckMessage<'a>>,
) {
    let relative_path = relative_path.into().0;
    let message = message.into().0;
    script.push_str(&format!(
        "if [ ! -f {relative_path} ]; then printf '%s\\n' {} >&2; exit {}; fi\n",
        shell_quote(message),
        FIRST_STAGE_BUILD_FAILED_EXIT_CODE
    ));
}

pub(super) fn push_required_shell_command_check<'a>(
    script: &mut String,
    shell_var: impl Into<ShellCheckSubject<'a>>,
    message: impl Into<ShellCheckMessage<'a>>,
) {
    let shell_var = shell_var.into().0;
    let message = message.into().0;
    script.push_str(&format!(
        "if ! command -v \"${shell_var}\" >/dev/null 2>&1; then printf '%s\\n' {} >&2; exit {}; fi\n",
        shell_quote(message),
        FIRST_STAGE_BUILD_FAILED_EXIT_CODE
    ));
}

pub(super) fn musl_target_tool_program_candidates(tool_suffix: &str) -> Vec<String> {
    assert!(!tool_suffix.trim().is_empty());
    assert!(!FIRST_STAGE_TARGET_MUSL_TOOL_PREFIXES.is_empty());
    FIRST_STAGE_TARGET_MUSL_TOOL_PREFIXES
        .iter()
        .map(|prefix| format!("{prefix}-{tool_suffix}"))
        .collect()
}

pub(super) fn musl_target_tool_prefixes_shell_words() -> String {
    shell_words(FIRST_STAGE_TARGET_MUSL_TOOL_PREFIXES.iter().copied())
}

pub(super) fn musl_target_machine_aliases_shell_words() -> String {
    shell_words(FIRST_STAGE_TARGET_MUSL_MACHINE_ALIASES.iter().copied())
}

pub(super) fn musl_target_tool_program_candidates_shell_words(tool_suffix: &str) -> String {
    let candidates = musl_target_tool_program_candidates(tool_suffix);
    assert!(!candidates.is_empty());
    shell_words(candidates.iter().map(String::as_str))
}

pub(super) fn shell_words<'a>(values: impl IntoIterator<Item = &'a str>) -> String {
    let words: Vec<&str> = values.into_iter().collect();
    assert!(!words.is_empty());
    assert!(words.iter().all(|word| !word.trim().is_empty()));
    assert!(words.iter().all(|word| !word.chars().any(char::is_whitespace)));
    words.join(" ")
}

pub(super) fn shell_quote(value: &str) -> String {
    let escaped = value.replace('\'', "'\\''");
    format!("'{escaped}'")
}
