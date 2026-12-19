//! Native C/C++ Shared-Library ELF `.dynsym` ABI Early-Cutoff Pipeline.
//!
//! Compiles C/C++ shared libraries (`lib<name>.so`) in parallel topological waves via
//! `std::thread::scope`, parses GCC `-MMD -MF` header depfiles with
//! [`crate::rust_pipelining::parse_makefile_depfile`] and
//! [`crate::rust_pipelining::compute_c_header_digest`], extracts each shared library's
//! canonical `.dynsym` ABI digest via [`crate::elf_abi_cutoff::extract_elf64_abi_surface`],
//! and keys downstream libraries and executables ONLY on their own sources + parsed `.d`
//! headers + upstream `abi_digest`s (never upstream raw `.so` bytes).
//!
//! When an upstream `.c`/`.cpp` private implementation changes without altering its
//! exported ELF `.dynsym` ABI surface, downstream shared libraries and dynamically linked
//! binaries skip recompilation and relinking completely while picking up the new
//! implementation immediately at runtime via `-Wl,-rpath`.

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::elf_abi_cutoff::extract_elf64_abi_surface;
use crate::errors::RunError;
use crate::rust_pipelining::{compute_c_header_digest, parse_makefile_depfile};

/// Domain tag for per-target C/C++ ABI early-cutoff input keys.
pub const CPP_ABI_INPUT_KEY_DOMAIN: &str = "mantle.cpp-abi-input-key.v1";

/// Domain tag for content-addressed C++ precompiled header (`.gch`) keys.
pub const CPP_PCH_KEY_DOMAIN: &str = "mantle.cpp-pch.v1";

static ATOMIC_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Specification of one C/C++ shared library (`lib<name>.so`) in the pipeline.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CppSharedLibSpec {
    pub name: String,
    pub sources: Vec<PathBuf>,
    pub include_dirs: Vec<PathBuf>,
    pub dep_libs: Vec<String>,
    pub cflags: Vec<String>,
}

/// Specification of one C/C++ executable binary linked against shared libraries.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CppBinSpec {
    pub name: String,
    pub sources: Vec<PathBuf>,
    pub include_dirs: Vec<PathBuf>,
    pub dep_libs: Vec<String>,
    pub cflags: Vec<String>,
}

/// Manifest describing a C/C++ shared-library and binary build DAG.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CppAbiManifest {
    #[serde(default)]
    pub libs: Vec<CppSharedLibSpec>,
    #[serde(default)]
    pub bins: Vec<CppBinSpec>,
}

/// Execution report for one run of [`execute_cpp_abi_cutoff_pipeline`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CppAbiPipelineReport {
    pub compiled_libs: usize,
    pub linked_bins: usize,
    pub skipped_downstream_via_abi_cutoff: usize,
    pub skipped_unchanged: usize,
    pub compiled_targets: Vec<String>,
    pub abi_digests: BTreeMap<String, String>,
    pub binary_outputs: BTreeMap<String, PathBuf>,
    pub elapsed_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct CppTargetSidecar {
    input_key: String,
    output_raw_blake3: String,
    abi_digest: Option<String>,
    depfile_headers: Vec<PathBuf>,
}

fn internal(msg: impl Into<String>) -> RunError {
    RunError::Internal(msg.into())
}

fn feed(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    hasher.update(&len.to_le_bytes());
    hasher.update(bytes);
}

fn blake3_tag(hasher: &blake3::Hasher) -> String {
    format!("blake3:{}", hasher.finalize().to_hex())
}

fn raw_file_blake3(path: &Path) -> Result<String, RunError> {
    let bytes = fs::read(path).map_err(|err| internal(format!("read {}: {err}", path.display())))?;
    Ok(format!("blake3:{}", blake3::hash(&bytes).to_hex()))
}

fn atomic_tmp_path(dst: &Path, tag: &str) -> PathBuf {
    let seq = ATOMIC_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let fname = dst.file_name().and_then(|n| n.to_str()).unwrap_or("tmp");
    let tmp_name = format!(".{fname}.{tag}-{}-{seq}", std::process::id());
    match dst.parent() {
        Some(parent) => parent.join(tmp_name),
        None => PathBuf::from(tmp_name),
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), RunError> {
    let tmp = atomic_tmp_path(path, "tmp");
    fs::write(&tmp, bytes).map_err(|err| internal(format!("write {}: {err}", tmp.display())))?;
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(internal(format!("rename {}: {err}", path.display())));
    }
    Ok(())
}

fn sanitize_cas_key(key: &str) -> String {
    key.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

fn cas_entry_dir(out_dir: &Path, kind: &str, key: &str) -> PathBuf {
    out_dir.join(".cas").join(kind).join(sanitize_cas_key(key))
}

fn cas_base_index_path(out_dir: &Path, kind: &str, base_key: &str) -> PathBuf {
    out_dir
        .join(".cas")
        .join("index")
        .join(kind)
        .join(sanitize_cas_key(base_key))
}

fn link_or_copy_atomic(src: &Path, dst: &Path) -> Result<(), RunError> {
    let tmp = atomic_tmp_path(dst, "cas-tmp");
    let _ = fs::remove_file(&tmp);
    if fs::hard_link(src, &tmp).is_err() {
        fs::copy(src, &tmp)
            .map_err(|err| internal(format!("copy {} -> {}: {err}", src.display(), tmp.display())))?;
    }
    if let Err(err) = fs::rename(&tmp, dst) {
        let _ = fs::remove_file(&tmp);
        return Err(internal(format!(
            "rename {} -> {}: {err}",
            tmp.display(),
            dst.display()
        )));
    }
    Ok(())
}

fn read_sidecar(path: &Path) -> Option<CppTargetSidecar> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn validate_target_name(name: &str, kind: &str) -> Result<(), RunError> {
    let valid =
        !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !valid {
        return Err(internal(format!("invalid C/C++ {kind} name `{name}`")));
    }
    Ok(())
}

fn validate_and_partition_lib_waves(
    libs: &[CppSharedLibSpec],
    bins: &[CppBinSpec],
) -> Result<Vec<Vec<usize>>, RunError> {
    let mut lib_index: BTreeMap<&str, usize> = BTreeMap::new();
    for (idx, lib) in libs.iter().enumerate() {
        validate_target_name(&lib.name, "shared library")?;
        if lib.sources.is_empty() {
            return Err(internal(format!(
                "shared library `{}` has no source files",
                lib.name
            )));
        }
        if lib_index.insert(lib.name.as_str(), idx).is_some() {
            return Err(internal(format!(
                "duplicate shared library `{}`",
                lib.name
            )));
        }
    }

    let mut bin_names = BTreeSet::new();
    for bin in bins {
        validate_target_name(&bin.name, "binary")?;
        if bin.sources.is_empty() {
            return Err(internal(format!("binary `{}` has no source files", bin.name)));
        }
        if !bin_names.insert(bin.name.as_str()) {
            return Err(internal(format!("duplicate binary `{}`", bin.name)));
        }
        for dep in &bin.dep_libs {
            if !lib_index.contains_key(dep.as_str()) {
                return Err(internal(format!(
                    "binary `{}` depends on unknown shared library `{dep}`",
                    bin.name
                )));
            }
        }
    }

    for lib in libs {
        for dep in &lib.dep_libs {
            if !lib_index.contains_key(dep.as_str()) {
                return Err(internal(format!(
                    "shared library `{}` depends on unknown shared library `{dep}`",
                    lib.name
                )));
            }
        }
    }

    let mut remaining: BTreeMap<&str, BTreeSet<&str>> = libs
        .iter()
        .map(|l| (l.name.as_str(), l.dep_libs.iter().map(String::as_str).collect()))
        .collect();
    let mut order = Vec::with_capacity(libs.len());
    while !remaining.is_empty() {
        let ready: Option<&str> = remaining
            .iter()
            .find(|(_, deps)| deps.is_empty())
            .map(|(name, _)| *name);
        let Some(name) = ready else {
            return Err(internal("dependency cycle among C/C++ shared libraries"));
        };
        remaining.remove(name);
        for deps in remaining.values_mut() {
            deps.remove(name);
        }
        if let Some(&idx) = lib_index.get(name) {
            order.push(idx);
        }
    }

    let mut level_by_name: BTreeMap<&str, usize> = BTreeMap::new();
    let mut waves: Vec<Vec<usize>> = Vec::new();
    for idx in order {
        let spec = &libs[idx];
        let level = spec
            .dep_libs
            .iter()
            .filter_map(|d| level_by_name.get(d.as_str()).copied())
            .max()
            .map_or(0, |m| m + 1);
        level_by_name.insert(spec.name.as_str(), level);
        if waves.len() <= level {
            waves.resize_with(level + 1, Vec::new);
        }
        waves[level].push(idx);
    }

    Ok(waves)
}

fn is_cpp_source(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| matches!(ext, "cpp" | "cc" | "cxx" | "C"))
}

fn compiler_for_sources(sources: &[PathBuf]) -> String {
    let is_cpp = sources.iter().any(|p| is_cpp_source(p));
    if is_cpp {
        std::env::var("CXX")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "g++".to_owned())
    } else {
        std::env::var("CC")
            .ok()
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "gcc".to_owned())
    }
}

fn cflags_without_output(cflags: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(cflags.len());
    let mut skip_next = false;
    for flag in cflags {
        if skip_next {
            skip_next = false;
            continue;
        }
        if flag == "-o" {
            skip_next = true;
            continue;
        }
        if flag.starts_with("-o") || flag == "-c" || flag == "-shared" || flag == "-fPIC" {
            continue;
        }
        out.push(flag.clone());
    }
    out
}

/// Extracts contiguous leading `#include <...>` system-header lines from a C++
/// source file, ignoring leading blank lines and `//` / `/* ... */` comments,
/// and stopping at the first `#include "..."` or non-system-include code line.
fn extract_leading_system_include_preamble(source_text: &str) -> Vec<String> {
    let mut preamble = Vec::new();
    let mut in_block_comment = false;

    for raw_line in source_text.lines() {
        let mut cleaned = String::with_capacity(raw_line.len());
        let bytes = raw_line.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if in_block_comment {
                if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                    in_block_comment = false;
                    i += 2;
                } else {
                    i += 1;
                }
            } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
                break;
            } else if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
                in_block_comment = true;
                i += 2;
            } else {
                cleaned.push(bytes[i] as char);
                i += 1;
            }
        }

        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            continue;
        }

        let Some(after_hash) = trimmed.strip_prefix('#') else {
            break;
        };
        let after_hash = after_hash.trim_start();
        let Some(after_inc) = after_hash.strip_prefix("include") else {
            break;
        };
        // Ensure `include` is followed by whitespace, `<`, or `"` (not `include_next`, etc.).
        if !after_inc.starts_with(|c: char| c.is_ascii_whitespace() || c == '<' || c == '"') {
            break;
        }
        let header_part = after_inc.trim();
        // Skip local `"..."` includes in the leading include block so standard
        // C++ files that place `#include "self.hpp"` before STL `<...>` headers
        // still share the precompiled system-header `.gch`.
        if header_part.starts_with('"') && header_part.ends_with('"') && header_part.len() >= 2 {
            continue;
        }
        let Some(inner) = header_part.strip_prefix('<').and_then(|s| s.strip_suffix('>')) else {
            break;
        };
        if inner.is_empty() || inner.contains('<') || inner.contains('>') {
            break;
        }
        preamble.push(format!("#include <{inner}>"));
    }

    preamble
}

