//! Imperative shell for `mantle rust-cache build-script-pe {capture,replay,verify}`.
//!
//! Executes or replays Rust `build.rs` scripts with content-addressed `OUT_DIR`
//! storage and fail-closed platform/file/env drift invalidation powered by
//! `crunch_rust_cache_core::build_script_pe`.

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use crunch_rust_cache_core::build_script_pe::BuildScriptPeWitness;
use crunch_rust_cache_core::build_script_pe::BuildScriptPlatformIdentity;
use crunch_rust_cache_core::build_script_pe::BuildScriptWitnessInput;
use crunch_rust_cache_core::build_script_pe::CargoDirective;
use crunch_rust_cache_core::build_script_pe::FreezeBuildScriptInput;
use crunch_rust_cache_core::build_script_pe::FrozenBuildScriptEntry;
use crunch_rust_cache_core::build_script_pe::MAX_BUILD_SCRIPT_OUT_DIR_FILES;
use crunch_rust_cache_core::build_script_pe::OutDirArtifact;
use crunch_rust_cache_core::build_script_pe::ReplayDecision;
use crunch_rust_cache_core::build_script_pe::check_replay_validity;
use crunch_rust_cache_core::build_script_pe::compute_out_dir_tree_blake3;
use crunch_rust_cache_core::build_script_pe::parse_cargo_directives;
use crunch_rust_cache_core::build_script_pe::seal_build_script_witness;
use crunch_rust_cache_core::build_script_pe::seal_frozen_build_script;
use crunch_rust_cache_core::build_script_pe::validate_relative_artifact_path;
use crunch_rust_cache_core::cas_http::CasObjectId;

use crate::errors::RunError;

const MAX_DIR_DEPTH: u32 = 64;
const MAX_TOOLCHAIN_CACHE_ENTRIES: usize = 256;

#[derive(serde::Deserialize, serde::Serialize)]
struct CachedToolDigest {
    size_bytes: u64,
    mtime_nanos: u128,
    digest_blake3: String,
}

fn stat_key(path: &Path) -> Option<(u64, u128)> {
    let meta = fs::metadata(path).ok()?;
    let mtime = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_nanos();
    Some((meta.len(), mtime))
}

fn blake3_tool_cached(path: &Path, cas_dir: &Path) -> Result<String, RunError> {
    assert!(!path.as_os_str().is_empty(), "tool path must not be empty");
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let key = canonical.to_string_lossy().into_owned();
    let cache_path = cas_dir.join("toolchain-digests.json");
    let mut cache: BTreeMap<String, CachedToolDigest> =
        fs::read(&cache_path).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default();

    if let Some((size_bytes, mtime_nanos)) = stat_key(&canonical)
        && let Some(hit) = cache.get(&key)
        && hit.size_bytes == size_bytes
        && hit.mtime_nanos == mtime_nanos
        && hit.digest_blake3.len() == 64
    {
        return Ok(hit.digest_blake3.clone());
    }

    let digest = blake3_file_hex(&canonical)?;
    if let Some((size_bytes, mtime_nanos)) = stat_key(&canonical) {
        if cache.len() >= MAX_TOOLCHAIN_CACHE_ENTRIES {
            cache.clear();
        }
        cache.insert(key, CachedToolDigest {
            size_bytes,
            mtime_nanos,
            digest_blake3: digest.clone(),
        });
        if let Some(parent) = cache_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(encoded) = serde_json::to_vec(&cache) {
            let tmp = cache_path.with_file_name(format!(".toolchain-digests.tmp.{}", std::process::id()));
            if fs::write(&tmp, encoded).is_ok() {
                let _ = fs::rename(&tmp, &cache_path);
            }
        }
    }
    assert_eq!(digest.len(), 64);
    Ok(digest)
}

/// Request for `mantle rust-cache build-script-pe capture`.
pub(crate) struct BuildScriptCaptureRequest<'a> {
    pub(crate) crate_name: &'a str,
    pub(crate) crate_version: &'a str,
    pub(crate) manifest_dir: &'a Path,
    pub(crate) build_script_bin: &'a Path,
    pub(crate) target_triple: &'a str,
    pub(crate) host_triple: &'a str,
    pub(crate) profile: &'a str,
    pub(crate) opt_level: &'a str,
    pub(crate) features: &'a [String],
    pub(crate) out_dir: &'a Path,
    pub(crate) cas_dir: &'a Path,
    pub(crate) entry_out: &'a Path,
    pub(crate) peers_path: Option<&'a Path>,
    pub(crate) peer_host: Option<&'a str>,
    pub(crate) is_json: bool,
}

