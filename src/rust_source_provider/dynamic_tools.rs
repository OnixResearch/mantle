#![forbid(unsafe_code)]

//! ELF interpreter inspection, dynamic runtime object staging, and provider-local tool wrappers.

use super::*;

const ELF64_HEADER_BYTES: usize = 64;
const ELF64_PROGRAM_HEADER_BYTES: usize = 56;
const ELF64_PROGRAM_HEADER_BYTES_U16: u16 = 56;
const ELF64_PROGRAM_HEADER_MAX_COUNT: u16 = 128;
const ELF64_PT_INTERP_TYPE: u32 = 3;
const ELF64_PT_INTERP_MIN_BYTES: u64 = 2;
const ELF64_PT_INTERP_MAX_BYTES: usize = 4096;
const ELF64_PT_INTERP_MAX_BYTES_U64: u64 = 4096;

fn read_elf_u16_le(bytes: &[u8], start: usize, path: &Path) -> Result<u16, RustSourceProviderError> {
    let slice = bytes
        .get(start..start + 2)
        .ok_or_else(|| RustSourceProviderError::Validate(format!("truncated ELF header in {}", path.display())))?;
    let array: [u8; 2] = slice
        .try_into()
        .map_err(|_| RustSourceProviderError::Validate(format!("invalid ELF u16 field in {}", path.display())))?;
    Ok(u16::from_le_bytes(array))
}

fn read_elf_u64_le(bytes: &[u8], start: usize, path: &Path) -> Result<u64, RustSourceProviderError> {
    let slice = bytes
        .get(start..start + 8)
        .ok_or_else(|| RustSourceProviderError::Validate(format!("truncated ELF header in {}", path.display())))?;
    let array: [u8; 8] = slice
        .try_into()
        .map_err(|_| RustSourceProviderError::Validate(format!("invalid ELF u64 field in {}", path.display())))?;
    Ok(u64::from_le_bytes(array))
}

#[derive(Clone, Copy)]
pub(super) enum RustProviderDynamicToolSysrootMode {
    Inject,
    LoaderOnly,
}

#[derive(Clone, Copy)]
pub(super) struct RustProviderDynamicToolSpec {
    pub(super) relative_path: &'static str,
    pub(super) sysroot_mode: RustProviderDynamicToolSysrootMode,
}

pub(super) const RUSTC_STAGE1_DYNAMIC_TOOL_SPECS: &[RustProviderDynamicToolSpec] = &[
    RustProviderDynamicToolSpec {
        relative_path: PROVIDER_RUSTC_RELATIVE_PATH,
        sysroot_mode: RustProviderDynamicToolSysrootMode::Inject,
    },
    RustProviderDynamicToolSpec {
        relative_path: PROVIDER_CARGO_RELATIVE_PATH,
        sysroot_mode: RustProviderDynamicToolSysrootMode::LoaderOnly,
    },
];

pub(super) const RUSTC_FINAL_DYNAMIC_TOOL_SPECS: &[RustProviderDynamicToolSpec] = &[
    RustProviderDynamicToolSpec {
        relative_path: PROVIDER_RUSTC_RELATIVE_PATH,
        sysroot_mode: RustProviderDynamicToolSysrootMode::Inject,
    },
    RustProviderDynamicToolSpec {
        relative_path: PROVIDER_CARGO_RELATIVE_PATH,
        sysroot_mode: RustProviderDynamicToolSysrootMode::LoaderOnly,
    },
    RustProviderDynamicToolSpec {
        relative_path: PROVIDER_RUSTDOC_RELATIVE_PATH,
        sysroot_mode: RustProviderDynamicToolSysrootMode::Inject,
    },
];