#[derive(Clone, Debug)]
struct SynthesizedPch {
    pch_key: String,
    header_path: PathBuf,
}

type PchTargetKey = (String, String, usize);

fn compute_pch_key(compiler: &str, cflags: &[String], preamble: &[String]) -> String {
    let mut hasher = blake3::Hasher::new();
    feed(&mut hasher, CPP_PCH_KEY_DOMAIN.as_bytes());
    feed(&mut hasher, compiler.as_bytes());
    feed(&mut hasher, b"cflags");
    for flag in cflags {
        feed(&mut hasher, flag.as_bytes());
    }
    feed(&mut hasher, b"preamble");
    for line in preamble {
        feed(&mut hasher, line.as_bytes());
    }
    blake3_tag(&hasher)
}

struct PchBuildJob {
    pch_key: String,
    compiler: String,
    cflags: Vec<String>,
    preamble: Vec<String>,
    pch_dir: PathBuf,
    header_path: PathBuf,
    gch_path: PathBuf,
}

fn build_one_pch(job: &PchBuildJob) -> Result<(), RunError> {
    fs::create_dir_all(&job.pch_dir)
        .map_err(|err| internal(format!("create PCH dir {}: {err}", job.pch_dir.display())))?;
    let mut header_content = job.preamble.join("\n");
    header_content.push('\n');
    write_atomic(&job.header_path, header_content.as_bytes())?;

    let gch_tmp = atomic_tmp_path(&job.gch_path, "gch");
    let mut args = Vec::with_capacity(job.cflags.len() + 6);
    args.push("-x".to_owned());
    args.push("c++-header".to_owned());
    args.push("-fPIC".to_owned());
    args.extend(job.cflags.iter().cloned());
    args.push(job.header_path.display().to_string());
    args.push("-o".to_owned());
    args.push(gch_tmp.display().to_string());

    if let Err(err) = run_compiler(&job.compiler, &args, &format!("pch:{}", job.pch_key)) {
        let _ = fs::remove_file(&gch_tmp);
        return Err(err);
    }
    fs::rename(&gch_tmp, &job.gch_path).map_err(|err| {
        let _ = fs::remove_file(&gch_tmp);
        internal(format!(
            "rename {} -> {}: {err}",
            gch_tmp.display(),
            job.gch_path.display()
        ))
    })?;
    Ok(())
}

/// Scans all C++ targets before Wave 0, groups targets sharing identical
/// `(compiler, cflags_without_output, leading_system_include_preamble)` with
/// `>= 2` targets and `>= 2` system headers, and concurrently builds or reuses
/// content-addressed `.gch` precompiled headers under `<out_dir>/.cas/pch/<key>/`.
fn synthesize_shared_pchs(
    libs: &[CppSharedLibSpec],
    bins: &[CppBinSpec],
    out_dir: &Path,
) -> Result<BTreeMap<PchTargetKey, SynthesizedPch>, RunError> {
    type GroupKey = (String, Vec<String>, Vec<String>);
    struct GroupEntry {
        targets: BTreeSet<(String, String)>,
        members: Vec<PchTargetKey>,
    }

    let mut groups: BTreeMap<GroupKey, GroupEntry> = BTreeMap::new();

    let mut scan_target = |kind: &str, name: &str, sources: &[PathBuf], cflags: &[String]| {
        if !sources.iter().any(|p| is_cpp_source(p)) {
            return;
        }
        let compiler = compiler_for_sources(sources);
        let norm_cflags = cflags_without_output(cflags);
        for (src_idx, src) in sources.iter().enumerate() {
            if !is_cpp_source(src) {
                continue;
            }
            let Ok(text) = fs::read_to_string(src) else {
                continue;
            };
            let preamble = extract_leading_system_include_preamble(&text);
            if preamble.len() < 2 {
                continue;
            }
            let gkey = (compiler.clone(), norm_cflags.clone(), preamble);
            let entry = groups.entry(gkey).or_insert_with(|| GroupEntry {
                targets: BTreeSet::new(),
                members: Vec::new(),
            });
            entry.targets.insert((kind.to_owned(), name.to_owned()));
            entry.members.push((kind.to_owned(), name.to_owned(), src_idx));
        }
    };

    for lib in libs {
        scan_target("shared_lib", &lib.name, &lib.sources, &lib.cflags);
    }
    for bin in bins {
        scan_target("bin", &bin.name, &bin.sources, &bin.cflags);
    }

    let mut result: BTreeMap<PchTargetKey, SynthesizedPch> = BTreeMap::new();
    let mut build_jobs: Vec<PchBuildJob> = Vec::new();

    for ((compiler, cflags, preamble), entry) in groups {
        if entry.targets.len() < 2 {
            continue;
        }
        let pch_key = compute_pch_key(&compiler, &cflags, &preamble);
        let pch_dir = cas_entry_dir(out_dir, "pch", &pch_key);
        let header_path = pch_dir.join("preamble.hpp");
        let gch_path = pch_dir.join("preamble.hpp.gch");

        if !(header_path.is_file() && gch_path.is_file()) {
            build_jobs.push(PchBuildJob {
                pch_key: pch_key.clone(),
                compiler,
                cflags,
                preamble,
                pch_dir,
                header_path: header_path.clone(),
                gch_path,
            });
        }

        let synth = SynthesizedPch {
            pch_key,
            header_path,
        };
        for member in entry.members {
            result.insert(member, synth.clone());
        }
    }

    if build_jobs.len() == 1 {
        build_one_pch(&build_jobs[0])?;
    } else if build_jobs.len() > 1 {
        let job_results: Vec<Result<(), RunError>> = std::thread::scope(|scope| {
            let handles: Vec<_> = build_jobs
                .iter()
                .map(|job| scope.spawn(move || build_one_pch(job)))
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .map_err(|_| internal("parallel C++ PCH worker thread panicked"))?
                })
                .collect()
        });
        for res in job_results {
            res?;
        }
    }

    Ok(result)
}

fn target_pch_key_tag(source_pchs: &[Option<&SynthesizedPch>]) -> String {
    if source_pchs.iter().all(Option::is_none) {
        return String::new();
    }
    if source_pchs.len() == 1
        && let Some(pch) = source_pchs[0]
    {
        return pch.pch_key.clone();
    }
    let mut parts = Vec::with_capacity(source_pchs.len());
    for (idx, pch) in source_pchs.iter().enumerate() {
        if let Some(p) = pch {
            parts.push(format!("{idx}:{}", p.pch_key));
        }
    }
    parts.join(",")
}

fn hash_source_files(sources: &[PathBuf]) -> Result<String, RunError> {
    let mut sorted = sources.to_vec();
    sorted.sort();
    let mut hasher = blake3::Hasher::new();
    feed(&mut hasher, b"mantle.cpp-sources.v1");
    for src in &sorted {
        let bytes =
            fs::read(src).map_err(|err| internal(format!("read source {}: {err}", src.display())))?;
        feed(&mut hasher, src.to_string_lossy().as_bytes());
        feed(&mut hasher, &bytes);
    }
    Ok(blake3_tag(&hasher))
}

#[allow(clippy::too_many_arguments)]
fn compute_target_input_key(
    kind: &str,
    name: &str,
    sources_digest: &str,
    header_digest: &str,
    include_dirs: &[PathBuf],
    cflags: &[String],
    dep_abi_digests: &BTreeMap<&str, &str>,
    pch_key: &str,
) -> String {
    let mut hasher = blake3::Hasher::new();
    feed(&mut hasher, CPP_ABI_INPUT_KEY_DOMAIN.as_bytes());
    feed(&mut hasher, kind.as_bytes());
    feed(&mut hasher, name.as_bytes());
    feed(&mut hasher, sources_digest.as_bytes());
    feed(&mut hasher, header_digest.as_bytes());
    feed(&mut hasher, b"include_dirs");
    for dir in include_dirs {
        feed(&mut hasher, dir.to_string_lossy().as_bytes());
    }
    feed(&mut hasher, b"cflags");
    for flag in cflags {
        feed(&mut hasher, flag.as_bytes());
    }
    feed(&mut hasher, b"dep_abi_digests");
    for (dep, digest) in dep_abi_digests {
        feed(&mut hasher, dep.as_bytes());
        feed(&mut hasher, digest.as_bytes());
    }
    if !pch_key.is_empty() {
        feed(&mut hasher, b"pch_key");
        feed(&mut hasher, pch_key.as_bytes());
    }
    blake3_tag(&hasher)
}

fn shared_lib_path(out_dir: &Path, name: &str) -> PathBuf {
    out_dir.join(format!("lib{name}.so"))
}

fn shared_lib_sidecar_path(out_dir: &Path, name: &str) -> PathBuf {
    out_dir.join(format!("lib{name}.so.abi-key.json"))
}

fn bin_path(out_dir: &Path, name: &str) -> PathBuf {
    out_dir.join(name)
}

fn bin_sidecar_path(out_dir: &Path, name: &str) -> PathBuf {
    out_dir.join(format!("{name}.bin.abi-key.json"))
}

#[derive(Clone, Debug)]
struct UnwrappedGccConfig {
    binary: PathBuf,
    compile_flags: Vec<String>,
    link_flags: Vec<String>,
}