/// Request for `mantle rust-cache build-script-pe replay`.
pub(crate) struct BuildScriptReplayRequest<'a> {
    pub(crate) entry_path: &'a Path,
    pub(crate) manifest_dir: &'a Path,
    pub(crate) out_dir: &'a Path,
    pub(crate) cas_dir: &'a Path,
    pub(crate) peers_path: Option<&'a Path>,
    pub(crate) peer_host: Option<&'a str>,
    pub(crate) emit_stdout: bool,
    pub(crate) is_json: bool,
}

/// Request for `mantle rust-cache build-script-pe verify`.
pub(crate) struct BuildScriptVerifyRequest<'a> {
    pub(crate) crate_name: &'a str,
    pub(crate) crate_version: &'a str,
    pub(crate) manifest_dir: &'a Path,
    pub(crate) build_script_bin: &'a Path,
    pub(crate) target_triple: &'a str,
    pub(crate) host_triple: &'a str,
    pub(crate) profile: &'a str,
    pub(crate) opt_level: &'a str,
    pub(crate) features: &'a [String],
    pub(crate) cas_dir: &'a Path,
    pub(crate) witness_out: Option<&'a Path>,
    pub(crate) is_json: bool,
}

fn blake3_file_hex(path: &Path) -> Result<String, RunError> {
    assert!(!path.as_os_str().is_empty(), "file path must not be empty");
    let bytes =
        fs::read(path).map_err(|err| RunError::Internal(format!("build-script-pe: read {}: {err}", path.display())))?;
    let digest = String::from(blake3::hash(&bytes).to_hex().as_str());
    assert_eq!(digest.len(), 64);
    Ok(digest)
}

fn find_program_in_path(program: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(program);
        if candidate.is_file() {
            return Some(fs::canonicalize(&candidate).unwrap_or(candidate));
        }
    }
    None
}

fn hash_optional_tool(program: &str, cas_dir: &Path) -> Option<String> {
    let resolved = find_program_in_path(program)?;
    blake3_tool_cached(&resolved, cas_dir).ok()
}

struct PlatformSpec<'a> {
    crate_name: &'a str,
    crate_version: &'a str,
    manifest_dir: &'a Path,
    cas_dir: &'a Path,
    target_triple: &'a str,
    host_triple: &'a str,
    profile: &'a str,
    opt_level: &'a str,
    features: &'a [String],
}

fn build_platform_identity(spec: &PlatformSpec<'_>) -> Result<BuildScriptPlatformIdentity, RunError> {
    assert!(!spec.crate_name.is_empty(), "crate_name must not be empty");
    assert!(!spec.target_triple.is_empty(), "target_triple must not be empty");

    let rustc_bin = env::var_os("RUSTC")
        .map(PathBuf::from)
        .or_else(|| find_program_in_path("rustc"))
        .ok_or_else(|| RunError::Build(String::from("build-script-pe: rustc not found in PATH")))?;
    let rustc_digest_blake3 = blake3_tool_cached(&rustc_bin, spec.cas_dir)?;
    let cc_digest_blake3 = env::var_os("CC")
        .map(PathBuf::from)
        .and_then(|p| blake3_tool_cached(&p, spec.cas_dir).ok())
        .or_else(|| hash_optional_tool("cc", spec.cas_dir));
    let pkg_config_digest_blake3 = hash_optional_tool("pkg-config", spec.cas_dir);

    let build_rs_path = spec.manifest_dir.join("build.rs");
    let cargo_toml_path = spec.manifest_dir.join("Cargo.toml");
    let build_rs_source_blake3 = blake3_file_hex(&build_rs_path)?;
    let cargo_toml_blake3 = blake3_file_hex(&cargo_toml_path)?;

    let mut env_inputs = BTreeMap::new();
    for key in ["PKG_CONFIG_PATH", "CFLAGS", "CPPFLAGS", "LDFLAGS", "OPENSSL_DIR"] {
        if let Ok(val) = env::var(key) {
            env_inputs.insert(String::from(key), val);
        }
    }

    let mut sorted_features = spec.features.to_vec();
    sorted_features.sort();
    sorted_features.dedup();

    Ok(BuildScriptPlatformIdentity {
        crate_name: String::from(spec.crate_name),
        crate_version: String::from(spec.crate_version),
        target_triple: String::from(spec.target_triple),
        host_triple: String::from(spec.host_triple),
        profile: String::from(spec.profile),
        opt_level: String::from(spec.opt_level),
        rustc_digest_blake3,
        cc_digest_blake3,
        pkg_config_digest_blake3,
        build_rs_source_blake3,
        cargo_toml_blake3,
        features: sorted_features,
        env_inputs,
        sys_lib_digests: BTreeMap::new(),
    })
}