// A target sysroot is not a host runtime. In particular a GNU-host x.py build
// produces glibc PIEs even when its target compiler stages musl libc here.
pub(super) fn select_rustc_stage_runtime_loader(
    candidate_dir: &Path,
    build_dir: &Path,
    host_triple: &str,
    specs: &[RustProviderDynamicToolSpec],
) -> Result<PathBuf, RustSourceProviderError> {
    assert!(!specs.is_empty(), "Rust stage must contain host tools");
    assert!(!host_triple.is_empty(), "Rust stage host triple must be present");
    let mut interpreter: Option<PathBuf> = None;
    for spec in specs {
        let tool = candidate_dir.join(spec.relative_path);
        let observed = read_rustc_stage_elf_interpreter(&tool)?;
        if let Some(previous) = &interpreter {
            if previous != &observed {
                return Err(RustSourceProviderError::Validate(format!(
                    "Rust bootstrap host tools use different ELF interpreters: {} and {}",
                    previous.display(),
                    observed.display()
                )));
            }
        } else {
            interpreter = Some(observed);
        }
    }
    let Some(interpreter) = interpreter else {
        return Err(RustSourceProviderError::Validate(
            "Rust bootstrap host tool list is empty; cannot verify ELF interpreter".to_string(),
        ));
    };
    let loader_name = interpreter.file_name().and_then(OsStr::to_str).unwrap_or("");
    if host_triple == "x86_64-unknown-linux-gnu" && loader_name == "ld-linux-x86-64.so.2" {
        return Err(RustSourceProviderError::Validate(format!(
            "GNU host runtime closure is not explicitly admitted: {} requires its glibc loader and transitive GNU C libraries bound to the selected host compiler; the musl target runtime cannot package GNU host tools",
            interpreter.display()
        )));
    }
    if host_triple != FIRST_STAGE_MUSL_TRIPLE || !matches!(loader_name, "ld-musl-x86_64.so.1" | "libc.so") {
        return Err(RustSourceProviderError::Validate(format!(
            "Rust bootstrap host ELF interpreter {} does not match host {host_triple}",
            interpreter.display()
        )));
    }
    Ok(build_dir
        .join(RUSTC_SOURCE_TARGET_LINKER_RUNTIME_DIR)
        .join(FIRST_STAGE_TARGET_MUSL_LIBC_SHARED_OBJECT))
}

pub(super) fn read_rustc_stage_elf_interpreter(path: &Path) -> Result<PathBuf, RustSourceProviderError> {
    let mut file = File::open(path)
        .map_err(|error| RustSourceProviderError::Read(format!("open Rust host tool {}: {error}", path.display())))?;
    let mut header = [0_u8; ELF64_HEADER_BYTES];
    file.read_exact(&mut header)
        .map_err(|error| RustSourceProviderError::Validate(format!("read ELF header {}: {error}", path.display())))?;
    let elf_type = read_elf_u16_le(&header, 16, path)?;
    if header[..4] != ELF_MAGIC
        || header[4..7] != [2, 1, 1]
        || !matches!(elf_type, 2 | 3)
        || header[18..20] != 62_u16.to_le_bytes()
    {
        return Err(RustSourceProviderError::Validate(format!(
            "Rust host tool {} is not x86_64 little-endian ELF64",
            path.display()
        )));
    }
    let phoff = read_elf_u64_le(&header, 32, path)?;
    let entry_bytes = read_elf_u16_le(&header, 54, path)?;
    let entry_count = read_elf_u16_le(&header, 56, path)?;
    if entry_bytes != ELF64_PROGRAM_HEADER_BYTES_U16 || entry_count == 0 || entry_count > ELF64_PROGRAM_HEADER_MAX_COUNT
    {
        return Err(RustSourceProviderError::Validate(format!(
            "Rust host tool {} has invalid ELF program headers",
            path.display()
        )));
    }
    let file_bytes = file.metadata().map_err(|error| RustSourceProviderError::Read(error.to_string()))?.len();
    let table_bytes = u64::from(entry_bytes) * u64::from(entry_count);
    if phoff.checked_add(table_bytes).is_none_or(|end| end > file_bytes) {
        return Err(RustSourceProviderError::Validate(format!(
            "Rust host tool {} has out-of-bounds ELF program headers",
            path.display()
        )));
    }
    read_rustc_stage_elf_interpreter_segment(&mut file, path, phoff, entry_count, file_bytes)
}