fn find_executable_in_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn probe_unwrapped_gcc(compiler_name: &str) -> Option<UnwrappedGccConfig> {
    if compiler_name != "g++" && compiler_name != "gcc" {
        return None;
    }
    let resolved = find_executable_in_path(compiler_name)?;
    let canon = fs::canonicalize(&resolved).ok()?;
    let bin_dir = canon.parent()?;
    let wrap_root = bin_dir.parent()?;
    let nix_support = wrap_root.join("nix-support");
    if !nix_support.is_dir() {
        return None;
    }
    let script = fs::read_to_string(&canon).ok()?;
    if !script.starts_with("#!") {
        return None;
    }
    let suffix = format!("/bin/{compiler_name}");
    let unwrapped_bin = script
        .split(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == '=')
        .find(|tok| tok.starts_with("/nix/store/") && tok.ends_with(&suffix))
        .map(PathBuf::from)?;
    if !unwrapped_bin.is_file() {
        return None;
    }

    let mut compile_flags = Vec::new();
    for fname in ["libc-cflags", "cc-cflags", "libcxx-cxxflags"] {
        if let Ok(text) = fs::read_to_string(nix_support.join(fname)) {
            compile_flags.extend(text.split_whitespace().map(str::to_owned));
        }
    }
    let mut link_flags = Vec::new();
    for fname in ["libc-crt1-cflags", "cc-ldflags", "libc-ldflags"] {
        if let Ok(text) = fs::read_to_string(nix_support.join(fname)) {
            link_flags.extend(text.split_whitespace().map(str::to_owned));
        }
    }
    if let Ok(dl) = fs::read_to_string(nix_support.join("dynamic-linker")) {
        let trimmed = dl.trim();
        if !trimmed.is_empty() {
            link_flags.push(format!("-Wl,-dynamic-linker,{trimmed}"));
        }
    }
    Some(UnwrappedGccConfig {
        binary: unwrapped_bin,
        compile_flags,
        link_flags,
    })
}

fn cached_unwrapped_gcc(compiler_name: &str) -> Option<&'static UnwrappedGccConfig> {
    use std::sync::OnceLock;
    static UNWRAPPED_GXX: OnceLock<Option<UnwrappedGccConfig>> = OnceLock::new();
    static UNWRAPPED_GCC: OnceLock<Option<UnwrappedGccConfig>> = OnceLock::new();
    match compiler_name {
        "g++" => UNWRAPPED_GXX
            .get_or_init(|| probe_unwrapped_gcc("g++"))
            .as_ref(),
        "gcc" => UNWRAPPED_GCC
            .get_or_init(|| probe_unwrapped_gcc("gcc"))
            .as_ref(),
        _ => None,
    }
}

fn has_mold_linker() -> bool {
    use std::sync::OnceLock;
    static HAS_MOLD: OnceLock<bool> = OnceLock::new();
    *HAS_MOLD.get_or_init(|| find_executable_in_path("mold").is_some())
}