fn cas_object_path(cas_dir: &Path, digest_blake3: &str) -> PathBuf {
    assert_eq!(digest_blake3.len(), 64, "digest must be 64-char BLAKE3 hex");
    cas_dir.join("objects").join(&digest_blake3[..2]).join(digest_blake3)
}

fn store_out_dir_to_cas(
    root: &Path,
    current: &Path,
    cas_dir: &Path,
    depth: u32,
    artifacts: &mut Vec<OutDirArtifact>,
) -> Result<(), RunError> {
    assert!(depth <= MAX_DIR_DEPTH, "OUT_DIR recursion exceeded MAX_DIR_DEPTH");
    if depth >= MAX_DIR_DEPTH {
        return Err(RunError::Build(String::from("build-script-pe: out-dir depth exceeded")));
    }
    let read_dir = fs::read_dir(current)
        .map_err(|err| RunError::Internal(format!("build-script-pe: read_dir {}: {err}", current.display())))?;
    let mut paths = Vec::new();
    for item in read_dir {
        let entry = item.map_err(|err| RunError::Internal(format!("build-script-pe: dir entry: {err}")))?;
        paths.push(entry.path());
    }
    paths.sort();
    for path in paths {
        let meta = fs::symlink_metadata(&path)
            .map_err(|err| RunError::Internal(format!("build-script-pe: stat {}: {err}", path.display())))?;
        if meta.is_dir() {
            store_out_dir_to_cas(root, &path, cas_dir, depth.saturating_add(1), artifacts)?;
        } else if meta.is_file() {
            if artifacts.len() >= MAX_BUILD_SCRIPT_OUT_DIR_FILES {
                return Err(RunError::Build(String::from("build-script-pe: OUT_DIR file limit exceeded")));
            }
            let bytes = fs::read(&path)
                .map_err(|err| RunError::Internal(format!("build-script-pe: read {}: {err}", path.display())))?;
            let digest_blake3 = String::from(blake3::hash(&bytes).to_hex().as_str());
            let obj_path = cas_object_path(cas_dir, &digest_blake3);
            if let Some(parent) = obj_path.parent() {
                fs::create_dir_all(parent)
                    .map_err(|err| RunError::Internal(format!("build-script-pe: create cas dir: {err}")))?;
            }
            if !obj_path.exists() {
                fs::write(&obj_path, &bytes)
                    .map_err(|err| RunError::Internal(format!("build-script-pe: write cas obj: {err}")))?;
            }
            let rel = path
                .strip_prefix(root)
                .map_err(|err| RunError::Internal(format!("build-script-pe: strip prefix: {err}")))?;
            let rel_str = rel
                .to_str()
                .ok_or_else(|| RunError::Build(String::from("build-script-pe: non-utf8 OUT_DIR path")))?;
            #[cfg(unix)]
            let is_executable = {
                use std::os::unix::fs::PermissionsExt;
                (meta.permissions().mode() & 0o111) != 0
            };
            #[cfg(not(unix))]
            let is_executable = false;
            artifacts.push(OutDirArtifact {
                relative_path: String::from(rel_str),
                digest_blake3,
                size_bytes: meta.len(),
                is_executable,
            });
        }
    }
    Ok(())
}

struct WatchedState {
    files: BTreeMap<String, String>,
    env_values: BTreeMap<String, Option<String>>,
}

fn collect_watched_state(manifest_dir: &Path, directives: &[CargoDirective]) -> Result<WatchedState, RunError> {
    assert!(!manifest_dir.as_os_str().is_empty(), "manifest_dir must not be empty");
    let mut files = BTreeMap::new();
    let mut env_values = BTreeMap::new();
    for directive in directives {
        match directive {
            CargoDirective::RerunIfChanged { path } => {
                let candidate = if Path::new(path).is_absolute() {
                    PathBuf::from(path)
                } else {
                    manifest_dir.join(path)
                };
                if candidate.is_file() {
                    let digest = blake3_file_hex(&candidate)?;
                    files.insert(path.clone(), digest);
                }
            }
            CargoDirective::RerunIfEnvChanged { var_name } => {
                env_values.insert(var_name.clone(), env::var(var_name).ok());
            }
            _ => {}
        }
    }
    assert!(files.len() <= directives.len());
    Ok(WatchedState { files, env_values })
}