pub(super) fn read_rustc_stage_elf_interpreter_segment(
    file: &mut File,
    path: &Path,
    phoff: u64,
    entry_count: u16,
    file_bytes: u64,
) -> Result<PathBuf, RustSourceProviderError> {
    let mut interpreter = None;
    for index in 0..entry_count {
        let entry_offset = phoff + u64::from(index) * u64::from(ELF64_PROGRAM_HEADER_BYTES_U16);
        file.seek(SeekFrom::Start(entry_offset))
            .map_err(|error| RustSourceProviderError::Read(error.to_string()))?;
        let mut segment = [0_u8; ELF64_PROGRAM_HEADER_BYTES];
        file.read_exact(&mut segment).map_err(|error| RustSourceProviderError::Read(error.to_string()))?;
        if segment[..4] != ELF64_PT_INTERP_TYPE.to_le_bytes() {
            continue;
        }
        if interpreter.is_some() {
            return Err(RustSourceProviderError::Validate(format!("duplicate PT_INTERP in {}", path.display())));
        }
        let offset = read_elf_u64_le(&segment, 8, path)?;
        let length = read_elf_u64_le(&segment, 32, path)?;
        if !(ELF64_PT_INTERP_MIN_BYTES..=ELF64_PT_INTERP_MAX_BYTES_U64).contains(&length)
            || offset.checked_add(length).is_none_or(|end| end > file_bytes)
        {
            return Err(RustSourceProviderError::Validate(format!("invalid PT_INTERP in {}", path.display())));
        }
        file.seek(SeekFrom::Start(offset))
            .map_err(|error| RustSourceProviderError::Read(error.to_string()))?;
        let mut buffer = [0_u8; ELF64_PT_INTERP_MAX_BYTES];
        let length_u16 = u16::try_from(length)
            .map_err(|_| RustSourceProviderError::Validate(format!("invalid PT_INTERP in {}", path.display())))?;
        let bytes = &mut buffer[..usize::from(length_u16)];
        file.read_exact(bytes).map_err(|error| RustSourceProviderError::Read(error.to_string()))?;
        if bytes.last() != Some(&0) || bytes[..bytes.len() - 1].contains(&0) {
            return Err(RustSourceProviderError::Validate(format!("invalid PT_INTERP text in {}", path.display())));
        }
        let text = std::str::from_utf8(&bytes[..bytes.len() - 1])
            .map_err(|error| RustSourceProviderError::Validate(format!("invalid PT_INTERP UTF-8: {error}")))?;
        if !Path::new(text).is_absolute() {
            return Err(RustSourceProviderError::Validate(format!("relative PT_INTERP in {}", path.display())));
        }
        interpreter = Some(PathBuf::from(text));
    }
    interpreter.ok_or_else(|| RustSourceProviderError::Validate(format!("missing PT_INTERP in {}", path.display())))
}

pub(super) fn wrap_rustc_stage_provider_dynamic_tools(
    candidate_dir: &Path,
    runtime_loader_path: &Path,
    host_triple: &str,
    specs: &[RustProviderDynamicToolSpec],
) -> Result<(), RustSourceProviderError> {
    if !runtime_loader_path.is_file() {
        return Err(RustSourceProviderError::Copy(format!(
            "Rust bootstrap dynamic runtime loader is missing at {}",
            runtime_loader_path.display()
        )));
    }
    debug_assert!(runtime_loader_path.is_file());
    debug_assert!(!specs.is_empty());
    let runtime_dir = candidate_dir.join(FIRST_STAGE_PROC_MACRO_RUNTIME_DIR);
    let provider_loader_path = candidate_dir.join(FIRST_STAGE_PROC_MACRO_RUNTIME_LOADER_RELATIVE_PATH);
    fs::create_dir_all(&runtime_dir).map_err(|err| {
        RustSourceProviderError::Copy(format!("create dynamic runtime dir {}: {err}", runtime_dir.display()))
    })?;
    fs::copy(runtime_loader_path, &provider_loader_path).map_err(|err| {
        RustSourceProviderError::Copy(format!(
            "copy Rust bootstrap dynamic loader {} -> {}: {err}",
            runtime_loader_path.display(),
            provider_loader_path.display()
        ))
    })?;
    make_executable(&provider_loader_path)?;
    copy_dynamic_runtime_shared_objects(runtime_loader_path, &runtime_dir, "Rust bootstrap")?;
    for spec in specs {
        wrap_rustc_stage_provider_dynamic_tool(candidate_dir, *spec, host_triple)?;
    }
    Ok(())
}

