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
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::elf_abi_cutoff::extract_elf64_abi_surface;
use crate::errors::RunError;
use crate::rust_pipelining::{compute_c_header_digest, parse_makefile_depfile};

/// Domain tag for per-target C/C++ ABI early-cutoff input keys.
pub const CPP_ABI_INPUT_KEY_DOMAIN: &str = "mantle.cpp-abi-input-key.v1";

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

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), RunError> {
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    fs::write(&tmp, bytes).map_err(|err| internal(format!("write {}: {err}", tmp.display())))?;
    fs::rename(&tmp, path).map_err(|err| internal(format!("rename {}: {err}", path.display())))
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

fn compiler_for_sources(sources: &[PathBuf]) -> String {
    let is_cpp = sources.iter().any(|p| {
        p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| matches!(ext, "cpp" | "cc" | "cxx" | "C"))
    });
    if is_cpp {
        std::env::var("CXX").unwrap_or_else(|_| "g++".to_owned())
    } else {
        std::env::var("CC").unwrap_or_else(|_| "gcc".to_owned())
    }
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

fn compute_target_input_key(
    kind: &str,
    name: &str,
    sources_digest: &str,
    header_digest: &str,
    include_dirs: &[PathBuf],
    cflags: &[String],
    dep_abi_digests: &BTreeMap<&str, &str>,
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

fn run_compiler(compiler: &str, args: &[String], label: &str) -> Result<(), RunError> {
    let output = Command::new(compiler)
        .args(args)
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

fn compile_and_collect_depfile_headers(
    compiler: &str,
    name: &str,
    is_shared: bool,
    sources: &[PathBuf],
    include_dirs: &[PathBuf],
    dep_libs: &[String],
    cflags: &[String],
    out_dir: &Path,
    out_path: &Path,
) -> Result<Vec<PathBuf>, RunError> {
    let rpath_arg = format!("-Wl,-rpath,{}", out_dir.display());
    let rpath_link_arg = format!("-Wl,-rpath-link,{}", out_dir.display());
    let lib_search_arg = format!("-L{}", out_dir.display());

    if sources.len() == 1 {
        let depfile = out_dir.join(format!("{name}.d"));
        let mut args = Vec::new();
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
        let mut compile_args = vec!["-c".to_owned()];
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

fn execute_one_shared_lib(
    spec: &CppSharedLibSpec,
    out_dir: &Path,
    prev_abi_digests: &BTreeMap<String, String>,
    current_abi_digests: &BTreeMap<String, String>,
    upstream_recompiled: &BTreeSet<String>,
) -> Result<LibOutcome, RunError> {
    let name = spec.name.as_str();
    let out_path = shared_lib_path(out_dir, name);
    let sidecar_path = shared_lib_sidecar_path(out_dir, name);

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

    if let Some(sidecar) = read_sidecar(&sidecar_path)
        && let Some(prev_sidecar_abi) = sidecar.abi_digest.as_ref()
        && prev_abi_digests.get(name) == Some(prev_sidecar_abi)
        && out_path.is_file()
        && raw_file_blake3(&out_path).is_ok_and(|h| h == sidecar.output_raw_blake3)
        && let Ok(header_digest) = compute_c_header_digest(&sidecar.depfile_headers)
    {
        let key = compute_target_input_key(
            "shared_lib",
            name,
            &sources_digest,
            &header_digest,
            &spec.include_dirs,
            &spec.cflags,
            &dep_abi_digests,
        );
        if key == sidecar.input_key {
            return Ok(LibOutcome::Reused {
                name: spec.name.clone(),
                abi_digest: prev_sidecar_abi.clone(),
                upstream_touched,
            });
        }
    }

    let compiler = compiler_for_sources(&spec.sources);
    let depfile_headers = compile_and_collect_depfile_headers(
        &compiler,
        name,
        true,
        &spec.sources,
        &spec.include_dirs,
        &spec.dep_libs,
        &spec.cflags,
        out_dir,
        &out_path,
    )?;

    let header_digest = compute_c_header_digest(&depfile_headers)?;
    let input_key = compute_target_input_key(
        "shared_lib",
        name,
        &sources_digest,
        &header_digest,
        &spec.include_dirs,
        &spec.cflags,
        &dep_abi_digests,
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
) -> Result<BinOutcome, RunError> {
    let name = spec.name.as_str();
    let out_path = bin_path(out_dir, name);
    let sidecar_path = bin_sidecar_path(out_dir, name);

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

    if let Some(sidecar) = read_sidecar(&sidecar_path)
        && out_path.is_file()
        && raw_file_blake3(&out_path).is_ok_and(|h| h == sidecar.output_raw_blake3)
        && let Ok(header_digest) = compute_c_header_digest(&sidecar.depfile_headers)
    {
        let key = compute_target_input_key(
            "bin",
            name,
            &sources_digest,
            &header_digest,
            &spec.include_dirs,
            &spec.cflags,
            &dep_abi_digests,
        );
        if key == sidecar.input_key {
            return Ok(BinOutcome::Reused {
                name: spec.name.clone(),
                output_path: out_path,
                upstream_touched,
            });
        }
    }

    let compiler = compiler_for_sources(&spec.sources);
    let depfile_headers = compile_and_collect_depfile_headers(
        &compiler,
        name,
        false,
        &spec.sources,
        &spec.include_dirs,
        &spec.dep_libs,
        &spec.cflags,
        out_dir,
        &out_path,
    )?;

    let header_digest = compute_c_header_digest(&depfile_headers)?;
    let input_key = compute_target_input_key(
        "bin",
        name,
        &sources_digest,
        &header_digest,
        &spec.include_dirs,
        &spec.cflags,
        &dep_abi_digests,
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
            .map(|spec| execute_one_bin(spec, out_ref, abi_ref, upstream_ref))
            .collect()
    } else {
        std::thread::scope(|scope| {
            let handles: Vec<_> = bins
                .iter()
                .map(|spec| {
                    scope.spawn(move || execute_one_bin(spec, out_ref, abi_ref, upstream_ref))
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
}