fn apply_target_cfg_env(cmd: &mut Command, target_triple: &str) {
    assert!(!target_triple.is_empty(), "target_triple must not be empty");
    let arch = target_triple.split('-').next().unwrap_or("x86_64");
    let target_os = if target_triple.contains("darwin") {
        "macos"
    } else if target_triple.contains("windows") {
        "windows"
    } else {
        "linux"
    };
    let target_env = if target_triple.contains("musl") {
        "musl"
    } else if target_triple.contains("gnu") {
        "gnu"
    } else if target_triple.contains("msvc") {
        "msvc"
    } else {
        ""
    };
    let target_family = if target_os == "windows" { "windows" } else { "unix" };
    let pointer_width = if arch.contains("64") { "64" } else { "32" };
    cmd.env("CARGO_CFG_TARGET_ARCH", arch)
        .env("CARGO_CFG_TARGET_OS", target_os)
        .env("CARGO_CFG_TARGET_ENV", target_env)
        .env("CARGO_CFG_TARGET_FAMILY", target_family)
        .env("CARGO_CFG_TARGET_POINTER_WIDTH", pointer_width)
        .env("CARGO_CFG_TARGET_ENDIAN", "little");
    if target_family == "unix" {
        cmd.env("CARGO_CFG_UNIX", "");
    } else {
        cmd.env("CARGO_CFG_WINDOWS", "");
    }
    assert!(!arch.is_empty());
}

fn execute_build_script(
    build_script_bin: &Path,
    manifest_dir: &Path,
    out_dir: &Path,
    platform: &BuildScriptPlatformIdentity,
) -> Result<(String, u64), RunError> {
    assert!(!build_script_bin.as_os_str().is_empty(), "build_script_bin must not be empty");
    fs::create_dir_all(out_dir).map_err(|err| RunError::Internal(format!("build-script-pe: create OUT_DIR: {err}")))?;

    let mut cmd = Command::new(build_script_bin);
    cmd.current_dir(manifest_dir)
        .env("CARGO_MANIFEST_DIR", manifest_dir)
        .env("CARGO_PKG_NAME", &platform.crate_name)
        .env("CARGO_PKG_VERSION", &platform.crate_version)
        .env("OUT_DIR", out_dir)
        .env("TARGET", &platform.target_triple)
        .env("HOST", &platform.host_triple)
        .env("PROFILE", &platform.profile)
        .env("OPT_LEVEL", &platform.opt_level)
        .env("DEBUG", if platform.profile == "release" { "false" } else { "true" })
        .env("NUM_JOBS", "4");
    apply_target_cfg_env(&mut cmd, &platform.target_triple);
    for feature in &platform.features {
        let env_key = format!("CARGO_FEATURE_{}", feature.to_ascii_uppercase().replace('-', "_"));
        cmd.env(env_key, "1");
    }

    let started = Instant::now();
    let output = cmd
        .output()
        .map_err(|err| RunError::Build(format!("build-script-pe: exec {}: {err}", build_script_bin.display())))?;
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(RunError::Build(format!("build-script-pe: build script failed ({}): {stderr}", output.status)));
    }
    let stdout = String::from_utf8(output.stdout)
        .map_err(|err| RunError::Build(format!("build-script-pe: non-utf8 stdout: {err}")))?;
    Ok((stdout, elapsed_ms))
}

fn capture_entry(
    platform: BuildScriptPlatformIdentity,
    manifest_dir: &Path,
    build_script_bin: &Path,
    out_dir: &Path,
    cas_dir: &Path,
) -> Result<FrozenBuildScriptEntry, RunError> {
    assert!(!manifest_dir.as_os_str().is_empty(), "manifest_dir must not be empty");
    let (raw_stdout, capture_wall_ms) = execute_build_script(build_script_bin, manifest_dir, out_dir, &platform)?;
    let directives = parse_cargo_directives(&raw_stdout)
        .map_err(|err| RunError::Build(format!("build-script-pe: parse directives: {err}")))?;
    let watched = collect_watched_state(manifest_dir, &directives)?;
    let mut out_dir_artifacts = Vec::new();
    store_out_dir_to_cas(out_dir, out_dir, cas_dir, 0, &mut out_dir_artifacts)?;

    let cc_eliminated = u32::try_from(
        out_dir_artifacts
            .iter()
            .filter(|a| a.relative_path.ends_with(".o") || a.relative_path.ends_with(".a"))
            .count(),
    )
    .unwrap_or(0);
    let pkg_cfg_eliminated =
        u32::try_from(directives.iter().filter(|d| matches!(d, CargoDirective::RustcLinkLib { .. })).count())
            .unwrap_or(0);

    let entry = seal_frozen_build_script(FreezeBuildScriptInput {
        platform,
        raw_stdout,
        out_dir_artifacts,
        watched_file_digests: watched.files,
        watched_env_values: watched.env_values,
        capture_wall_ms,
        cc_invocations_eliminated: cc_eliminated,
        pkg_config_invocations_eliminated: pkg_cfg_eliminated,
    })
    .map_err(|err| RunError::Build(format!("build-script-pe: seal entry: {err}")))?;
    assert_eq!(entry.entry_digest_blake3.len(), 64);
    Ok(entry)
}