pub(super) fn copy_dynamic_runtime_shared_objects(
    runtime_loader_path: &Path,
    runtime_dir: &Path,
    context: &str,
) -> Result<(), RustSourceProviderError> {
    assert!(runtime_loader_path.is_file(), "runtime loader must exist before runtime copy");
    assert!(runtime_dir.is_dir(), "runtime dir must exist before runtime copy");
    let source_dir = runtime_loader_path.parent().ok_or_else(|| {
        RustSourceProviderError::Copy(format!(
            "{context} dynamic runtime loader has no parent directory: {}",
            runtime_loader_path.display()
        ))
    })?;
    for object_name in REQUIRED_DYNAMIC_RUNTIME_SHARED_OBJECTS {
        copy_dynamic_runtime_shared_object(source_dir, runtime_dir, *object_name, context, true)?;
    }
    for object_name in OPTIONAL_DYNAMIC_RUNTIME_SHARED_OBJECTS {
        copy_dynamic_runtime_shared_object(source_dir, runtime_dir, *object_name, context, false)?;
    }
    Ok(())
}

pub(super) struct DynamicRuntimeObjectName<'a>(&'a str);

impl<'a> From<&'a str> for DynamicRuntimeObjectName<'a> {
    fn from(value: &'a str) -> Self {
        Self(value)
    }
}

pub(super) struct DynamicRuntimeContext<'a>(&'a str);

impl<'a> From<&'a str> for DynamicRuntimeContext<'a> {
    fn from(value: &'a str) -> Self {
        Self(value)
    }
}

pub(super) fn copy_dynamic_runtime_shared_object<'a>(
    source_dir: &Path,
    runtime_dir: &Path,
    object_name: impl Into<DynamicRuntimeObjectName<'a>>,
    context: impl Into<DynamicRuntimeContext<'a>>,
    required: bool,
) -> Result<(), RustSourceProviderError> {
    let object_name = object_name.into().0;
    let context = context.into().0;
    assert!(!object_name.trim().is_empty(), "runtime object name must not be empty");
    assert!(runtime_dir.is_dir(), "runtime dir must exist before object copy");
    let source_path = source_dir.join(object_name);
    if !source_path.is_file() {
        if required {
            return Err(RustSourceProviderError::Copy(format!(
                "{context} dynamic runtime shared object is missing at {}",
                source_path.display()
            )));
        }
        return Ok(());
    }
    let destination_path = runtime_dir.join(object_name);
    if fs::symlink_metadata(&destination_path).is_ok() {
        fs::remove_file(&destination_path).map_err(|err| {
            RustSourceProviderError::Copy(format!(
                "remove stale {context} dynamic runtime shared object {}: {err}",
                destination_path.display()
            ))
        })?;
    }
    fs::copy(&source_path, &destination_path).map_err(|err| {
        RustSourceProviderError::Copy(format!(
            "copy {context} dynamic runtime shared object {} -> {}: {err}",
            source_path.display(),
            destination_path.display()
        ))
    })?;
    Ok(())
}