fn run_compiler(compiler: &str, args: &[String], label: &str) -> Result<(), RunError> {
    let is_compile_only = args
        .iter()
        .any(|a| a == "-c" || a == "c++-header" || a == "c-header");
    let has_explicit_ld = args.iter().any(|a| a.starts_with("-fuse-ld="));

    let mut cmd = if let Some(unwrapped) = cached_unwrapped_gcc(compiler) {
        let mut c = Command::new(&unwrapped.binary);
        c.arg("-pipe");
        c.args(&unwrapped.compile_flags);
        if !is_compile_only {
            c.args(&unwrapped.link_flags);
            if !has_explicit_ld && has_mold_linker() {
                c.arg("-fuse-ld=mold");
            }
        }
        c.args(args);
        c
    } else {
        let mut c = Command::new(compiler);
        if !is_compile_only && !has_explicit_ld && has_mold_linker() {
            c.arg("-fuse-ld=mold");
        }
        c.args(args);
        c
    };

    let output = cmd
        .output()
        .map_err(|err| internal(format!("failed to spawn `{compiler}` for {label}: {err}")))?;
    if !output.status.success() {
        return Err(RunError::Build(format!(
            "`{compiler}` failed for {label}: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn compile_and_collect_depfile_headers(
    compiler: &str,
    name: &str,
    is_shared: bool,
    sources: &[PathBuf],
    include_dirs: &[PathBuf],
    dep_libs: &[String],
    cflags: &[String],
    source_pchs: &[Option<&SynthesizedPch>],
    out_dir: &Path,
    out_path: &Path,
) -> Result<Vec<PathBuf>, RunError> {
    let rpath_arg = format!("-Wl,-rpath,{}", out_dir.display());
    let rpath_link_arg = format!("-Wl,-rpath-link,{}", out_dir.display());
    let lib_search_arg = format!("-L{}", out_dir.display());

    if sources.len() == 1 {
        let depfile = out_dir.join(format!("{name}.d"));
        let mut args = Vec::new();
        if let Some(pch) = source_pchs.first().copied().flatten() {
            args.push("-include".to_owned());
            args.push(pch.header_path.display().to_string());
            if !is_shared {
                args.push("-fPIC".to_owned());
            }
        }
        if is_shared {
            args.push("-shared".to_owned());
            args.push("-fPIC".to_owned());
            args.push(format!("-Wl,-soname,lib{name}.so"));
        }
        args.push("-MMD".to_owned());
        args.push("-MF".to_owned());
        args.push(depfile.display().to_string());
        args.push(rpath_arg);
        args.push(rpath_link_arg);
        args.push(lib_search_arg);
        for inc in include_dirs {
            args.push(format!("-I{}", inc.display()));
        }
        args.extend(cflags.iter().cloned());
        args.push(sources[0].display().to_string());
        for dep in dep_libs {
            args.push(format!("-l{dep}"));
        }
        args.push("-o".to_owned());
        args.push(out_path.display().to_string());

        run_compiler(compiler, &args, name)?;

        let dep_contents = fs::read_to_string(&depfile).map_err(|err| {
            internal(format!(
                "failed to read depfile {}: {err}",
                depfile.display()
            ))
        })?;
        return Ok(parse_makefile_depfile(&dep_contents));
    }

    // Multiple sources: compile each translation unit with its own -MMD -MF depfile,
    // then link all object files together.
    let mut objects = Vec::with_capacity(sources.len());
    let mut merged_headers = Vec::new();
    let mut seen_headers = BTreeSet::new();

    for (idx, src) in sources.iter().enumerate() {
        let obj = out_dir.join(format!("{name}_{idx}.o"));
        let depfile = out_dir.join(format!("{name}_{idx}.d"));
        let mut compile_args = Vec::new();
        if let Some(pch) = source_pchs.get(idx).copied().flatten() {
            compile_args.push("-include".to_owned());
            compile_args.push(pch.header_path.display().to_string());
            if !is_shared {
                compile_args.push("-fPIC".to_owned());
            }
        }
        compile_args.push("-c".to_owned());
        if is_shared {
            compile_args.push("-fPIC".to_owned());
        }
        compile_args.push("-MMD".to_owned());
        compile_args.push("-MF".to_owned());
        compile_args.push(depfile.display().to_string());
        for inc in include_dirs {
            compile_args.push(format!("-I{}", inc.display()));
        }
        compile_args.extend(cflags.iter().cloned());
        compile_args.push(src.display().to_string());
        compile_args.push("-o".to_owned());
        compile_args.push(obj.display().to_string());

        run_compiler(compiler, &compile_args, name)?;

        let dep_contents = fs::read_to_string(&depfile).map_err(|err| {
            internal(format!(
                "failed to read depfile {}: {err}",
                depfile.display()
            ))
        })?;
        for header in parse_makefile_depfile(&dep_contents) {
            if seen_headers.insert(header.clone()) {
                merged_headers.push(header);
            }
        }
        objects.push(obj);
    }

    let mut link_args = Vec::new();
    if is_shared {
        link_args.push("-shared".to_owned());
        link_args.push("-fPIC".to_owned());
        link_args.push(format!("-Wl,-soname,lib{name}.so"));
    }
    link_args.push(rpath_arg);
    link_args.push(rpath_link_arg);
    link_args.push(lib_search_arg);
    for obj in &objects {
        link_args.push(obj.display().to_string());
    }
    for dep in dep_libs {
        link_args.push(format!("-l{dep}"));
    }
    link_args.push("-o".to_owned());
    link_args.push(out_path.display().to_string());

    run_compiler(compiler, &link_args, name)?;
    Ok(merged_headers)
}

enum LibOutcome {
    Reused {
        name: String,
        abi_digest: String,
        upstream_touched: bool,
    },
    Compiled {
        name: String,
        abi_digest: String,
    },
}

enum BinOutcome {
    Reused {
        name: String,
        output_path: PathBuf,
        upstream_touched: bool,
    },
    Linked {
        name: String,
        output_path: PathBuf,
    },
}

#[allow(clippy::too_many_arguments)]
fn try_restore_cpp_from_cas(
    out_dir: &Path,
    cas_kind: &str,
    target_kind: &str,
    name: &str,
    artifact_file_name: &str,
    out_path: &Path,
    sidecar_path: &Path,
    candidate_key: Option<&str>,
    base_key: &str,
    sources_digest: &str,
    include_dirs: &[PathBuf],
    cflags: &[String],
    dep_abi_digests: &BTreeMap<&str, &str>,
    pch_key: &str,
    require_abi_digest: bool,
) -> Option<CppTargetSidecar> {
    let mut candidate_dirs: Vec<PathBuf> = Vec::with_capacity(2);
    if let Some(key) = candidate_key {
        candidate_dirs.push(cas_entry_dir(out_dir, cas_kind, key));
    }
    let idx_path = cas_base_index_path(out_dir, cas_kind, base_key);
    if let Ok(stored_key) = fs::read_to_string(&idx_path) {
        let trimmed = stored_key.trim();
        if !trimmed.is_empty() {
            let dir = cas_entry_dir(out_dir, cas_kind, trimmed);
            if !candidate_dirs.contains(&dir) {
                candidate_dirs.push(dir);
            }
        }
    }

    for cas_dir in candidate_dirs {
        let Some(cas_sidecar) = read_sidecar(&cas_dir.join("sidecar.json")) else {
            continue;
        };
        if require_abi_digest && cas_sidecar.abi_digest.is_none() {
            continue;
        }
        // Strictly re-hash all cached depfile headers so header edits NEVER serve stale CAS.
        let Ok(recomputed_header_digest) = compute_c_header_digest(&cas_sidecar.depfile_headers)
        else {
            continue;
        };
        let recomputed_key = compute_target_input_key(
            target_kind,
            name,
            sources_digest,
            &recomputed_header_digest,
            include_dirs,
            cflags,
            dep_abi_digests,
            pch_key,
        );
        if recomputed_key != cas_sidecar.input_key {
            continue;
        }
        let cas_artifact = cas_dir.join(artifact_file_name);
        if !cas_artifact.is_file() {
            continue;
        }
        if raw_file_blake3(&cas_artifact).ok().as_deref()
            != Some(cas_sidecar.output_raw_blake3.as_str())
        {
            continue;
        }
        if link_or_copy_atomic(&cas_artifact, out_path).is_err() {
            continue;
        }
        if let Ok(json) = serde_json::to_vec(&cas_sidecar)
            && write_atomic(sidecar_path, &json).is_ok()
        {
            return Some(cas_sidecar);
        }
    }
    None
}

fn populate_cpp_cas(
    out_dir: &Path,
    cas_kind: &str,
    artifact_file_name: &str,
    out_path: &Path,
    sidecar: &CppTargetSidecar,
    base_key: &str,
) {
    let cas_dir = cas_entry_dir(out_dir, cas_kind, &sidecar.input_key);
    let cas_sidecar_path = cas_dir.join("sidecar.json");
    let already_present = read_sidecar(&cas_sidecar_path).is_some_and(|existing| {
        existing.input_key == sidecar.input_key
            && existing.output_raw_blake3 == sidecar.output_raw_blake3
    });
    if !already_present && fs::create_dir_all(&cas_dir).is_ok() {
        let cas_artifact = cas_dir.join(artifact_file_name);
        if link_or_copy_atomic(out_path, &cas_artifact).is_ok()
            && let Ok(json) = serde_json::to_vec(sidecar)
        {
            let _ = write_atomic(&cas_sidecar_path, &json);
        }
    }
    let idx_path = cas_base_index_path(out_dir, cas_kind, base_key);
    if let Some(parent) = idx_path.parent()
        && fs::create_dir_all(parent).is_ok()
    {
        let _ = write_atomic(&idx_path, sidecar.input_key.as_bytes());
    }
}

type PrecompiledKey = (String, String);

struct PrecompiledTarget {
    objects: Vec<PathBuf>,
    depfile_headers: Vec<PathBuf>,
}

fn link_precompiled_objects(
    compiler: &str,
    name: &str,
    is_shared: bool,
    objects: &[PathBuf],
    dep_libs: &[String],
    out_dir: &Path,
    out_path: &Path,
) -> Result<(), RunError> {
    let mut link_args = Vec::new();
    if is_shared {
        link_args.push("-shared".to_owned());
        link_args.push("-fPIC".to_owned());
        link_args.push(format!("-Wl,-soname,lib{name}.so"));
    }
    link_args.push(format!("-Wl,-rpath,{}", out_dir.display()));
    link_args.push(format!("-Wl,-rpath-link,{}", out_dir.display()));
    link_args.push(format!("-L{}", out_dir.display()));
    for obj in objects {
        link_args.push(obj.display().to_string());
    }
    for dep in dep_libs {
        link_args.push(format!("-l{dep}"));
    }
    link_args.push("-o".to_owned());
    link_args.push(out_path.display().to_string());
    run_compiler(compiler, &link_args, name)
}

/// On cold builds (where `<out_dir>/.cas/lib` is absent and outputs do not yet exist),
/// all C/C++ translation units depend ONLY on headers already on disk — NOT on upstream
/// `.so` link outputs! Compiling all cold `.cpp -> .o` TUs concurrently across all CPU
/// cores BEFORE topological wave linking cuts multi-wave cold C++20 build latency by ~3x.
fn precompile_cold_targets(
    libs: &[CppSharedLibSpec],
    bins: &[CppBinSpec],
    out_dir: &Path,
    pch_map: &BTreeMap<PchTargetKey, SynthesizedPch>,
) -> Result<BTreeMap<PrecompiledKey, PrecompiledTarget>, RunError> {
    if libs.len() + bins.len() < 2 || out_dir.join(".cas/lib").is_dir() {
        return Ok(BTreeMap::new());
    }
    struct ColdCompileJob<'a> {
        kind: &'static str,
        name: &'a str,
        is_shared: bool,
        sources: &'a [PathBuf],
        include_dirs: &'a [PathBuf],
        cflags: &'a [String],
    }

    let mut jobs: Vec<ColdCompileJob<'_>> = Vec::new();
    for lib in libs {
        if !shared_lib_path(out_dir, &lib.name).is_file() {
            jobs.push(ColdCompileJob {
                kind: "shared_lib",
                name: &lib.name,
                is_shared: true,
                sources: &lib.sources,
                include_dirs: &lib.include_dirs,
                cflags: &lib.cflags,
            });
        }
    }
    for bin in bins {
        if !bin_path(out_dir, &bin.name).is_file() {
            jobs.push(ColdCompileJob {
                kind: "bin",
                name: &bin.name,
                is_shared: false,
                sources: &bin.sources,
                include_dirs: &bin.include_dirs,
                cflags: &bin.cflags,
            });
        }
    }
    if jobs.len() < 2 {
        return Ok(BTreeMap::new());
    }

    let obj_dir = out_dir.join("_cold_obj");
    fs::create_dir_all(&obj_dir)
        .map_err(|err| internal(format!("create {}: {err}", obj_dir.display())))?;

    let results: Vec<Result<(PrecompiledKey, PrecompiledTarget), RunError>> =
        std::thread::scope(|scope| {
            let handles: Vec<_> = jobs
                .iter()
                .map(|job| {
                    let obj_dir_ref = obj_dir.as_path();
                    scope.spawn(move || {
                        let compiler = compiler_for_sources(job.sources);
                        let mut objects = Vec::with_capacity(job.sources.len());
                        let mut merged_headers = Vec::new();
                        let mut seen_headers = BTreeSet::new();
                        for (idx, src) in job.sources.iter().enumerate() {
                            let obj =
                                obj_dir_ref.join(format!("{}_{}_{idx}.o", job.kind, job.name));
                            let depfile =
                                obj_dir_ref.join(format!("{}_{}_{idx}.d", job.kind, job.name));
                            let mut args = Vec::new();
                            let pch = pch_map.get(&(
                                job.kind.to_owned(),
                                job.name.to_owned(),
                                idx,
                            ));
                            if let Some(pch) = pch {
                                args.push("-include".to_owned());
                                args.push(pch.header_path.display().to_string());
                                if !job.is_shared {
                                    args.push("-fPIC".to_owned());
                                }
                            }
                            args.push("-c".to_owned());
                            if job.is_shared {
                                args.push("-fPIC".to_owned());
                            }
                            args.push("-MMD".to_owned());
                            args.push("-MF".to_owned());
                            args.push(depfile.display().to_string());
                            for inc in job.include_dirs {
                                args.push(format!("-I{}", inc.display()));
                            }
                            args.extend(job.cflags.iter().cloned());
                            args.push(src.display().to_string());
                            args.push("-o".to_owned());
                            args.push(obj.display().to_string());

                            run_compiler(&compiler, &args, job.name)?;
                            let dep_contents = fs::read_to_string(&depfile).map_err(|err| {
                                internal(format!(
                                    "failed to read depfile {}: {err}",
                                    depfile.display()
                                ))
                            })?;
                            for header in parse_makefile_depfile(&dep_contents) {
                                if seen_headers.insert(header.clone()) {
                                    merged_headers.push(header);
                                }
                            }
                            objects.push(obj);
                        }
                        Ok((
                            (job.kind.to_owned(), job.name.to_owned()),
                            PrecompiledTarget {
                                objects,
                                depfile_headers: merged_headers,
                            },
                        ))
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join().map_err(|_| {
                        internal("parallel C/C++ cold precompile worker thread panicked")
                    })?
                })
                .collect()
        });

    let mut map = BTreeMap::new();
    for res in results {
        let (k, v) = res?;
        map.insert(k, v);
    }
    Ok(map)
}

#[allow(clippy::too_many_arguments)]
fn execute_one_shared_lib(
    spec: &CppSharedLibSpec,
    out_dir: &Path,
    prev_abi_digests: &BTreeMap<String, String>,
    current_abi_digests: &BTreeMap<String, String>,
    upstream_recompiled: &BTreeSet<String>,
    pch_map: &BTreeMap<PchTargetKey, SynthesizedPch>,
    precompiled: &BTreeMap<PrecompiledKey, PrecompiledTarget>,
) -> Result<LibOutcome, RunError> {
    let name = spec.name.as_str();
    let artifact_name = format!("lib{name}.so");
    let out_path = shared_lib_path(out_dir, name);
    let sidecar_path = shared_lib_sidecar_path(out_dir, name);

    let source_pchs: Vec<Option<&SynthesizedPch>> = (0..spec.sources.len())
        .map(|idx| pch_map.get(&("shared_lib".to_owned(), spec.name.clone(), idx)))
        .collect();
    let pch_key = target_pch_key_tag(&source_pchs);

    let sources_digest = hash_source_files(&spec.sources)?;
    let dep_abi_digests: BTreeMap<&str, &str> = spec
        .dep_libs
        .iter()
        .filter_map(|d| {
            current_abi_digests
                .get(d)
                .map(|digest| (d.as_str(), digest.as_str()))
        })
        .collect();
    let upstream_touched = spec
        .dep_libs
        .iter()
        .any(|d| upstream_recompiled.contains(d));
    let base_key = compute_target_input_key(
        "shared_lib",
        name,
        &sources_digest,
        "",
        &spec.include_dirs,
        &spec.cflags,
        &dep_abi_digests,
        &pch_key,
    );

    let existing_sidecar = read_sidecar(&sidecar_path);
    let candidate_key = existing_sidecar.as_ref().and_then(|sidecar| {
        let header_digest = compute_c_header_digest(&sidecar.depfile_headers).ok()?;
        Some(compute_target_input_key(
            "shared_lib",
            name,
            &sources_digest,
            &header_digest,
            &spec.include_dirs,
            &spec.cflags,
            &dep_abi_digests,
            &pch_key,
        ))
    });

    if let Some(sidecar) = existing_sidecar.as_ref()
        && let Some(prev_sidecar_abi) = sidecar.abi_digest.as_ref()
        && prev_abi_digests.get(name) == Some(prev_sidecar_abi)
        && out_path.is_file()
        && raw_file_blake3(&out_path).is_ok_and(|h| h == sidecar.output_raw_blake3)
        && candidate_key.as_deref() == Some(sidecar.input_key.as_str())
    {
        return Ok(LibOutcome::Reused {
            name: spec.name.clone(),
            abi_digest: prev_sidecar_abi.clone(),
            upstream_touched,
        });
    }

    if let Some(restored) = try_restore_cpp_from_cas(
        out_dir,
        "lib",
        "shared_lib",
        name,
        &artifact_name,
        &out_path,
        &sidecar_path,
        candidate_key.as_deref(),
        &base_key,
        &sources_digest,
        &spec.include_dirs,
        &spec.cflags,
        &dep_abi_digests,
        &pch_key,
        true,
    ) && let Some(restored_abi) = restored.abi_digest
    {
        return Ok(LibOutcome::Reused {
            name: spec.name.clone(),
            abi_digest: restored_abi,
            upstream_touched,
        });
    }

    let compiler = compiler_for_sources(&spec.sources);
    let out_tmp = atomic_tmp_path(&out_path, "build");
    let depfile_headers = if let Some(pre) =
        precompiled.get(&("shared_lib".to_owned(), spec.name.clone()))
    {
        if let Err(err) = link_precompiled_objects(
            &compiler,
            name,
            true,
            &pre.objects,
            &spec.dep_libs,
            out_dir,
            &out_tmp,
        ) {
            let _ = fs::remove_file(&out_tmp);
            return Err(err);
        }
        pre.depfile_headers.clone()
    } else {
        match compile_and_collect_depfile_headers(
            &compiler,
            name,
            true,
            &spec.sources,
            &spec.include_dirs,
            &spec.dep_libs,
            &spec.cflags,
            &source_pchs,
            out_dir,
            &out_tmp,
        ) {
            Ok(headers) => headers,
            Err(err) => {
                let _ = fs::remove_file(&out_tmp);
                return Err(err);
            }
        }
    };
    fs::rename(&out_tmp, &out_path).map_err(|err| {
        let _ = fs::remove_file(&out_tmp);
        internal(format!(
            "rename {} -> {}: {err}",
            out_tmp.display(),
            out_path.display()
        ))
    })?;

    let header_digest = compute_c_header_digest(&depfile_headers)?;
    let input_key = compute_target_input_key(
        "shared_lib",
        name,
        &sources_digest,
        &header_digest,
        &spec.include_dirs,
        &spec.cflags,
        &dep_abi_digests,
        &pch_key,
    );
    let surface = extract_elf64_abi_surface(&out_path)?;
    let sidecar = CppTargetSidecar {
        input_key,
        output_raw_blake3: surface.raw_file_blake3,
        abi_digest: Some(surface.abi_digest.clone()),
        depfile_headers,
    };
    let json = serde_json::to_vec(&sidecar)
        .map_err(|err| internal(format!("encode sidecar for `{name}`: {err}")))?;
    write_atomic(&sidecar_path, &json)?;
    populate_cpp_cas(out_dir, "lib", &artifact_name, &out_path, &sidecar, &base_key);

    Ok(LibOutcome::Compiled {
        name: spec.name.clone(),
        abi_digest: surface.abi_digest,
    })
}

fn execute_one_bin(
    spec: &CppBinSpec,
    out_dir: &Path,
    current_abi_digests: &BTreeMap<String, String>,
    upstream_recompiled: &BTreeSet<String>,
    pch_map: &BTreeMap<PchTargetKey, SynthesizedPch>,
    precompiled: &BTreeMap<PrecompiledKey, PrecompiledTarget>,
) -> Result<BinOutcome, RunError> {
    let name = spec.name.as_str();
    let out_path = bin_path(out_dir, name);
    let sidecar_path = bin_sidecar_path(out_dir, name);

    let source_pchs: Vec<Option<&SynthesizedPch>> = (0..spec.sources.len())
        .map(|idx| pch_map.get(&("bin".to_owned(), spec.name.clone(), idx)))
        .collect();
    let pch_key = target_pch_key_tag(&source_pchs);

    let sources_digest = hash_source_files(&spec.sources)?;
    let dep_abi_digests: BTreeMap<&str, &str> = spec
        .dep_libs
        .iter()
        .filter_map(|d| {
            current_abi_digests
                .get(d)
                .map(|digest| (d.as_str(), digest.as_str()))
        })
        .collect();
    let upstream_touched = spec
        .dep_libs
        .iter()
        .any(|d| upstream_recompiled.contains(d));
    let base_key = compute_target_input_key(
        "bin",
        name,
        &sources_digest,
        "",
        &spec.include_dirs,
        &spec.cflags,
        &dep_abi_digests,
        &pch_key,
    );

    let existing_sidecar = read_sidecar(&sidecar_path);
    let candidate_key = existing_sidecar.as_ref().and_then(|sidecar| {
        let header_digest = compute_c_header_digest(&sidecar.depfile_headers).ok()?;
        Some(compute_target_input_key(
            "bin",
            name,
            &sources_digest,
            &header_digest,
            &spec.include_dirs,
            &spec.cflags,
            &dep_abi_digests,
            &pch_key,
        ))
    });

    if let Some(sidecar) = existing_sidecar.as_ref()
        && out_path.is_file()
        && raw_file_blake3(&out_path).is_ok_and(|h| h == sidecar.output_raw_blake3)
        && candidate_key.as_deref() == Some(sidecar.input_key.as_str())
    {
        return Ok(BinOutcome::Reused {
            name: spec.name.clone(),
            output_path: out_path,
            upstream_touched,
        });
    }

    if try_restore_cpp_from_cas(
        out_dir,
        "bin",
        "bin",
        name,
        name,
        &out_path,
        &sidecar_path,
        candidate_key.as_deref(),
        &base_key,
        &sources_digest,
        &spec.include_dirs,
        &spec.cflags,
        &dep_abi_digests,
        &pch_key,
        false,
    )
    .is_some()
    {
        return Ok(BinOutcome::Reused {
            name: spec.name.clone(),
            output_path: out_path,
            upstream_touched,
        });
    }

    let compiler = compiler_for_sources(&spec.sources);
    let out_tmp = atomic_tmp_path(&out_path, "build");
    let depfile_headers = if let Some(pre) = precompiled.get(&("bin".to_owned(), spec.name.clone()))
    {
        if let Err(err) = link_precompiled_objects(
            &compiler,
            name,
            false,
            &pre.objects,
            &spec.dep_libs,
            out_dir,
            &out_tmp,
        ) {
            let _ = fs::remove_file(&out_tmp);
            return Err(err);
        }
        pre.depfile_headers.clone()
    } else {
        match compile_and_collect_depfile_headers(
            &compiler,
            name,
            false,
            &spec.sources,
            &spec.include_dirs,
            &spec.dep_libs,
            &spec.cflags,
            &source_pchs,
            out_dir,
            &out_tmp,
        ) {
            Ok(headers) => headers,
            Err(err) => {
                let _ = fs::remove_file(&out_tmp);
                return Err(err);
            }
        }
    };
    fs::rename(&out_tmp, &out_path).map_err(|err| {
        let _ = fs::remove_file(&out_tmp);
        internal(format!(
            "rename {} -> {}: {err}",
            out_tmp.display(),
            out_path.display()
        ))
    })?;

    let header_digest = compute_c_header_digest(&depfile_headers)?;
    let input_key = compute_target_input_key(
        "bin",
        name,
        &sources_digest,
        &header_digest,
        &spec.include_dirs,
        &spec.cflags,
        &dep_abi_digests,
        &pch_key,
    );
    let sidecar = CppTargetSidecar {
        input_key,
        output_raw_blake3: raw_file_blake3(&out_path)?,
        abi_digest: None,
        depfile_headers,
    };
    let json = serde_json::to_vec(&sidecar)
        .map_err(|err| internal(format!("encode sidecar for `{name}`: {err}")))?;
    write_atomic(&sidecar_path, &json)?;
    populate_cpp_cas(out_dir, "bin", name, &out_path, &sidecar, &base_key);

    Ok(BinOutcome::Linked {
        name: spec.name.clone(),
        output_path: out_path,
    })
}

/// Executes a native C/C++ shared-library + binary DAG with ELF `.dynsym` ABI early cutoff.
///
/// Independent shared libraries in each topological wave are compiled concurrently via
/// `std::thread::scope`, followed by concurrent binary linking. Downstream targets depend
/// only on upstream ELF `.dynsym` `abi_digest`s, skipping recompilation and relinking when
/// upstream private implementations change without altering exported dynamic symbols.
pub fn execute_cpp_abi_cutoff_pipeline(
    libs: &[CppSharedLibSpec],
    bins: &[CppBinSpec],
    out_dir: &Path,
    prev_abi_digests: &BTreeMap<String, String>,
) -> Result<CppAbiPipelineReport, RunError> {
    let started = Instant::now();
    let waves = validate_and_partition_lib_waves(libs, bins)?;
    fs::create_dir_all(out_dir)
        .map_err(|err| internal(format!("create {}: {err}", out_dir.display())))?;
    let canonical_out = fs::canonicalize(out_dir).unwrap_or_else(|_| out_dir.to_path_buf());
    let pch_map = synthesize_shared_pchs(libs, bins, &canonical_out)?;
    let pch_ref = &pch_map;
    let precompiled = precompile_cold_targets(libs, bins, &canonical_out, pch_ref)?;
    let precompiled_ref = &precompiled;

    let mut abi_digests: BTreeMap<String, String> = BTreeMap::new();
    let mut upstream_recompiled: BTreeSet<String> = BTreeSet::new();
    let mut compiled_targets: Vec<String> = Vec::new();
    let mut binary_outputs: BTreeMap<String, PathBuf> = BTreeMap::new();
    let mut compiled_libs = 0usize;
    let mut linked_bins = 0usize;
    let mut skipped_cutoff = 0usize;
    let mut skipped_unchanged = 0usize;

    for wave in waves {
        let abi_ref = &abi_digests;
        let upstream_ref = &upstream_recompiled;
        let out_ref = canonical_out.as_path();

        let wave_results: Vec<Result<LibOutcome, RunError>> = if wave.len() <= 1 {
            wave.iter()
                .map(|&idx| {
                    execute_one_shared_lib(
                        &libs[idx],
                        out_ref,
                        prev_abi_digests,
                        abi_ref,
                        upstream_ref,
                        pch_ref,
                        precompiled_ref,
                    )
                })
                .collect()
        } else {
            std::thread::scope(|scope| {
                let handles: Vec<_> = wave
                    .iter()
                    .map(|&idx| {
                        let spec = &libs[idx];
                        scope.spawn(move || {
                            execute_one_shared_lib(
                                spec,
                                out_ref,
                                prev_abi_digests,
                                abi_ref,
                                upstream_ref,
                                pch_ref,
                                precompiled_ref,
                            )
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| {
                        h.join()
                            .map_err(|_| internal("parallel C/C++ lib worker thread panicked"))?
                    })
                    .collect()
            })
        };

        for res in wave_results {
            match res? {
                LibOutcome::Reused {
                    name,
                    abi_digest,
                    upstream_touched,
                } => {
                    abi_digests.insert(name.clone(), abi_digest);
                    if upstream_touched {
                        skipped_cutoff += 1;
                        upstream_recompiled.insert(name);
                    } else {
                        skipped_unchanged += 1;
                    }
                }
                LibOutcome::Compiled { name, abi_digest } => {
                    abi_digests.insert(name.clone(), abi_digest);
                    compiled_libs += 1;
                    compiled_targets.push(name.clone());
                    upstream_recompiled.insert(name);
                }
            }
        }
    }

    let abi_ref = &abi_digests;
    let upstream_ref = &upstream_recompiled;
    let out_ref = canonical_out.as_path();

    let bin_results: Vec<Result<BinOutcome, RunError>> = if bins.len() <= 1 {
        bins.iter()
            .map(|spec| {
                execute_one_bin(spec, out_ref, abi_ref, upstream_ref, pch_ref, precompiled_ref)
            })
            .collect()
    } else {
        std::thread::scope(|scope| {
            let handles: Vec<_> = bins
                .iter()
                .map(|spec| {
                    scope.spawn(move || {
                        execute_one_bin(
                            spec,
                            out_ref,
                            abi_ref,
                            upstream_ref,
                            pch_ref,
                            precompiled_ref,
                        )
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join()
                        .map_err(|_| internal("parallel C/C++ bin worker thread panicked"))?
                })
                .collect()
        })
    };

    if !precompiled.is_empty() {
        let _ = fs::remove_dir_all(canonical_out.join("_cold_obj"));
    }

    for res in bin_results {
        match res? {
            BinOutcome::Reused {
                name,
                output_path,
                upstream_touched,
            } => {
                binary_outputs.insert(name, output_path);
                if upstream_touched {
                    skipped_cutoff += 1;
                } else {
                    skipped_unchanged += 1;
                }
            }
            BinOutcome::Linked { name, output_path } => {
                binary_outputs.insert(name.clone(), output_path);
                linked_bins += 1;
                compiled_targets.push(name);
            }
        }
    }

    Ok(CppAbiPipelineReport {
        compiled_libs,
        linked_bins,
        skipped_downstream_via_abi_cutoff: skipped_cutoff,
        skipped_unchanged,
        compiled_targets,
        abi_digests,
        binary_outputs,
        elapsed_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
    })
}

/// Loads a [`CppAbiManifest`] JSON file and executes it with persistent
/// `<out_dir>/abi_digests.json` state so repeated CLI invocations achieve full
/// incremental early cutoff and local `.cas/` hits across runs.
pub fn execute_cpp_abi_manifest_file(
    manifest_path: &Path,
    out_dir: &Path,
) -> Result<CppAbiPipelineReport, RunError> {
    let raw = fs::read(manifest_path).map_err(|err| {
        internal(format!(
            "read C/C++ ABI manifest {}: {err}",
            manifest_path.display()
        ))
    })?;
    let manifest: CppAbiManifest = serde_json::from_slice(&raw).map_err(|err| {
        internal(format!(
            "parse C/C++ ABI manifest {}: {err}",
            manifest_path.display()
        ))
    })?;
    fs::create_dir_all(out_dir)
        .map_err(|err| internal(format!("create {}: {err}", out_dir.display())))?;
    let digests_path = out_dir.join("abi_digests.json");
    let prev_abi_digests: BTreeMap<String, String> = fs::read(&digests_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    let report =
        execute_cpp_abi_cutoff_pipeline(&manifest.libs, &manifest.bins, out_dir, &prev_abi_digests)?;
    let encoded = serde_json::to_vec_pretty(&report.abi_digests)
        .map_err(|err| internal(format!("encode {}: {err}", digests_path.display())))?;
    write_atomic(&digests_path, &encoded)?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_binary_stdout(bin: &Path) -> String {
        let out = Command::new(bin)
            .output()
            .unwrap_or_else(|e| panic!("failed to run {}: {e}", bin.display()));
        assert!(
            out.status.success(),
            "binary {} failed: {}",
            bin.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    #[test]
    fn real_gcc_4_target_diamond_proves_abi_early_cutoff_and_exported_abi_rebuild() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_dir = tmp.path().join("src");
        let inc_dir = tmp.path().join("include");
        let out_dir = tmp.path().join("out");
        fs::create_dir_all(&src_dir).expect("mkdir src");
        fs::create_dir_all(&inc_dir).expect("mkdir include");

        // Headers
        fs::write(inc_dir.join("core.h"), "int core_value(void);\n").expect("write core.h");
        fs::write(inc_dir.join("mid1.h"), "int mid1_value(void);\n").expect("write mid1.h");
        fs::write(inc_dir.join("mid2.h"), "int mid2_value(void);\n").expect("write mid2.h");

        // Sources: libcore.so -> libmid1.so, libmid2.so -> app_bin
        let core_c = src_dir.join("libcore.c");
        let mid1_c = src_dir.join("libmid1.c");
        let mid2_c = src_dir.join("libmid2.c");
        let app_c = src_dir.join("app.c");

        fs::write(
            &core_c,
            r#"#include "core.h"
int core_value(void) { return 100; }
"#,
        )
        .expect("write libcore.c");

        fs::write(
            &mid1_c,
            r#"#include "core.h"
#include "mid1.h"
int mid1_value(void) { return core_value(); }
"#,
        )
        .expect("write libmid1.c");

        fs::write(
            &mid2_c,
            r#"#include "core.h"
#include "mid2.h"
int mid2_value(void) { return core_value(); }
"#,
        )
        .expect("write libmid2.c");

        fs::write(
            &app_c,
            r#"#include <stdio.h>
#include "mid1.h"
#include "mid2.h"
int main(void) {
    printf("result=%d\n", (mid1_value() + mid2_value()) / 2);
    return 0;
}
"#,
        )
        .expect("write app.c");

        let libs = vec![
            CppSharedLibSpec {
                name: "core".to_owned(),
                sources: vec![core_c.clone()],
                include_dirs: vec![inc_dir.clone()],
                dep_libs: vec![],
                cflags: vec!["-O2".to_owned()],
            },
            CppSharedLibSpec {
                name: "mid1".to_owned(),
                sources: vec![mid1_c],
                include_dirs: vec![inc_dir.clone()],
                dep_libs: vec!["core".to_owned()],
                cflags: vec!["-O2".to_owned()],
            },
            CppSharedLibSpec {
                name: "mid2".to_owned(),
                sources: vec![mid2_c],
                include_dirs: vec![inc_dir.clone()],
                dep_libs: vec!["core".to_owned()],
                cflags: vec!["-O2".to_owned()],
            },
        ];
        let bins = vec![CppBinSpec {
            name: "app_bin".to_owned(),
            sources: vec![app_c],
            include_dirs: vec![inc_dir],
            dep_libs: vec!["mid1".to_owned(), "mid2".to_owned()],
            cflags: vec!["-O2".to_owned()],
        }];

        // 1. Cold build: compiles all 3 shared libs and links app_bin.
        let cold = execute_cpp_abi_cutoff_pipeline(&libs, &bins, &out_dir, &BTreeMap::new())
            .expect("cold C ABI pipeline build");
        assert_eq!(cold.compiled_libs, 3);
        assert_eq!(cold.linked_bins, 1);
        assert_eq!(cold.skipped_downstream_via_abi_cutoff, 0);
        assert_eq!(cold.skipped_unchanged, 0);
        assert_eq!(cold.abi_digests.len(), 3);
        let app_bin = cold
            .binary_outputs
            .get("app_bin")
            .expect("app_bin output path");
        assert_eq!(run_binary_stdout(app_bin), "result=100");

        // 2. Private implementation edit in libcore.c (100 -> 200), exported ABI unchanged!
        fs::write(
            &core_c,
            r#"#include "core.h"
int core_value(void) { return 200; }
"#,
        )
        .expect("edit libcore.c privately");

        let private_edit =
            execute_cpp_abi_cutoff_pipeline(&libs, &bins, &out_dir, &cold.abi_digests)
                .expect("private-edit C ABI pipeline build");
        assert_eq!(private_edit.compiled_libs, 1);
        assert_eq!(private_edit.linked_bins, 0);
        assert_eq!(private_edit.skipped_downstream_via_abi_cutoff, 3);
        assert_eq!(private_edit.skipped_unchanged, 0);
        assert_eq!(private_edit.compiled_targets, vec!["core".to_owned()]);
        assert_eq!(
            private_edit.abi_digests.get("core"),
            cold.abi_digests.get("core"),
            "core ABI digest must be identical across private implementation edit"
        );
        // Running the UNTOUCHED app_bin dynamically links updated libcore.so -> result=200!
        assert_eq!(run_binary_stdout(app_bin), "result=200");

        // 3. Exported ABI change in libcore.c (add new exported symbol core_extra) -> downstream rebuilds!
        fs::write(
            &core_c,
            r#"#include "core.h"
int core_value(void) { return 200; }
int core_extra(void) { return 7; }
"#,
        )
        .expect("edit libcore.c exported ABI");

        let abi_change =
            execute_cpp_abi_cutoff_pipeline(&libs, &bins, &out_dir, &private_edit.abi_digests)
                .expect("exported-ABI-change C pipeline build");
        assert_ne!(
            abi_change.abi_digests.get("core"),
            private_edit.abi_digests.get("core"),
            "adding exported symbol must change core ABI digest"
        );
        assert_eq!(
            abi_change.compiled_libs, 3,
            "core, mid1, and mid2 must all rebuild when core's exported ABI changes"
        );

        // 4. Warm no-op build: all 4 targets skipped as unchanged.
        let noop = execute_cpp_abi_cutoff_pipeline(&libs, &bins, &out_dir, &abi_change.abi_digests)
            .expect("noop C ABI pipeline build");
        assert_eq!(noop.compiled_libs, 0);
        assert_eq!(noop.linked_bins, 0);
        assert_eq!(noop.skipped_downstream_via_abi_cutoff, 0);
        assert_eq!(noop.skipped_unchanged, 4);

        // 5. Header edit (core.h) invalidates dependents via parsed GCC -MMD depfile.
        fs::write(
            tmp.path().join("include/core.h"),
            "int core_value(void);\nint core_extra(void);\n",
        )
        .expect("edit core.h");
        let header_edit =
            execute_cpp_abi_cutoff_pipeline(&libs, &bins, &out_dir, &noop.abi_digests)
                .expect("header-edit C ABI pipeline build");
        assert_eq!(
            header_edit.compiled_libs, 3,
            "core, mid1, and mid2 all include core.h and must recompile"
        );
    }

    #[test]
    fn validates_cycles_and_unknown_dependencies() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let a_c = tmp.path().join("a.c");
        fs::write(&a_c, "int a(void) { return 1; }\n").expect("write a.c");

        let cycle_libs = vec![
            CppSharedLibSpec {
                name: "a".to_owned(),
                sources: vec![a_c.clone()],
                include_dirs: vec![],
                dep_libs: vec!["b".to_owned()],
                cflags: vec![],
            },
            CppSharedLibSpec {
                name: "b".to_owned(),
                sources: vec![a_c],
                include_dirs: vec![],
                dep_libs: vec!["a".to_owned()],
                cflags: vec![],
            },
        ];
        let err = execute_cpp_abi_cutoff_pipeline(&cycle_libs, &[], tmp.path(), &BTreeMap::new())
            .expect_err("cycle must fail");
        assert!(err.to_string().contains("cycle"));
    }

    #[test]
    fn cpp_abi_pipeline_gxx_cpp20_early_cutoff_and_branch_ping_pong() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_dir = tmp.path().join("src");
        let inc_dir = tmp.path().join("include");
        let out_dir = tmp.path().join("out");
        let manifest_path = tmp.path().join("cpp_manifest.json");
        fs::create_dir_all(&src_dir).expect("mkdir src");
        fs::create_dir_all(&inc_dir).expect("mkdir include");

        fs::write(
            inc_dir.join("core.hpp"),
            "#pragma once\nextern \"C\" int core_compute(int seed);\n",
        )
        .expect("write core.hpp");
        fs::write(
            inc_dir.join("mid1.hpp"),
            "#pragma once\nextern \"C\" int mid1_compute(int seed);\n",
        )
        .expect("write mid1.hpp");
        fs::write(
            inc_dir.join("mid2.hpp"),
            "#pragma once\nextern \"C\" int mid2_compute(int seed);\n",
        )
        .expect("write mid2.hpp");

        let core_cpp = src_dir.join("core.cpp");
        let mid1_cpp = src_dir.join("mid1.cpp");
        let mid2_cpp = src_dir.join("mid2.cpp");
        let app_cpp = src_dir.join("app.cpp");

        let core_branch_a = r#"#include "core.hpp"
#include <string>
#include <vector>

extern "C" int core_compute(int seed) {
    std::vector<int> vals = {seed, seed + 1, seed + 2};
    std::string tag = "branch_a";
    int sum = static_cast<int>(tag.size());
    for (int v : vals) {
        sum += v;
    }
    return sum;
}
"#;

        let core_private_edit = r#"#include "core.hpp"
#include <string>
#include <vector>

static __attribute__((noinline)) int internal_bonus(const std::vector<int>& vals, const std::string& label) {
    int acc = static_cast<int>(label.size()) * 10;
    for (int v : vals) {
        acc += v * 2;
    }
    return acc;
}

extern "C" int core_compute(int seed) {
    std::vector<int> vals = {seed, seed + 1, seed + 2, seed + 3};
    std::string label = "private_v2";
    return internal_bonus(vals, label);
}
"#;

        let core_branch_b_abi_break = r#"#include "core.hpp"
#include <string>
#include <vector>

extern "C" int core_compute(int seed) {
    std::vector<int> vals = {seed, 100};
    std::string tag = "branch_b_abi";
    return vals[0] + vals[1] + static_cast<int>(tag.size());
}

extern "C" int core_new_exported_symbol(void) {
    return 777;
}
"#;

        fs::write(&core_cpp, core_branch_a).expect("write core.cpp");
        fs::write(
            &mid1_cpp,
            r#"#include "core.hpp"
#include "mid1.hpp"
#include <vector>
extern "C" int mid1_compute(int seed) {
    std::vector<int> xs = {core_compute(seed), 1};
    return xs[0] + xs[1];
}
"#,
        )
        .expect("write mid1.cpp");
        fs::write(
            &mid2_cpp,
            r#"#include "core.hpp"
#include "mid2.hpp"
#include <string>
extern "C" int mid2_compute(int seed) {
    std::string s = "m2";
    return core_compute(seed) + static_cast<int>(s.size());
}
"#,
        )
        .expect("write mid2.cpp");
        fs::write(
            &app_cpp,
            r#"#include "mid1.hpp"
#include "mid2.hpp"
#include <iostream>
#include <string>
int main() {
    std::string prefix = "cpp20=";
    std::cout << prefix << mid1_compute(10) << ":" << mid2_compute(10) << "\n";
    return 0;
}
"#,
        )
        .expect("write app.cpp");

        let flags = vec!["-std=c++20".to_owned(), "-O2".to_owned()];
        let manifest = CppAbiManifest {
            libs: vec![
                CppSharedLibSpec {
                    name: "core".to_owned(),
                    sources: vec![core_cpp.clone()],
                    include_dirs: vec![inc_dir.clone()],
                    dep_libs: vec![],
                    cflags: flags.clone(),
                },
                CppSharedLibSpec {
                    name: "mid1".to_owned(),
                    sources: vec![mid1_cpp],
                    include_dirs: vec![inc_dir.clone()],
                    dep_libs: vec!["core".to_owned()],
                    cflags: flags.clone(),
                },
                CppSharedLibSpec {
                    name: "mid2".to_owned(),
                    sources: vec![mid2_cpp],
                    include_dirs: vec![inc_dir.clone()],
                    dep_libs: vec!["core".to_owned()],
                    cflags: flags.clone(),
                },
            ],
            bins: vec![CppBinSpec {
                name: "app_bin".to_owned(),
                sources: vec![app_cpp],
                include_dirs: vec![inc_dir],
                dep_libs: vec!["mid1".to_owned(), "mid2".to_owned()],
                cflags: flags,
            }],
        };
        fs::write(
            &manifest_path,
            serde_json::to_vec_pretty(&manifest).expect("encode manifest"),
        )
        .expect("write manifest");

        // 1) Branch A cold build via execute_cpp_abi_manifest_file.
        let branch_a =
            execute_cpp_abi_manifest_file(&manifest_path, &out_dir).expect("cold C++20 build");
        assert_eq!(branch_a.compiled_libs, 3, "{branch_a:?}");
        assert_eq!(branch_a.linked_bins, 1, "{branch_a:?}");
        assert!(out_dir.join("abi_digests.json").is_file());
        let app_bin = branch_a.binary_outputs["app_bin"].clone();
        // core_compute(10) = 8 + (10+11+12) = 41 -> mid1 = 42, mid2 = 43
        assert_eq!(run_binary_stdout(&app_bin), "cpp20=42:43");

        // 2) Private .cpp edit + new internal static helper (changes code size, keeps ELF ABI).
        fs::write(&core_cpp, core_private_edit).expect("write private edit");
        let priv_edit = execute_cpp_abi_manifest_file(&manifest_path, &out_dir)
            .expect("private C++20 edit build");
        assert_eq!(priv_edit.compiled_libs, 1, "{priv_edit:?}");
        assert_eq!(priv_edit.linked_bins, 0, "{priv_edit:?}");
        assert!(
            priv_edit.skipped_downstream_via_abi_cutoff >= 2,
            "{priv_edit:?}"
        );
        assert_eq!(priv_edit.abi_digests["core"], branch_a.abi_digests["core"]);
        // internal_bonus({10,11,12,13}, "private_v2") = 10*10 + 2*(46) = 192 -> mid1 = 193, mid2 = 194
        assert_eq!(run_binary_stdout(&app_bin), "cpp20=193:194");

        // 3) Breaking ABI edit (new exported extern "C" symbol) -> downstream rebuilds cleanly.
        fs::write(&core_cpp, core_branch_b_abi_break).expect("write ABI break");
        let branch_b = execute_cpp_abi_manifest_file(&manifest_path, &out_dir)
            .expect("ABI-breaking C++20 build");
        assert_ne!(branch_b.abi_digests["core"], branch_a.abi_digests["core"]);
        assert_eq!(branch_b.compiled_libs, 3, "{branch_b:?}");
        // core_compute(10) = 10 + 100 + 12 = 122 -> mid1 = 123, mid2 = 124
        assert_eq!(run_binary_stdout(&app_bin), "cpp20=123:124");

        // 4) Switch back to Branch A: 0 compiles, 0 links via .cas/!
        fs::write(&core_cpp, core_branch_a).expect("restore branch A");
        let back_to_a = execute_cpp_abi_manifest_file(&manifest_path, &out_dir)
            .expect("CAS restore branch A");
        assert_eq!(back_to_a.compiled_libs, 0, "{back_to_a:?}");
        assert_eq!(back_to_a.linked_bins, 0, "{back_to_a:?}");
        assert_eq!(back_to_a.abi_digests, branch_a.abi_digests);
        assert_eq!(run_binary_stdout(&app_bin), "cpp20=42:43");
    }

    #[test]
    fn cpp_header_comment_only_edit_rebuilds_zero_targets() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_dir = tmp.path().join("src");
        let inc_dir = tmp.path().join("include");
        let out_dir = tmp.path().join("out");
        fs::create_dir_all(&src_dir).expect("mkdir src");
        fs::create_dir_all(&inc_dir).expect("mkdir include");

        let core_hpp = inc_dir.join("core.hpp");
        fs::write(
            &core_hpp,
            "#pragma once\nextern \"C\" int core_value(int x);\n",
        )
        .expect("write core.hpp");

        let core_cpp = src_dir.join("core.cpp");
        let app_cpp = src_dir.join("app.cpp");
        fs::write(
            &core_cpp,
            "#include \"core.hpp\"\nextern \"C\" int core_value(int x) { return x + 7; }\n",
        )
        .expect("write core.cpp");
        fs::write(
            &app_cpp,
            "#include \"core.hpp\"\n#include <iostream>\nint main() { std::cout << core_value(35) << \"\\n\"; return 0; }\n",
        )
        .expect("write app.cpp");

        let libs = vec![CppSharedLibSpec {
            name: "core".to_owned(),
            sources: vec![core_cpp],
            include_dirs: vec![inc_dir.clone()],
            dep_libs: vec![],
            cflags: vec!["-std=c++20".to_owned(), "-O2".to_owned()],
        }];
        let bins = vec![CppBinSpec {
            name: "app_bin".to_owned(),
            sources: vec![app_cpp],
            include_dirs: vec![inc_dir],
            dep_libs: vec!["core".to_owned()],
            cflags: vec!["-std=c++20".to_owned(), "-O2".to_owned()],
        }];

        let cold = execute_cpp_abi_cutoff_pipeline(&libs, &bins, &out_dir, &BTreeMap::new())
            .expect("cold C++20 build");
        assert_eq!(cold.compiled_libs, 1);
        assert_eq!(cold.linked_bins, 1);
        assert_eq!(run_binary_stdout(&cold.binary_outputs["app_bin"]), "42");

        // Edit core.hpp with doc comments, block comments, blank lines, and horizontal whitespace only!
        fs::write(
            &core_hpp,
            r#"#pragma once

/// Computes the core value with an internal offset.
/* Multi-line docblock
   explaining core_value(int x) in detail. */

extern "C"    int   core_value(int x);   // trailing inline comment
"#,
        )
        .expect("comment-only edit to core.hpp");

        let comment_only =
            execute_cpp_abi_cutoff_pipeline(&libs, &bins, &out_dir, &cold.abi_digests)
                .expect("comment-only header edit build");
        assert_eq!(comment_only.compiled_libs, 0, "{comment_only:?}");
        assert_eq!(comment_only.linked_bins, 0, "{comment_only:?}");
        assert_eq!(comment_only.skipped_unchanged, 2, "{comment_only:?}");

        // Real declaration change in core.hpp MUST invalidate and rebuild!
        fs::write(
            &core_hpp,
            "#pragma once\nextern \"C\" int core_value(int x);\nextern \"C\" int core_other(void);\n",
        )
        .expect("real header edit");
        let real_edit =
            execute_cpp_abi_cutoff_pipeline(&libs, &bins, &out_dir, &comment_only.abi_digests)
                .expect("real header edit build");
        assert_eq!(real_edit.compiled_libs, 1, "{real_edit:?}");
        assert_eq!(real_edit.linked_bins, 1, "{real_edit:?}");
    }

    #[test]
    fn cpp20_auto_pch_accelerates_and_preserves_abi_cutoff() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src_dir = tmp.path().join("src");
        let inc_dir = tmp.path().join("include");
        let out_dir = tmp.path().join("out");
        let manifest_path = tmp.path().join("cpp_pch_manifest.json");
        fs::create_dir_all(&src_dir).expect("mkdir src");
        fs::create_dir_all(&inc_dir).expect("mkdir include");

        let core_hpp = inc_dir.join("core.hpp");
        fs::write(
            &core_hpp,
            "#pragma once\nextern \"C\" int core_compute(int seed);\n",
        )
        .expect("write core.hpp");
        fs::write(
            inc_dir.join("mid1.hpp"),
            "#pragma once\nextern \"C\" int mid1_compute(int seed);\n",
        )
        .expect("write mid1.hpp");
        fs::write(
            inc_dir.join("mid2.hpp"),
            "#pragma once\nextern \"C\" int mid2_compute(int seed);\n",
        )
        .expect("write mid2.hpp");

        let shared_preamble = r#"// Shared C++20 STL preamble
/* Multi-line leading comment */
#include <algorithm>
#include <array>
#include <numeric>
#include <string>
#include <unordered_map>
#include <vector>
"#;

        let core_cpp = src_dir.join("core.cpp");
        let mid1_cpp = src_dir.join("mid1.cpp");
        let mid2_cpp = src_dir.join("mid2.cpp");
        let app_cpp = src_dir.join("app.cpp");

        let core_branch_a = format!(
            r#"{shared_preamble}#include "core.hpp"
extern "C" int core_compute(int seed) {{
    std::vector<int> v = {{seed, seed + 1, seed + 2}};
    std::unordered_map<std::string, int> m = {{{{"a", 10}}}};
    return std::accumulate(v.begin(), v.end(), m["a"]);
}}
"#
        );
        let core_private_edit = format!(
            r#"{shared_preamble}#include "core.hpp"
static __attribute__((noinline)) int helper_sum(const std::vector<int>& v, int bonus) {{
    return std::accumulate(v.begin(), v.end(), bonus);
}}
extern "C" int core_compute(int seed) {{
    std::vector<int> v = {{seed, seed + 1, seed + 2}};
    std::unordered_map<std::string, int> m = {{{{"a", 100}}}};
    return helper_sum(v, m["a"]);
}}
"#
        );
        let core_branch_b_abi_break = format!(
            r#"{shared_preamble}#include "core.hpp"
extern "C" int core_compute(int seed) {{
    std::array<int, 2> arr = {{seed, 50}};
    return arr[0] + arr[1];
}}
extern "C" int core_extra_symbol(void) {{ return 999; }}
"#
        );

        fs::write(&core_cpp, &core_branch_a).expect("write core.cpp");
        fs::write(
            &mid1_cpp,
            format!(
                r#"{shared_preamble}#include "core.hpp"
#include "mid1.hpp"
extern "C" int mid1_compute(int seed) {{
    std::vector<int> xs = {{core_compute(seed), 1}};
    return std::accumulate(xs.begin(), xs.end(), 0);
}}
"#
            ),
        )
        .expect("write mid1.cpp");
        fs::write(
            &mid2_cpp,
            format!(
                r#"{shared_preamble}#include "core.hpp"
#include "mid2.hpp"
extern "C" int mid2_compute(int seed) {{
    std::string tag = "m2";
    return core_compute(seed) + static_cast<int>(tag.size());
}}
"#
            ),
        )
        .expect("write mid2.cpp");
        fs::write(
            &app_cpp,
            format!(
                r#"{shared_preamble}#include "mid1.hpp"
#include "mid2.hpp"
#include <cstdio>
int main() {{
    std::printf("pch=%d:%d\n", mid1_compute(10), mid2_compute(10));
    return 0;
}}
"#
            ),
        )
        .expect("write app.cpp");

        let flags = vec!["-std=c++20".to_owned(), "-O2".to_owned()];
        let manifest = CppAbiManifest {
            libs: vec![
                CppSharedLibSpec {
                    name: "core".to_owned(),
                    sources: vec![core_cpp.clone()],
                    include_dirs: vec![inc_dir.clone()],
                    dep_libs: vec![],
                    cflags: flags.clone(),
                },
                CppSharedLibSpec {
                    name: "mid1".to_owned(),
                    sources: vec![mid1_cpp],
                    include_dirs: vec![inc_dir.clone()],
                    dep_libs: vec!["core".to_owned()],
                    cflags: flags.clone(),
                },
                CppSharedLibSpec {
                    name: "mid2".to_owned(),
                    sources: vec![mid2_cpp],
                    include_dirs: vec![inc_dir.clone()],
                    dep_libs: vec!["core".to_owned()],
                    cflags: flags.clone(),
                },
            ],
            bins: vec![CppBinSpec {
                name: "app_bin".to_owned(),
                sources: vec![app_cpp],
                include_dirs: vec![inc_dir],
                dep_libs: vec!["mid1".to_owned(), "mid2".to_owned()],
                cflags: flags,
            }],
        };
        fs::write(
            &manifest_path,
            serde_json::to_vec_pretty(&manifest).expect("encode manifest"),
        )
        .expect("write manifest");

        // 1. Cold build synthesizes .cas/pch/<key>/preamble.hpp.gch and builds all 4 targets.
        let cold =
            execute_cpp_abi_manifest_file(&manifest_path, &out_dir).expect("cold PCH C++20 build");
        assert_eq!(cold.compiled_libs, 3, "{cold:?}");
        assert_eq!(cold.linked_bins, 1, "{cold:?}");
        let app_bin = cold.binary_outputs["app_bin"].clone();
        // core_compute(10) = 10 + 11 + 12 + 10 = 43 -> mid1 = 44, mid2 = 45
        assert_eq!(run_binary_stdout(&app_bin), "pch=44:45");

        // Verify .cas/pch/<key>/preamble.hpp.gch exists and record its mtime.
        let pch_root = out_dir.join(".cas").join("pch");
        assert!(pch_root.is_dir(), "expected .cas/pch directory");
        let pch_gchs: Vec<PathBuf> = fs::read_dir(&pch_root)
            .expect("read .cas/pch")
            .flatten()
            .map(|e| e.path().join("preamble.hpp.gch"))
            .filter(|p| p.is_file())
            .collect();
        assert_eq!(
            pch_gchs.len(),
            1,
            "expected exactly 1 synthesized preamble.hpp.gch, found {pch_gchs:?}"
        );
        let gch_mtime_cold = fs::metadata(&pch_gchs[0])
            .expect("stat gch")
            .modified()
            .expect("gch mtime");

        // 2. Warm no-op build reuses the .gch without rebuilding it.
        let warm =
            execute_cpp_abi_manifest_file(&manifest_path, &out_dir).expect("warm PCH C++20 build");
        assert_eq!(warm.compiled_libs, 0, "{warm:?}");
        assert_eq!(warm.linked_bins, 0, "{warm:?}");
        assert_eq!(warm.skipped_unchanged, 4, "{warm:?}");
        let gch_mtime_warm = fs::metadata(&pch_gchs[0])
            .expect("stat gch warm")
            .modified()
            .expect("gch mtime warm");
        assert_eq!(
            gch_mtime_cold, gch_mtime_warm,
            "warm run must reuse existing preamble.hpp.gch"
        );

        // 3. Private .cpp edit preserves ABI early cutoff AND reuses the PCH.
        fs::write(&core_cpp, &core_private_edit).expect("write private edit");
        let priv_edit =
            execute_cpp_abi_manifest_file(&manifest_path, &out_dir).expect("private edit build");
        assert_eq!(priv_edit.compiled_libs, 1, "{priv_edit:?}");
        assert_eq!(priv_edit.linked_bins, 0, "{priv_edit:?}");
        assert!(
            priv_edit.skipped_downstream_via_abi_cutoff >= 2,
            "{priv_edit:?}"
        );
        assert_eq!(priv_edit.abi_digests["core"], cold.abi_digests["core"]);
        // helper_sum({10,11,12}) = 133 -> mid1 = 134, mid2 = 135
        assert_eq!(run_binary_stdout(&app_bin), "pch=134:135");

        // 4. Header comment-only edit on core.hpp rebuilds 0 targets!
        fs::write(
            &core_hpp,
            "#pragma once\n// doc comment only\n/* block comment */\nextern \"C\" int core_compute(int seed);\n",
        )
        .expect("comment-only edit core.hpp");
        let comment_only =
            execute_cpp_abi_manifest_file(&manifest_path, &out_dir).expect("comment-only build");
        assert_eq!(comment_only.compiled_libs, 0, "{comment_only:?}");
        assert_eq!(comment_only.linked_bins, 0, "{comment_only:?}");

        // 5. Breaking ABI edit rebuilds downstream libs cleanly.
        fs::write(&core_cpp, &core_branch_b_abi_break).expect("write ABI break");
        let branch_b =
            execute_cpp_abi_manifest_file(&manifest_path, &out_dir).expect("ABI break build");
        assert_ne!(branch_b.abi_digests["core"], cold.abi_digests["core"]);
        assert_eq!(branch_b.compiled_libs, 3, "{branch_b:?}");
        // core_compute(10) = 60 -> mid1 = 61, mid2 = 62
        assert_eq!(run_binary_stdout(&app_bin), "pch=61:62");

        // 6. Branch ping-pong back to Branch A: 0 compiles, 0 links via .cas/!
        fs::write(&core_cpp, &core_branch_a).expect("restore branch A");
        let back_to_a =
            execute_cpp_abi_manifest_file(&manifest_path, &out_dir).expect("restore branch A");
        assert_eq!(back_to_a.compiled_libs, 0, "{back_to_a:?}");
        assert_eq!(back_to_a.linked_bins, 0, "{back_to_a:?}");
        assert_eq!(back_to_a.abi_digests, cold.abi_digests);
        assert_eq!(run_binary_stdout(&app_bin), "pch=44:45");
    }
}