fn replicate_out_dir_to_iroh(
    peers_path: &Path,
    peer_host: &str,
    cas_dir: &Path,
    artifacts: &[OutDirArtifact],
) -> Result<(usize, Option<String>), RunError> {
    assert!(!peer_host.is_empty(), "peer_host must not be empty");
    assert!(artifacts.len() <= MAX_BUILD_SCRIPT_OUT_DIR_FILES, "artifact count exceeds bound");
    if artifacts.is_empty() {
        return Ok((0, None));
    }
    let session = crate::rust_cache_cas_cmd::RankedCasSession::open(peers_path, peer_host, Some("rust-cache"))?;
    let mut pushed_count = 0usize;
    let mut target_peer: Option<String> = None;
    for artifact in artifacts {
        let cas_path = cas_object_path(cas_dir, &artifact.digest_blake3);
        let bytes = fs::read(&cas_path)
            .map_err(|err| RunError::Internal(format!("build-script-pe: read cas {}: {err}", cas_path.display())))?;
        let object_id = CasObjectId::parse(&artifact.digest_blake3)
            .map_err(|err| RunError::Build(format!("build-script-pe: invalid digest: {err}")))?;
        let peer = session.push_object(&object_id, &bytes)?;
        target_peer = Some(peer);
        pushed_count = pushed_count.saturating_add(1);
    }
    Ok((pushed_count, target_peer))
}

fn load_or_fetch_cas_artifact(
    cas_dir: &Path,
    digest_blake3: &str,
    remote_cfg: Option<(&Path, &str)>,
    session_slot: &mut Option<crate::rust_cache_cas_cmd::RankedCasSession>,
) -> Result<(Vec<u8>, Option<String>), RunError> {
    assert_eq!(digest_blake3.len(), 64, "digest must be 64-char BLAKE3 hex");
    let cas_path = cas_object_path(cas_dir, digest_blake3);
    let (bytes, fetched_peer) = if cas_path.is_file() {
        let local_bytes = fs::read(&cas_path).map_err(|err| {
            RunError::Build(format!("build-script-pe: read local CAS object {}: {err}", cas_path.display()))
        })?;
        (local_bytes, None)
    } else if let Some((peers_path, peer_host)) = remote_cfg {
        if session_slot.is_none() {
            *session_slot =
                Some(crate::rust_cache_cas_cmd::RankedCasSession::open(peers_path, peer_host, Some("rust-cache"))?);
        }
        let object_id = CasObjectId::parse(digest_blake3)
            .map_err(|err| RunError::Build(format!("build-script-pe: invalid digest: {err}")))?;
        let session = session_slot
            .as_ref()
            .ok_or_else(|| RunError::Internal(String::from("build-script-pe: missing CAS session")))?;
        let (peer, remote_bytes) = session.fetch_object(&object_id)?;
        let actual_b3 = String::from(blake3::hash(&remote_bytes).to_hex().as_str());
        if actual_b3 != digest_blake3 {
            return Err(RunError::Build(String::from("build-script-pe: remote-cas-object-blake3-mismatch")));
        }
        if let Some(parent) = cas_path.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| RunError::Internal(format!("build-script-pe: create cas dir: {err}")))?;
        }
        let tmp_cas = cas_path.with_file_name(format!(".{digest_blake3}.tmp.{}", std::process::id()));
        fs::write(&tmp_cas, &remote_bytes)
            .map_err(|err| RunError::Internal(format!("build-script-pe: write fetched cas obj: {err}")))?;
        fs::rename(&tmp_cas, &cas_path)
            .map_err(|err| RunError::Internal(format!("build-script-pe: rename fetched cas obj: {err}")))?;
        (remote_bytes, Some(peer))
    } else {
        return Err(RunError::Build(format!("build-script-pe: missing CAS object {}", cas_path.display())));
    };

    let actual_b3 = String::from(blake3::hash(&bytes).to_hex().as_str());
    if actual_b3 != digest_blake3 {
        return Err(RunError::Build(String::from("build-script-pe: cas-object-blake3-mismatch")));
    }
    assert_eq!(actual_b3.len(), 64);
    Ok((bytes, fetched_peer))
}