pub(super) fn wrap_rustc_stage_provider_dynamic_tool(
    candidate_dir: &Path,
    spec: RustProviderDynamicToolSpec,
    host_triple: &str,
) -> Result<(), RustSourceProviderError> {
    let wrapper_path = candidate_dir.join(spec.relative_path);
    debug_assert!(!spec.relative_path.is_empty());
    debug_assert!(!host_triple.is_empty());
    if !wrapper_path.is_file() {
        return Err(RustSourceProviderError::Copy(format!(
            "Rust bootstrap dynamic tool {} is missing before wrapper installation",
            wrapper_path.display()
        )));
    }
    let binary_relative_path = format!("{}{}", spec.relative_path, PROVIDER_DYNAMIC_TOOL_BINARY_SUFFIX);
    let binary_path = candidate_dir.join(&binary_relative_path);
    if binary_path.exists() {
        fs::remove_file(&binary_path).map_err(|err| {
            RustSourceProviderError::Copy(format!("remove stale dynamic tool {}: {err}", binary_path.display()))
        })?;
    }
    fs::rename(&wrapper_path, &binary_path).map_err(|err| {
        RustSourceProviderError::Copy(format!(
            "rename dynamic Rust tool {} -> {}: {err}",
            wrapper_path.display(),
            binary_path.display()
        ))
    })?;
    make_executable(&binary_path)?;
    let binary_name = dynamic_tool_binary_name(&binary_relative_path)?;
    fs::write(
        &wrapper_path,
        provider_local_dynamic_rust_tool_wrapper(binary_name.as_str(), host_triple, spec.sysroot_mode),
    )
    .map_err(|err| {
        RustSourceProviderError::Copy(format!("write dynamic tool wrapper {}: {err}", wrapper_path.display()))
    })?;
    make_executable(&wrapper_path)
}

pub(super) fn dynamic_tool_binary_name(binary_relative_path: &str) -> Result<String, RustSourceProviderError> {
    Path::new(binary_relative_path)
        .file_name()
        .and_then(OsStr::to_str)
        .map(str::to_owned)
        .ok_or_else(|| {
            RustSourceProviderError::Copy(format!(
                "dynamic Rust tool relative path lacks a UTF-8 file name: {binary_relative_path}"
            ))
        })
}

pub(super) struct DynamicToolBinaryName<'a>(&'a str);

impl<'a> From<&'a str> for DynamicToolBinaryName<'a> {
    fn from(value: &'a str) -> Self {
        Self(value)
    }
}

pub(super) struct DynamicToolHostTriple<'a>(&'a str);

impl<'a> From<&'a str> for DynamicToolHostTriple<'a> {
    fn from(value: &'a str) -> Self {
        Self(value)
    }
}

pub(super) fn provider_local_dynamic_rust_tool_wrapper<'a>(
    tool_binary_name: impl Into<DynamicToolBinaryName<'a>>,
    host_triple: impl Into<DynamicToolHostTriple<'a>>,
    sysroot_mode: RustProviderDynamicToolSysrootMode,
) -> String {
    let tool_binary_name = tool_binary_name.into().0;
    let host_triple = host_triple.into().0;
    debug_assert!(!tool_binary_name.is_empty());
    debug_assert!(!host_triple.is_empty());
    let sysroot_injection = match sysroot_mode {
        RustProviderDynamicToolSysrootMode::Inject => {
            "has_sysroot=false\n\
for arg in \"$@\"; do\n\
  if [ \"$arg\" = \"--sysroot\" ]; then has_sysroot=true; break; fi\n\
  case \"$arg\" in --sysroot=*) has_sysroot=true; break ;; esac\n\
done\n\
if [ \"$has_sysroot\" = false ]; then set -- --sysroot \"$root_dir\" \"$@\"; fi\n"
        }
        RustProviderDynamicToolSysrootMode::LoaderOnly => "",
    };
    format!(
        "#!/bin/sh\n\
set -eu\n\
self_dir=${{0%/*}}\n\
case \"$self_dir\" in\n\
  /*) ;;\n\
  *) self_dir=\"$(pwd -P)/$self_dir\" ;;\n\
esac\n\
root_dir=$(cd \"$self_dir/..\" && pwd -P)\n\
runtime_dir=\"$root_dir/{FIRST_STAGE_PROC_MACRO_RUNTIME_DIR}\"\n\
loader=\"$root_dir/{FIRST_STAGE_PROC_MACRO_RUNTIME_LOADER_RELATIVE_PATH}\"\n\
ld_path=\"$runtime_dir:$root_dir/lib:$root_dir/lib/rustlib/{host_triple}/lib\"\n\
if [ \"${{LD_LIBRARY_PATH+x}}\" = x ] && [ -n \"${{LD_LIBRARY_PATH}}\" ]; then\n\
  ld_path=\"$ld_path:$LD_LIBRARY_PATH\"\n\
fi\n\
if [ ! -x \"$loader\" ]; then\n\
  printf '%s\\n' \"provider dynamic runtime loader missing: $loader\" >&2\n\
  exit {PROVIDER_DYNAMIC_TOOL_RUNTIME_MISSING_EXIT_CODE}\n\
fi\n\
{sysroot_injection}\
LD_LIBRARY_PATH=\"$ld_path\" exec \"$loader\" \"$self_dir/{tool_binary_name}\" \"$@\"\n"
    )
}

pub(super) fn file_has_elf_magic(path: &Path) -> Result<bool, RustSourceProviderError> {
    let mut file = File::open(path)
        .map_err(|err| RustSourceProviderError::Read(format!("open {} for ELF detection: {err}", path.display())))?;
    let mut magic = [0_u8; ELF_MAGIC_LEN];
    let bytes_read = file
        .read(&mut magic)
        .map_err(|err| RustSourceProviderError::Read(format!("read {} ELF magic: {err}", path.display())))?;
    if bytes_read != ELF_MAGIC_LEN {
        return Ok(false);
    }
    Ok(magic == ELF_MAGIC)
}

pub(super) fn install_first_stage_proc_macro_capable_rustc(
    boundary: &RustSourceProviderFirstStageBoundary,
    build: &RustSourceProviderFirstStageBuild,
) -> Result<(), RustSourceProviderError> {
    if boundary.host_triple != FIRST_STAGE_MUSL_TRIPLE {
        return Ok(());
    }
    assert_eq!(boundary.host_triple, FIRST_STAGE_MUSL_TRIPLE);
    assert!(!boundary.target_triple.trim().is_empty(), "target triple must not be empty");
    let candidate_dir = &boundary.provider_candidate_dir;
    let dynamic_rustc_path = &build.translated_rustc_path;
    let runtime_loader_path = boundary
        .build_dir
        .join(FIRST_STAGE_TARGET_LINKER_RUNTIME_DIR)
        .join(FIRST_STAGE_TARGET_MUSL_LIBC_SHARED_OBJECT);
    install_first_stage_proc_macro_capable_rustc_from_paths(
        candidate_dir,
        dynamic_rustc_path,
        &runtime_loader_path,
        &boundary.host_triple,
    )
}

pub(super) fn install_first_stage_proc_macro_capable_rustc_from_paths(
    candidate_dir: &Path,
    dynamic_rustc_path: &Path,
    runtime_loader_path: &Path,
    host_triple: &str,
) -> Result<(), RustSourceProviderError> {
    assert!(!candidate_dir.as_os_str().is_empty(), "candidate dir must not be empty");
    assert!(!host_triple.trim().is_empty(), "host triple must not be empty");
    if !dynamic_rustc_path.is_file() {
        return Err(RustSourceProviderError::Copy(format!(
            "proc-macro-capable first-stage rustc is missing at {}",
            dynamic_rustc_path.display()
        )));
    }
    if !runtime_loader_path.is_file() {
        return Err(RustSourceProviderError::Copy(format!(
            "first-stage proc-macro runtime loader is missing at {}",
            runtime_loader_path.display()
        )));
    }
    if !file_has_elf_magic(dynamic_rustc_path)? {
        #[cfg(test)]
        {
            return Ok(());
        }
        #[cfg(not(test))]
        {
            return Err(RustSourceProviderError::Copy(format!(
                "proc-macro-capable first-stage rustc is not an ELF binary at {}",
                dynamic_rustc_path.display()
            )));
        }
    }
    let rustc_binary_path = candidate_dir.join(PROVIDER_MRUSTC_RUSTC_BINARY_RELATIVE_PATH);
    let runtime_dir = candidate_dir.join(FIRST_STAGE_PROC_MACRO_RUNTIME_DIR);
    let runtime_loader_candidate_path = candidate_dir.join(FIRST_STAGE_PROC_MACRO_RUNTIME_LOADER_RELATIVE_PATH);
    fs::create_dir_all(&runtime_dir).map_err(|err| {
        RustSourceProviderError::Copy(format!("create proc-macro runtime dir {}: {err}", runtime_dir.display()))
    })?;
    fs::copy(runtime_loader_path, &runtime_loader_candidate_path).map_err(|err| {
        RustSourceProviderError::Copy(format!(
            "copy first-stage proc-macro loader {} -> {}: {err}",
            runtime_loader_path.display(),
            runtime_loader_candidate_path.display()
        ))
    })?;
    make_executable(&runtime_loader_candidate_path)?;
    copy_dynamic_runtime_shared_objects(runtime_loader_path, &runtime_dir, "first-stage proc-macro")?;
    fs::copy(dynamic_rustc_path, &rustc_binary_path).map_err(|err| {
        RustSourceProviderError::Copy(format!(
            "copy proc-macro-capable rustc {} -> {}: {err}",
            dynamic_rustc_path.display(),
            rustc_binary_path.display()
        ))
    })?;
    make_executable(&rustc_binary_path)?;
    let rustc_sysroot_binary_path = candidate_dir.join(PROVIDER_MRUSTC_RUSTC_SYSROOT_BINARY_RELATIVE_PATH);
    prepare_provider_rustc_sysroot_binary_link(&rustc_binary_path, &rustc_sysroot_binary_path)?;
    let rustc_path = candidate_dir.join(PROVIDER_RUSTC_RELATIVE_PATH);
    fs::write(&rustc_path, provider_local_dynamic_mrustc_rustc_wrapper(host_triple)).map_err(|err| {
        RustSourceProviderError::Copy(format!(
            "write proc-macro-capable first-stage rustc wrapper {}: {err}",
            rustc_path.display()
        ))
    })?;
    make_executable(&rustc_path)
}