struct ReplayOutcome {
    decision: ReplayDecision,
    replay_wall_ms: u64,
    replayed_stdout_b3: String,
    replayed_out_dir_b3: String,
    remote_fetches: usize,
    remote_peer: Option<String>,
}

fn write_materialized_artifact(out_dir: &Path, artifact: &OutDirArtifact, bytes: &[u8]) -> Result<(), RunError> {
    assert!(!artifact.relative_path.is_empty(), "artifact path must not be empty");
    validate_relative_artifact_path(&artifact.relative_path)
        .map_err(|err| RunError::Build(format!("build-script-pe: unsafe artifact path: {err}")))?;
    let dest = out_dir.join(&artifact.relative_path);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| RunError::Internal(format!("build-script-pe: create parent: {err}")))?;
    }
    fs::write(&dest, bytes)
        .map_err(|err| RunError::Internal(format!("build-script-pe: write {}: {err}", dest.display())))?;
    #[cfg(unix)]
    if artifact.is_executable {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dest, fs::Permissions::from_mode(0o755));
    }
    assert!(dest.is_file());
    Ok(())
}

fn replay_entry_to_out_dir(
    entry: &FrozenBuildScriptEntry,
    manifest_dir: &Path,
    out_dir: &Path,
    cas_dir: &Path,
    remote_cfg: Option<(&Path, &str)>,
) -> Result<ReplayOutcome, RunError> {
    assert!(!entry.entry_digest_blake3.is_empty(), "entry digest must not be empty");
    let started = Instant::now();
    let current_platform = build_platform_identity(&PlatformSpec {
        crate_name: &entry.platform.crate_name,
        crate_version: &entry.platform.crate_version,
        manifest_dir,
        cas_dir,
        target_triple: &entry.platform.target_triple,
        host_triple: &entry.platform.host_triple,
        profile: &entry.platform.profile,
        opt_level: &entry.platform.opt_level,
        features: &entry.platform.features,
    })?;
    let watched = collect_watched_state(manifest_dir, &entry.directives)?;
    let decision = check_replay_validity(entry, &current_platform, &watched.files, &watched.env_values)
        .map_err(|err| RunError::Build(format!("build-script-pe: validity error: {err}")))?;
    if !matches!(decision, ReplayDecision::Hit { .. }) {
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        return Ok(ReplayOutcome {
            decision,
            replay_wall_ms: elapsed_ms,
            replayed_stdout_b3: String::new(),
            replayed_out_dir_b3: String::new(),
            remote_fetches: 0,
            remote_peer: None,
        });
    }

    fs::create_dir_all(out_dir)
        .map_err(|err| RunError::Internal(format!("build-script-pe: create replay OUT_DIR: {err}")))?;
    let mut materialized = Vec::with_capacity(entry.out_dir_artifacts.len());
    let mut remote_session = None;
    let mut remote_fetches = 0usize;
    let mut remote_peer = None;
    for artifact in &entry.out_dir_artifacts {
        let (bytes, fetched_peer) =
            load_or_fetch_cas_artifact(cas_dir, &artifact.digest_blake3, remote_cfg, &mut remote_session)?;
        if let Some(peer) = fetched_peer {
            remote_fetches = remote_fetches.saturating_add(1);
            remote_peer = Some(peer);
        }
        write_materialized_artifact(out_dir, artifact, &bytes)?;
        materialized.push(artifact.clone());
    }
    let replayed_out_dir_b3 = compute_out_dir_tree_blake3(&materialized)
        .map_err(|err| RunError::Build(format!("build-script-pe: hash replayed OUT_DIR: {err}")))?;
    let replayed_stdout_b3 = String::from(blake3::hash(entry.raw_stdout.as_bytes()).to_hex().as_str());
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    assert_eq!(materialized.len(), entry.out_dir_artifacts.len());
    Ok(ReplayOutcome {
        decision,
        replay_wall_ms: elapsed_ms,
        replayed_stdout_b3,
        replayed_out_dir_b3,
        remote_fetches,
        remote_peer,
    })
}