pub(super) fn normalize_first_stage_provider_wrappers(
    candidate_dir: &Path,
    host_triple: &str,
) -> Result<(), RustSourceProviderError> {
    if host_triple.trim().is_empty() {
        return Err(RustSourceProviderError::Copy("first-stage provider wrapper host triple is empty".to_string()));
    }
    debug_assert!(!host_triple.trim().is_empty());
    debug_assert!(!candidate_dir.as_os_str().is_empty());
    let rustc_path = candidate_dir.join(PROVIDER_RUSTC_RELATIVE_PATH);
    let rustc_text = fs::read_to_string(&rustc_path).map_err(|err| {
        RustSourceProviderError::Copy(format!(
            "read first-stage provider rustc wrapper {}: {err}",
            rustc_path.display()
        ))
    })?;
    if !is_mrustc_dirname_rustc_wrapper(&rustc_text) {
        return Ok(());
    }
    let rustc_binary_path = candidate_dir.join(PROVIDER_MRUSTC_RUSTC_BINARY_RELATIVE_PATH);
    if !rustc_binary_path.is_file() {
        return Err(RustSourceProviderError::Copy(format!(
            "mrustc rustc wrapper {} references missing {}",
            rustc_path.display(),
            rustc_binary_path.display()
        )));
    }
    let rustc_sysroot_binary_path = candidate_dir.join(PROVIDER_MRUSTC_RUSTC_SYSROOT_BINARY_RELATIVE_PATH);
    prepare_provider_rustc_sysroot_binary_link(&rustc_binary_path, &rustc_sysroot_binary_path)?;
    let wrapper = provider_local_mrustc_rustc_wrapper(host_triple);
    fs::write(&rustc_path, wrapper).map_err(|err| {
        RustSourceProviderError::Copy(format!(
            "write normalized first-stage rustc wrapper {}: {err}",
            rustc_path.display()
        ))
    })?;
    make_executable(&rustc_path)
}

pub(super) fn is_mrustc_dirname_rustc_wrapper(text: &str) -> bool {
    text.contains(MRUSTC_RUSTC_WRAPPER_DIRNAME_MARKER) && text.contains(MRUSTC_RUSTC_WRAPPER_BINARY_MARKER)
}