/// Execute `mantle rust-cache build-script-pe capture`.
pub(crate) fn run_build_script_capture(request: BuildScriptCaptureRequest<'_>) -> Result<(), RunError> {
    assert!(!request.crate_name.is_empty(), "crate_name must not be empty");
    let platform = build_platform_identity(&PlatformSpec {
        crate_name: request.crate_name,
        crate_version: request.crate_version,
        manifest_dir: request.manifest_dir,
        cas_dir: request.cas_dir,
        target_triple: request.target_triple,
        host_triple: request.host_triple,
        profile: request.profile,
        opt_level: request.opt_level,
        features: request.features,
    })?;
    let entry =
        capture_entry(platform, request.manifest_dir, request.build_script_bin, request.out_dir, request.cas_dir)?;
    let (replicated_count, replicated_peer) = match (request.peers_path, request.peer_host) {
        (Some(peers_path), Some(peer_host)) => {
            replicate_out_dir_to_iroh(peers_path, peer_host, request.cas_dir, &entry.out_dir_artifacts)?
        }
        (None, None) => (0, None),
        _ => {
            return Err(RunError::Build(String::from(
                "build-script-pe: --peers and --peer-host must be provided together",
            )));
        }
    };
    if let Some(parent) = request.entry_out.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)
            .map_err(|err| RunError::Internal(format!("build-script-pe: create entry parent: {err}")))?;
    }
    let encoded = serde_json::to_string_pretty(&entry)
        .map_err(|err| RunError::Internal(format!("build-script-pe: encode entry: {err}")))?;
    fs::write(request.entry_out, format!("{encoded}\n"))
        .map_err(|err| RunError::Internal(format!("build-script-pe: write entry: {err}")))?;
    if request.is_json {
        let compact = serde_json::to_string(&entry)
            .map_err(|err| RunError::Internal(format!("build-script-pe: encode json: {err}")))?;
        println!("{compact}");
    } else if let Some(peer) = replicated_peer {
        println!(
            "captured build.rs for {} (platform_key={}, directives={}, out_dir_files={}, capture_wall_ms={}, iroh_replicated={} -> {})",
            entry.platform.crate_name,
            &entry.platform_key_blake3[..12],
            entry.directives.len(),
            entry.out_dir_artifacts.len(),
            entry.capture_wall_ms,
            replicated_count,
            peer
        );
    } else {
        println!(
            "captured build.rs for {} (platform_key={}, directives={}, out_dir_files={}, capture_wall_ms={})",
            entry.platform.crate_name,
            &entry.platform_key_blake3[..12],
            entry.directives.len(),
            entry.out_dir_artifacts.len(),
            entry.capture_wall_ms
        );
    }
    assert_eq!(entry.entry_digest_blake3.len(), 64);
    Ok(())
}

/// Execute `mantle rust-cache build-script-pe replay`.
pub(crate) fn run_build_script_replay(request: BuildScriptReplayRequest<'_>) -> Result<(), RunError> {
    assert!(!request.entry_path.as_os_str().is_empty(), "entry path must not be empty");
    let raw = fs::read(request.entry_path)
        .map_err(|err| RunError::Build(format!("build-script-pe: read {}: {err}", request.entry_path.display())))?;
    let entry: FrozenBuildScriptEntry = serde_json::from_slice(&raw)
        .map_err(|err| RunError::Build(format!("build-script-pe: invalid entry JSON: {err}")))?;
    let remote_cfg = match (request.peers_path, request.peer_host) {
        (Some(peers_path), Some(peer_host)) => Some((peers_path, peer_host)),
        (None, None) => None,
        _ => {
            return Err(RunError::Build(String::from(
                "build-script-pe: --peers and --peer-host must be provided together",
            )));
        }
    };
    let outcome = replay_entry_to_out_dir(&entry, request.manifest_dir, request.out_dir, request.cas_dir, remote_cfg)?;
    assert_eq!(entry.entry_digest_blake3.len(), 64);
    match &outcome.decision {
        ReplayDecision::Hit { .. } => {
            if request.emit_stdout {
                print!("{}", entry.raw_stdout);
            } else if request.is_json {
                let summary = serde_json::json!({
                    "decision": "hit",
                    "crate_name": entry.platform.crate_name,
                    "platform_key_blake3": entry.platform_key_blake3,
                    "entry_digest_blake3": entry.entry_digest_blake3,
                    "stdout_blake3": entry.stdout_blake3,
                    "out_dir_tree_blake3": entry.out_dir_tree_blake3,
                    "out_dir_files": entry.out_dir_artifacts.len(),
                    "replay_wall_ms": outcome.replay_wall_ms,
                    "remote_iroh_fetches": outcome.remote_fetches,
                    "remote_iroh_peer": outcome.remote_peer,
                });
                println!("{summary}");
            } else if let Some(peer) = &outcome.remote_peer {
                println!(
                    "HIT build-script-pe {}: materialized {} files in {}ms (iroh read-through fetched {} blobs from {})",
                    entry.platform.crate_name,
                    entry.out_dir_artifacts.len(),
                    outcome.replay_wall_ms,
                    outcome.remote_fetches,
                    peer
                );
            } else {
                println!(
                    "HIT build-script-pe {}: materialized {} files in {}ms",
                    entry.platform.crate_name,
                    entry.out_dir_artifacts.len(),
                    outcome.replay_wall_ms
                );
            }
            Ok(())
        }
        ReplayDecision::Miss { reasons } => Err(RunError::Build(format!("build-script-pe-miss:{}", reasons.join(",")))),
    }
}