#[cfg(unix)]
pub(super) fn prepare_provider_rustc_sysroot_binary_link(
    _binary_path: &Path,
    link_path: &Path,
) -> Result<(), RustSourceProviderError> {
    if link_path.exists() || fs::symlink_metadata(link_path).is_ok() {
        fs::remove_file(link_path).map_err(|err| {
            RustSourceProviderError::Copy(format!(
                "remove stale rustc sysroot binary link {}: {err}",
                link_path.display()
            ))
        })?;
    }
    std::os::unix::fs::symlink(PROVIDER_MRUSTC_RUSTC_BINARY_BASENAME, link_path).map_err(|err| {
        RustSourceProviderError::Copy(format!(
            "create rustc sysroot binary link {} -> {}: {err}",
            link_path.display(),
            PROVIDER_MRUSTC_RUSTC_BINARY_BASENAME
        ))
    })
}

#[cfg(not(unix))]
pub(super) fn prepare_provider_rustc_sysroot_binary_link(
    binary_path: &Path,
    link_path: &Path,
) -> Result<(), RustSourceProviderError> {
    fs::copy(binary_path, link_path).map_err(|err| {
        RustSourceProviderError::Copy(format!(
            "copy rustc sysroot binary {} -> {}: {err}",
            binary_path.display(),
            link_path.display()
        ))
    })?;
    Ok(())
}

pub(super) fn provider_local_mrustc_rustc_wrapper(host_triple: &str) -> String {
    format!(
        "#!/bin/sh\n\
set -eu\n\
self=$0\n\
case \"$self\" in\n\
  */*) self_dir=${{self%/*}} ;;\n\
  *) self_dir=. ;;\n\
esac\n\
case \"$self_dir\" in\n\
  */bin) root_dir=${{self_dir%/bin}} ;;\n\
  *) root_dir=$self_dir/.. ;;\n\
esac\n\
ld_path=\"$root_dir/lib:$root_dir/lib/rustlib/{host_triple}/lib\"\n\
if [ \"${{LD_LIBRARY_PATH+x}}\" = x ] && [ -n \"${{LD_LIBRARY_PATH}}\" ]; then\n\
  ld_path=\"$ld_path:$LD_LIBRARY_PATH\"\n\
fi\n\
has_sysroot=false\n\
for arg in \"$@\"; do\n\
  case \"$arg\" in\n\
    --sysroot|--sysroot=*) has_sysroot=true ;;\n\
  esac\n\
done\n\
if [ \"$has_sysroot\" = false ]; then\n\
  set -- --sysroot \"$root_dir\" \"$@\"\n\
fi\n\
LD_LIBRARY_PATH=\"$ld_path\" exec \"$self_dir/rustc_binary.sysroot\" \"$@\"\n"
    )
}

pub(super) fn provider_local_dynamic_mrustc_rustc_wrapper(host_triple: &str) -> String {
    format!(
        "#!/bin/sh\n\
set -eu\n\
self=$0\n\
case \"$self\" in\n\
  */*) self_dir=${{self%/*}} ;;\n\
  *) self_dir=. ;;\n\
esac\n\
case \"$self_dir\" in\n\
  */bin) root_dir=${{self_dir%/bin}} ;;\n\
  *) root_dir=$self_dir/.. ;;\n\
esac\n\
runtime_dir=\"$root_dir/{FIRST_STAGE_PROC_MACRO_RUNTIME_DIR}\"\n\
loader=\"$root_dir/{FIRST_STAGE_PROC_MACRO_RUNTIME_LOADER_RELATIVE_PATH}\"\n\
ld_path=\"$runtime_dir:$root_dir/lib:$root_dir/lib/rustlib/{host_triple}/lib\"\n\
if [ \"${{LD_LIBRARY_PATH+x}}\" = x ] && [ -n \"${{LD_LIBRARY_PATH}}\" ]; then\n\
  ld_path=\"$ld_path:$LD_LIBRARY_PATH\"\n\
fi\n\
has_sysroot=false\n\
for arg in \"$@\"; do\n\
  case \"$arg\" in\n\
    --sysroot|--sysroot=*) has_sysroot=true ;;\n\
  esac\n\
done\n\
if [ \"$has_sysroot\" = false ]; then\n\
  set -- --sysroot \"$root_dir\" \"$@\"\n\
fi\n\
LD_LIBRARY_PATH=\"$ld_path\" exec \"$loader\" \"$self_dir/{PROVIDER_MRUSTC_RUSTC_BINARY_BASENAME}\" \"$@\"\n"
    )
}