fn emit_build_script_witness(
    witness: &BuildScriptPeWitness,
    witness_out: Option<&Path>,
    is_json: bool,
) -> Result<(), RunError> {
    assert!(!witness.witness_digest_blake3.is_empty(), "witness digest must not be empty");
    if let Some(out_path) = witness_out {
        if let Some(parent) = out_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)
                .map_err(|err| RunError::Internal(format!("build-script-pe: create witness dir: {err}")))?;
        }
        let encoded = serde_json::to_string_pretty(witness)
            .map_err(|err| RunError::Internal(format!("build-script-pe: encode witness: {err}")))?;
        fs::write(out_path, format!("{encoded}\n"))
            .map_err(|err| RunError::Internal(format!("build-script-pe: write witness: {err}")))?;
    }
    if is_json {
        let compact = serde_json::to_string(witness)
            .map_err(|err| RunError::Internal(format!("build-script-pe: encode json: {err}")))?;
        println!("{compact}");
    } else {
        let whole = witness.speedup_permille / 1_000;
        let frac = (witness.speedup_permille % 1_000) / 10;
        println!(
            "BIT-IDENTICAL build-script-pe witness {}: {} {}ms -> {}ms ({}.{:02}x) out_dir_files={} stdout_b3={} out_dir_b3={}",
            &witness.witness_digest_blake3[..12],
            witness.crate_name,
            witness.capture_wall_ms,
            witness.replay_wall_ms,
            whole,
            frac,
            witness.out_dir_file_count,
            &witness.stdout_blake3[..12],
            &witness.out_dir_tree_blake3[..12]
        );
    }
    assert_eq!(witness.witness_digest_blake3.len(), 64);
    Ok(())
}

/// Execute `mantle rust-cache build-script-pe verify` (capture + replay + equivalence witness).
pub(crate) fn run_build_script_verify(request: BuildScriptVerifyRequest<'_>) -> Result<BuildScriptPeWitness, RunError> {
    assert!(!request.crate_name.is_empty(), "crate_name must not be empty");
    let platform = build_platform_identity(&PlatformSpec {
        crate_name: request.crate_name,
        crate_version: request.crate_version,
        manifest_dir: request.manifest_dir,
        cas_dir: request.cas_dir,
        target_triple: request.target_triple,
        host_triple: request.host_triple,
        profile: request.profile,
        opt_level: request.opt_level,
        features: request.features,
    })?;
    let epoch_nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let work_root = request.cas_dir.join(format!("verify-{}-{epoch_nanos}", std::process::id()));
    let capture_out = work_root.join("capture-out");
    let replay_out = work_root.join("replay-out");

    let entry = capture_entry(platform, request.manifest_dir, request.build_script_bin, &capture_out, request.cas_dir)?;
    let outcome = replay_entry_to_out_dir(&entry, request.manifest_dir, &replay_out, request.cas_dir, None)?;
    let _ = fs::remove_dir_all(&work_root);

    if !matches!(outcome.decision, ReplayDecision::Hit { .. }) {
        return Err(RunError::Build(format!("build-script-pe: verify replay missed: {:?}", outcome.decision)));
    }
    let witness = seal_build_script_witness(BuildScriptWitnessInput {
        crate_name: entry.platform.crate_name.clone(),
        platform_key_blake3: entry.platform_key_blake3.clone(),
        entry_digest_blake3: entry.entry_digest_blake3.clone(),
        original_stdout_blake3: entry.stdout_blake3.clone(),
        replayed_stdout_blake3: outcome.replayed_stdout_b3,
        original_out_dir_tree_blake3: entry.out_dir_tree_blake3.clone(),
        replayed_out_dir_tree_blake3: outcome.replayed_out_dir_b3,
        capture_wall_ms: entry.capture_wall_ms,
        replay_wall_ms: outcome.replay_wall_ms,
        cc_invocations_eliminated: entry.cc_invocations_eliminated,
        pkg_config_invocations_eliminated: entry.pkg_config_invocations_eliminated,
        out_dir_file_count: u32::try_from(entry.out_dir_artifacts.len()).unwrap_or(u32::MAX),
    })
    .map_err(|err| RunError::Build(format!("build-script-pe: witness failed: {err}")))?;
    emit_build_script_witness(&witness, request.witness_out, request.is_json)?;
    Ok(witness)
}
