//! Fleet-wide P2P `crunch-rust-cache` and `.rmeta` early-cutoff devShell activation.
//!
//! Provides:
//! - Wrapper binary resolution (`MANTLE_RUSTC_WRAPPER` > `$HOME/.local/bin/mantle-rustc-wrapper`
//!   > sibling of `current_exe()` > `PATH`).
//! - Non-blocking parallel TCP/HTTP health probing of configured LAN/Tailscale CAS peers.
//! - Safe multi-shell environment activation rendering (`sh`, `bash`, `zsh`, `fish`, `nu`, `json`)
//!   emitting the real `RUSTC_WRAPPER`, `MANTLE_RUST_CACHE_POLICY`, `MANTLE_RUSTC_MANIFEST_DIR`,
//!   and fleet/early-cutoff/canonical-ELF configuration variables.
//! - Local state directory inspection (CAS objects, total bytes, early-cutoff ABI entries) +
//!   live peer probe summary in both JSON and aligned human table formats.
//! - `.rmeta` early-cutoff ABI invariance verification backed by
//!   [`crunch_rust_cache::early_cutoff::compute_abi_cutoff_digest`].

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs;
use std::io::Read as _;
use std::io::Write as _;
use std::net::TcpStream;
use std::net::ToSocketAddrs as _;
use std::path::Path;
use std::path::PathBuf;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use crunch_rust_cache::cas_http::CAS_HEALTH_PATH;
use crunch_rust_cache::cas_http::DEFAULT_CAS_HTTP_PORT;
use crunch_rust_cache::early_cutoff::RustAbiCutoffInput;
use crunch_rust_cache::early_cutoff::compute_abi_cutoff_digest;
use serde::Deserialize;
use serde::Serialize;

use crate::errors::RunError;

/// Wrapper executable basename searched across override, `$HOME/.local/bin`, sibling, and `PATH`.
pub const RUSTC_WRAPPER_BIN_NAME: &str = "mantle-rustc-wrapper";

/// Environment variable overriding the `mantle-rustc-wrapper` binary path.
pub const ENV_MANTLE_RUSTC_WRAPPER: &str = "MANTLE_RUSTC_WRAPPER";

/// Standard Cargo environment variable that routes `rustc` invocations through the wrapper.
pub const ENV_RUSTC_WRAPPER: &str = "RUSTC_WRAPPER";

/// Wrapper daemon policy path read by `crunch_rustc_wrapper::run_wrapper_from_environment`.
pub const ENV_RUST_CACHE_POLICY: &str = "MANTLE_RUST_CACHE_POLICY";

/// Wrapper manifest registry directory read by `crunch_rustc_wrapper`.
pub const ENV_RUSTC_MANIFEST_DIR: &str = "MANTLE_RUSTC_MANIFEST_DIR";

/// Root state directory for local `crunch-rust-cache` CAS, metrics, and ABI frontiers.
pub const ENV_RUST_CACHE_STATE_DIR: &str = "MANTLE_RUST_CACHE_STATE_DIR";

/// Comma-separated list of LAN/Tailscale P2P `crunch-rust-cache` peer endpoints.
pub const ENV_RUST_CACHE_PEERS: &str = "MANTLE_RUST_CACHE_PEERS";

/// Toggle (`1` / `0`) enabling `.rmeta` ABI early-cutoff downstream rebuild elision.
pub const ENV_RUST_CACHE_EARLY_CUTOFF: &str = "MANTLE_RUST_CACHE_EARLY_CUTOFF";

/// Toggle (`1` / `0`) enabling canonical ELF build-id / archive normalization.
pub const ENV_RUST_CACHE_CANONICAL_ELF: &str = "MANTLE_RUST_CACHE_CANONICAL_ELF";

/// Minimum number of agreeing P2P cache peers for quorum-verified promotion (`0` = disabled).
pub const ENV_RUST_CACHE_QUORUM_PEERS: &str = "MANTLE_RUST_CACHE_QUORUM_PEERS";

const DEFAULT_PEER_PROBE_TIMEOUT_MS: u64 = 500;
const MAX_HEALTH_RESPONSE_BYTES: u64 = 16_384;
const MAX_STATUS_SCAN_ENTRIES: usize = 65_536;
const MAX_STATUS_SCAN_DEPTH: u32 = 8;
const ABI_CUTOFF_DIR_NAME: &str = "abi-cutoff-v1";
const WRAPPER_POLICY_FILENAME: &str = "wrapper-policy.json";
const MANIFESTS_SUBDIR: &str = "manifests";
const ABI_INVARIANCE_CRATE_NAME: &str = "mantle_abi_invariance_probe";
const ABI_INVARIANCE_CRATE_TYPE: &str = "rlib";
const ABI_INVARIANCE_TARGET_TRIPLE: &str = "x86_64-unknown-linux-gnu";
const ABI_INVARIANCE_RUSTC_LABEL: &[u8] = b"mantle.rust-cache.early-cutoff-invariance.v1";

/// Configuration for fleet-wide P2P `crunch-rust-cache` devShell activation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RustCacheFleetConfig {
    pub wrapper_bin: PathBuf,
    pub state_dir: PathBuf,
    pub peers: Vec<String>,
    pub enable_early_cutoff: bool,
    pub enable_canonical_elf: bool,
    pub quorum_peers: usize,
}

/// Result of probing a single P2P `crunch-rust-cache` peer endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerProbeResult {
    pub peer: String,
    pub reachable: bool,
    pub latency_ms: Option<u64>,
    pub status_code: Option<u16>,
    pub service: Option<String>,
    pub error: Option<String>,
}

/// Local rust-cache storage metrics combined with live fleet peer health probes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RustCacheFleetStatus {
    pub state_dir: PathBuf,
    pub state_dir_exists: bool,
    pub cached_artifacts: u64,
    pub total_bytes: u64,
    pub early_cutoff_abi_entries: u64,
    pub total_peers: usize,
    pub reachable_peers: usize,
    pub peer_probes: Vec<PeerProbeResult>,
}

impl RustCacheFleetStatus {
    /// Serialize this status report as pretty-printed JSON.
    pub fn to_json_pretty(&self) -> Result<String, RunError> {
        serde_json::to_string_pretty(self)
            .map_err(|error| RunError::Internal(format!("serializing rust-cache fleet status: {error}")))
    }

    /// Render a crisp human-readable summary and aligned peer status table.
    #[must_use]
    pub fn format_human_table(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "Rust Cache Fleet Status");
        let _ = writeln!(
            out,
            "  state_dir:        {} ({})",
            self.state_dir.display(),
            if self.state_dir_exists { "present" } else { "missing" }
        );
        let _ = writeln!(out, "  cached_artifacts: {}", self.cached_artifacts);
        let _ = writeln!(out, "  total_bytes:      {} ({})", self.total_bytes, format_human_bytes(self.total_bytes));
        let _ = writeln!(out, "  abi_cutoff_count: {}", self.early_cutoff_abi_entries);
        let _ = writeln!(out, "  fleet_peers:      {}/{} reachable", self.reachable_peers, self.total_peers);

        if self.peer_probes.is_empty() {
            let _ = writeln!(out, "  peers:            (none configured)");
            return out;
        }

        let peer_width = self.peer_probes.iter().map(|probe| probe.peer.len()).max().unwrap_or(4).max(4);
        let _ = writeln!(out);
        let _ = writeln!(out, "  {:<peer_width$}  {:<9}  {:<10}  {:<6}  DETAIL", "PEER", "STATUS", "LATENCY", "HTTP");
        let _ = writeln!(out, "  {:-<peer_width$}  {:-<9}  {:-<10}  {:-<6}  {:-<24}", "", "", "", "", "");

        for probe in &self.peer_probes {
            let status = if probe.reachable { "reachable" } else { "offline" };
            let latency = probe.latency_ms.map_or_else(|| "-".to_string(), |ms| format!("{ms}ms"));
            let http = probe.status_code.map_or_else(|| "-".to_string(), |code| code.to_string());
            let detail = if let Some(service) = &probe.service {
                service.as_str()
            } else if let Some(error) = &probe.error {
                error.as_str()
            } else {
                "ok"
            };
            let _ = writeln!(out, "  {:<peer_width$}  {:<9}  {:<10}  {:<6}  {detail}", probe.peer, status, latency, http);
        }

        out
    }
}

/// Resolve the `mantle-rustc-wrapper` binary path using canonical precedence:
///
/// 1. `MANTLE_RUSTC_WRAPPER` environment variable
/// 2. `$HOME/.local/bin/mantle-rustc-wrapper`
/// 3. Sibling of `std::env::current_exe()`
/// 4. First executable `mantle-rustc-wrapper` found on `PATH`
#[must_use]
pub fn resolve_rustc_wrapper_bin() -> Option<PathBuf> {
    let env_override = std::env::var_os(ENV_MANTLE_RUSTC_WRAPPER).map(PathBuf::from);
    let home_dir = std::env::var_os("HOME").map(PathBuf::from);
    let current_exe = std::env::current_exe().ok();
    let path_var = std::env::var_os("PATH");
    resolve_rustc_wrapper_bin_with(
        env_override.as_deref(),
        home_dir.as_deref(),
        current_exe.as_deref(),
        path_var.as_deref(),
    )
}

fn resolve_rustc_wrapper_bin_with(
    env_override: Option<&Path>,
    home_dir: Option<&Path>,
    current_exe: Option<&Path>,
    path_var: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(override_path) = env_override
        && !override_path.as_os_str().is_empty()
        && is_executable_file(override_path)
    {
        return Some(override_path.to_path_buf());
    }

    if let Some(home) = home_dir {
        let local_bin = home.join(".local").join("bin").join(RUSTC_WRAPPER_BIN_NAME);
        if is_executable_file(&local_bin) {
            return Some(local_bin);
        }
    }

    if let Some(exe_path) = current_exe
        && let Some(exe_dir) = exe_path.parent()
    {
        let sibling = exe_dir.join(RUSTC_WRAPPER_BIN_NAME);
        if is_executable_file(&sibling) {
            return Some(sibling);
        }
    }

    if let Some(paths) = path_var {
        for dir in std::env::split_paths(paths) {
            let candidate = dir.join(RUSTC_WRAPPER_BIN_NAME);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }

    None
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

/// Probe all configured P2P `crunch-rust-cache` peers in parallel with a strict
/// per-peer timeout so dead or unreachable peers never stall activation or status.
#[must_use]
pub fn probe_fleet_rust_cache_peers(peers: &[String], timeout_ms: u64) -> Vec<PeerProbeResult> {
    if peers.is_empty() {
        return Vec::new();
    }
    let timeout = Duration::from_millis(timeout_ms.max(1));
    thread::scope(|scope| {
        let handles = peers
            .iter()
            .map(|peer| {
                let peer_ref = peer.as_str();
                scope.spawn(move || probe_single_peer(peer_ref, timeout))
            })
            .collect::<Vec<_>>();

        let mut results = Vec::with_capacity(handles.len());
        for (peer, handle) in peers.iter().zip(handles) {
            match handle.join() {
                Ok(result) => results.push(result),
                Err(_) => results.push(PeerProbeResult {
                    peer: peer.clone(),
                    reachable: false,
                    latency_ms: None,
                    status_code: None,
                    service: None,
                    error: Some("probe-worker-panicked".to_string()),
                }),
            }
        }
        results
    })
}

fn probe_single_peer(raw_peer: &str, timeout: Duration) -> PeerProbeResult {
    let trimmed = raw_peer.trim();
    if trimmed.is_empty() {
        return unreachable_probe(raw_peer, "empty-peer-endpoint");
    }

    let normalized = if trimmed.contains("://") {
        trimmed.to_string()
    } else {
        format!("http://{trimmed}")
    };

    let parsed = match url::Url::parse(&normalized) {
        Ok(url) => url,
        Err(error) => return unreachable_probe(raw_peer, &format!("invalid-peer-url:{error}")),
    };

    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return unreachable_probe(raw_peer, &format!("unsupported-probe-scheme:{}", parsed.scheme()));
    }

    let Some(host) = parsed.host_str() else {
        return unreachable_probe(raw_peer, "missing-peer-host");
    };
    let port = parsed.port().unwrap_or(if parsed.scheme() == "https" { 443 } else { DEFAULT_CAS_HTTP_PORT });
    let addr_spec = format!("{host}:{port}");
    let addrs = match addr_spec.to_socket_addrs() {
        Ok(iter) => iter.collect::<Vec<_>>(),
        Err(error) => return unreachable_probe(raw_peer, &format!("resolve-failed:{error}")),
    };
    let Some(target_addr) = addrs.first().copied() else {
        return unreachable_probe(raw_peer, "no-resolved-socket-addr");
    };

    let started = Instant::now();
    let mut stream = match TcpStream::connect_timeout(&target_addr, timeout) {
        Ok(stream) => stream,
        Err(error) => return unreachable_probe(raw_peer, &format!("connect-failed:{error}")),
    };

    let remaining = timeout.saturating_sub(started.elapsed()).max(Duration::from_millis(1));
    let _ = stream.set_read_timeout(Some(remaining));
    let _ = stream.set_write_timeout(Some(remaining));

    let base_path = parsed.path().trim_end_matches('/');
    let health_path = if base_path.is_empty() {
        CAS_HEALTH_PATH.to_string()
    } else {
        format!("{base_path}{CAS_HEALTH_PATH}")
    };
    let request = format!("GET {health_path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n");

    if let Err(error) = stream.write_all(request.as_bytes()) {
        return unreachable_probe(raw_peer, &format!("write-health-request-failed:{error}"));
    }

    let mut response_bytes = Vec::new();
    let mut limited = stream.take(MAX_HEALTH_RESPONSE_BYTES);
    if let Err(error) = limited.read_to_end(&mut response_bytes)
        && response_bytes.is_empty()
    {
        return unreachable_probe(raw_peer, &format!("read-health-response-failed:{error}"));
    }

    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let response_text = String::from_utf8_lossy(&response_bytes);
    let status_code = parse_http_status_code(&response_text);
    let service = extract_health_service_name(&response_text);
    let reachable = status_code.is_some_and(|code| (200..300).contains(&code));

    PeerProbeResult {
        peer: raw_peer.to_string(),
        reachable,
        latency_ms: reachable.then_some(elapsed_ms),
        status_code,
        service,
        error: if reachable {
            None
        } else {
            Some(match status_code {
                Some(code) => format!("unexpected-http-status:{code}"),
                None => "malformed-http-response".to_string(),
            })
        },
    }
}

fn unreachable_probe(peer: &str, error: &str) -> PeerProbeResult {
    PeerProbeResult {
        peer: peer.to_string(),
        reachable: false,
        latency_ms: None,
        status_code: None,
        service: None,
        error: Some(error.to_string()),
    }
}

fn parse_http_status_code(response: &str) -> Option<u16> {
    let first_line = response.lines().next()?;
    let mut parts = first_line.split_whitespace();
    let version = parts.next()?;
    if !version.starts_with("HTTP/") {
        return None;
    }
    parts.next()?.parse::<u16>().ok()
}

fn extract_health_service_name(response: &str) -> Option<String> {
    let body = response
        .split_once("\r\n\r\n")
        .or_else(|| response.split_once("\n\n"))
        .map(|(_, body)| body.trim())?;
    let parsed: serde_json::Value = serde_json::from_str(body).ok()?;
    parsed.get("service").and_then(serde_json::Value::as_str).map(ToString::to_string)
}

/// Build the ordered map of environment variables emitted by devShell activation.
fn build_activation_env_vars(cfg: &RustCacheFleetConfig) -> Result<BTreeMap<String, String>, RunError> {
    if cfg.wrapper_bin.as_os_str().is_empty() {
        return Err(RunError::Internal("rust-cache activation requires a non-empty wrapper_bin path".to_string()));
    }
    if cfg.state_dir.as_os_str().is_empty() {
        return Err(RunError::Internal("rust-cache activation requires a non-empty state_dir path".to_string()));
    }

    let policy_path = cfg.state_dir.join(WRAPPER_POLICY_FILENAME);
    let manifest_dir = cfg.state_dir.join(MANIFESTS_SUBDIR);
    let joined_peers = cfg
        .peers
        .iter()
        .map(|peer| peer.trim())
        .filter(|peer| !peer.is_empty())
        .collect::<Vec<_>>()
        .join(",");

    let mut vars = BTreeMap::new();
    vars.insert(ENV_RUSTC_WRAPPER.to_string(), cfg.wrapper_bin.to_string_lossy().into_owned());
    vars.insert(ENV_RUST_CACHE_POLICY.to_string(), policy_path.to_string_lossy().into_owned());
    vars.insert(ENV_RUSTC_MANIFEST_DIR.to_string(), manifest_dir.to_string_lossy().into_owned());
    vars.insert(ENV_RUST_CACHE_STATE_DIR.to_string(), cfg.state_dir.to_string_lossy().into_owned());
    vars.insert(ENV_RUST_CACHE_PEERS.to_string(), joined_peers);
    vars.insert(
        ENV_RUST_CACHE_EARLY_CUTOFF.to_string(),
        if cfg.enable_early_cutoff { "1" } else { "0" }.to_string(),
    );
    vars.insert(
        ENV_RUST_CACHE_CANONICAL_ELF.to_string(),
        if cfg.enable_canonical_elf { "1" } else { "0" }.to_string(),
    );
    vars.insert(ENV_RUST_CACHE_QUORUM_PEERS.to_string(), cfg.quorum_peers.to_string());
    Ok(vars)
}

/// Render fleet-wide `crunch-rust-cache` activation environment variables for
/// `sh`, `bash`, `zsh`, `fish`, `nu`, or `json` with safe shell quoting.
pub fn render_rust_cache_activation_env(cfg: &RustCacheFleetConfig, format: &str) -> Result<String, RunError> {
    let vars = build_activation_env_vars(cfg)?;
    let normalized = format.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "sh" | "bash" | "zsh" | "posix" => {
            let mut out = String::new();
            for (key, value) in &vars {
                let _ = writeln!(out, "export {key}={}", quote_posix_single(value));
            }
            Ok(out)
        }
        "fish" => {
            let mut out = String::new();
            for (key, value) in &vars {
                let _ = writeln!(out, "set -gx {key} {}", quote_fish_single(value));
            }
            Ok(out)
        }
        "nu" | "nushell" => {
            let mut out = String::from("load-env {\n");
            for (key, value) in &vars {
                let _ = writeln!(out, "  {key}: {}", quote_nu_double(value));
            }
            out.push_str("}\n");
            Ok(out)
        }
        "json" => serde_json::to_string_pretty(&vars)
            .map_err(|error| RunError::Internal(format!("serializing rust-cache activation env: {error}"))),
        _ => Err(RunError::Internal(format!(
            "unsupported rust-cache activation format '{format}': expected one of sh, bash, zsh, fish, nu, json"
        ))),
    }
}

fn quote_posix_single(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

fn quote_fish_single(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('\'');
    for ch in value.chars() {
        match ch {
            '\\' => quoted.push_str("\\\\"),
            '\'' => quoted.push_str("\\'"),
            _ => quoted.push(ch),
        }
    }
    quoted.push('\'');
    quoted
}

fn quote_nu_double(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            '\t' => quoted.push_str("\\t"),
            _ => quoted.push(ch),
        }
    }
    quoted.push('"');
    quoted
}

/// Inspect local `crunch-rust-cache` state directory (cached artifacts, total
/// bytes, early-cutoff ABI frontier entries) and probe all configured fleet peers.
#[must_use]
pub fn inspect_rust_cache_fleet_status(state_dir: &Path, peers: &[String]) -> RustCacheFleetStatus {
    let (state_dir_exists, cached_artifacts, total_bytes, early_cutoff_abi_entries) =
        scan_rust_cache_state_dir(state_dir);
    let peer_probes = probe_fleet_rust_cache_peers(peers, DEFAULT_PEER_PROBE_TIMEOUT_MS);
    let reachable_peers = peer_probes.iter().filter(|probe| probe.reachable).count();

    RustCacheFleetStatus {
        state_dir: state_dir.to_path_buf(),
        state_dir_exists,
        cached_artifacts,
        total_bytes,
        early_cutoff_abi_entries,
        total_peers: peer_probes.len(),
        reachable_peers,
        peer_probes,
    }
}

fn scan_rust_cache_state_dir(state_dir: &Path) -> (bool, u64, u64, u64) {
    let Ok(root_meta) = fs::symlink_metadata(state_dir) else {
        return (false, 0, 0, 0);
    };
    if !root_meta.is_dir() {
        return (false, 0, 0, 0);
    }

    let mut stack: Vec<(PathBuf, u32)> = vec![(state_dir.to_path_buf(), 0)];
    let mut visited_entries: usize = 0;
    let mut cached_artifacts: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut early_cutoff_abi_entries: u64 = 0;

    while let Some((dir, depth)) = stack.pop() {
        if depth > MAX_STATUS_SCAN_DEPTH || visited_entries >= MAX_STATUS_SCAN_ENTRIES {
            continue;
        }
        let Ok(read_dir) = fs::read_dir(&dir) else {
            continue;
        };
        for entry_res in read_dir {
            if visited_entries >= MAX_STATUS_SCAN_ENTRIES {
                break;
            }
            visited_entries += 1;
            let Ok(entry) = entry_res else {
                continue;
            };
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                if depth < MAX_STATUS_SCAN_DEPTH {
                    stack.push((path, depth + 1));
                }
                continue;
            }
            if !meta.is_file() {
                continue;
            }

            total_bytes = total_bytes.saturating_add(meta.len());

            if is_abi_cutoff_entry(&path) {
                early_cutoff_abi_entries = early_cutoff_abi_entries.saturating_add(1);
            } else if is_cached_artifact_entry(&path) {
                cached_artifacts = cached_artifacts.saturating_add(1);
            }
        }
    }

    (true, cached_artifacts, total_bytes, early_cutoff_abi_entries)
}

fn is_abi_cutoff_entry(path: &Path) -> bool {
    let is_json = path.extension().and_then(OsStr::to_str) == Some("json");
    let in_abi_dir = path.parent().and_then(Path::file_name).and_then(OsStr::to_str) == Some(ABI_CUTOFF_DIR_NAME);
    is_json && in_abi_dir
}

fn is_cached_artifact_entry(path: &Path) -> bool {
    if let Some(ext) = path.extension().and_then(OsStr::to_str)
        && matches!(ext, "nar" | "rlib" | "rmeta")
    {
        return true;
    }
    for ancestor in path.ancestors().skip(1) {
        if let Some(name) = ancestor.file_name().and_then(OsStr::to_str)
            && matches!(name, "objects" | "results")
        {
            return true;
        }
    }
    false
}

/// Verify whether two `.rmeta` byte slices produce the exact same canonical
/// `crunch-rust-cache` early-cutoff ABI digest.
///
/// Returns `true` when interface-preserving edits keep the `.rmeta` ABI digest
/// identical (eligible for downstream rebuild elision), and `false` on any
/// public ABI/metadata change.
#[must_use]
pub fn verify_early_cutoff_abi_invariance(rmeta_a: &[u8], rmeta_b: &[u8]) -> bool {
    let rustc_version_digest = *blake3::hash(ABI_INVARIANCE_RUSTC_LABEL).as_bytes();
    let input_a = RustAbiCutoffInput {
        crate_name: ABI_INVARIANCE_CRATE_NAME.to_string(),
        crate_type: ABI_INVARIANCE_CRATE_TYPE.to_string(),
        target_triple: ABI_INVARIANCE_TARGET_TRIPLE.to_string(),
        rustc_version_digest,
        rmeta_blake3: *blake3::hash(rmeta_a).as_bytes(),
        proc_macro_dylib_blake3: None,
        exported_cfg_flags: BTreeMap::new(),
    };
    let input_b = RustAbiCutoffInput {
        crate_name: ABI_INVARIANCE_CRATE_NAME.to_string(),
        crate_type: ABI_INVARIANCE_CRATE_TYPE.to_string(),
        target_triple: ABI_INVARIANCE_TARGET_TRIPLE.to_string(),
        rustc_version_digest,
        rmeta_blake3: *blake3::hash(rmeta_b).as_bytes(),
        proc_macro_dylib_blake3: None,
        exported_cfg_flags: BTreeMap::new(),
    };

    match (compute_abi_cutoff_digest(&input_a), compute_abi_cutoff_digest(&input_b)) {
        (Ok(digest_a), Ok(digest_b)) => digest_a == digest_b,
        _ => false,
    }
}

fn format_human_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;
    if bytes >= GIB {
        format!("{:.2} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.2} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.2} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::net::TcpListener;
    use std::process::Command;

    use crunch_rust_cache::cas_http::CasObjectId;
    use crunch_rust_cache::cas_server::CasDirectoryStore;
    use crunch_rust_cache::cas_server::CasHttpServer;
    use crunch_rust_cache::early_cutoff::DownstreamAbiDependency;
    use crunch_rust_cache::early_cutoff::write_abi_frontier_atomic;

    use super::*;

    fn create_executable_stub(path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(path, b"#!/bin/sh\nexit 0\n").expect("write stub");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod +x");
        }
    }

    #[test]
    fn resolve_wrapper_bin_respects_canonical_precedence() {
        let dir = tempfile::tempdir().expect("tempdir");
        let env_bin = dir.path().join("env-override").join(RUSTC_WRAPPER_BIN_NAME);
        let home_dir = dir.path().join("home");
        let home_bin = home_dir.join(".local/bin").join(RUSTC_WRAPPER_BIN_NAME);
        let exe_dir = dir.path().join("exe-dir");
        let fake_exe = exe_dir.join("mantle");
        let sibling_bin = exe_dir.join(RUSTC_WRAPPER_BIN_NAME);
        let path_dir = dir.path().join("path-bin");
        let path_bin = path_dir.join(RUSTC_WRAPPER_BIN_NAME);

        create_executable_stub(&env_bin);
        create_executable_stub(&home_bin);
        create_executable_stub(&fake_exe);
        create_executable_stub(&sibling_bin);
        create_executable_stub(&path_bin);

        let path_os = path_dir.as_os_str();

        // 1. MANTLE_RUSTC_WRAPPER wins over everything.
        assert_eq!(
            resolve_rustc_wrapper_bin_with(Some(&env_bin), Some(&home_dir), Some(&fake_exe), Some(path_os)),
            Some(env_bin.clone())
        );

        // 2. $HOME/.local/bin/mantle-rustc-wrapper wins over sibling and PATH.
        assert_eq!(
            resolve_rustc_wrapper_bin_with(None, Some(&home_dir), Some(&fake_exe), Some(path_os)),
            Some(home_bin)
        );

        // 3. Sibling of current_exe() wins over PATH.
        let empty_home = dir.path().join("empty-home");
        assert_eq!(
            resolve_rustc_wrapper_bin_with(None, Some(&empty_home), Some(&fake_exe), Some(path_os)),
            Some(sibling_bin)
        );

        // 4. PATH fallback finds wrapper when other tiers are absent.
        let isolated_exe = dir.path().join("isolated/mantle");
        assert_eq!(
            resolve_rustc_wrapper_bin_with(None, Some(&empty_home), Some(&isolated_exe), Some(path_os)),
            Some(path_bin)
        );

        // 5. Non-executable file is rejected.
        let non_exec = dir.path().join("non-exec-wrapper");
        fs::write(&non_exec, b"not executable").expect("write non-exec");
        assert_eq!(resolve_rustc_wrapper_bin_with(Some(&non_exec), None, None, None), None);
    }

    #[test]
    fn render_activation_env_validates_sh_fish_nu_and_json_with_safe_quoting() {
        let cfg = RustCacheFleetConfig {
            wrapper_bin: PathBuf::from("/opt/mantle/bin/mantle-rustc-wrapper"),
            state_dir: PathBuf::from("/tmp/mantle state/it's-cache"),
            peers: vec!["http://100.64.0.10:7780".to_string(), "http://100.64.0.11:7780".to_string()],
            enable_early_cutoff: true,
            enable_canonical_elf: true,
            quorum_peers: 2,
        };

        // POSIX sh / bash / zsh syntax check via `bash -n`.
        let sh_out = render_rust_cache_activation_env(&cfg, "sh").expect("render sh");
        assert!(sh_out.contains("export RUSTC_WRAPPER='/opt/mantle/bin/mantle-rustc-wrapper'"));
        assert!(sh_out.contains("export MANTLE_RUST_CACHE_POLICY='/tmp/mantle state/it'\\''s-cache/wrapper-policy.json'"));
        assert!(sh_out.contains("export MANTLE_RUSTC_MANIFEST_DIR='/tmp/mantle state/it'\\''s-cache/manifests'"));
        assert!(sh_out.contains("export MANTLE_RUST_CACHE_PEERS='http://100.64.0.10:7780,http://100.64.0.11:7780'"));
        assert!(sh_out.contains("export MANTLE_RUST_CACHE_EARLY_CUTOFF='1'"));
        assert!(sh_out.contains("export MANTLE_RUST_CACHE_CANONICAL_ELF='1'"));
        assert!(sh_out.contains("export MANTLE_RUST_CACHE_QUORUM_PEERS='2'"));

        let bash_out = render_rust_cache_activation_env(&cfg, "bash").expect("render bash");
        let zsh_out = render_rust_cache_activation_env(&cfg, "zsh").expect("render zsh");
        assert_eq!(sh_out, bash_out);
        assert_eq!(sh_out, zsh_out);

        let bash_check = Command::new("bash")
            .arg("-n")
            .arg("-c")
            .arg(&sh_out)
            .output()
            .expect("invoke bash -n");
        assert!(
            bash_check.status.success(),
            "bash -n failed: {}",
            String::from_utf8_lossy(&bash_check.stderr)
        );

        // Fish syntax check via `fish --no-execute`.
        let fish_out = render_rust_cache_activation_env(&cfg, "fish").expect("render fish");
        assert!(fish_out.contains("set -gx RUSTC_WRAPPER '/opt/mantle/bin/mantle-rustc-wrapper'"));
        assert!(fish_out.contains("set -gx MANTLE_RUST_CACHE_POLICY '/tmp/mantle state/it\\'s-cache/wrapper-policy.json'"));

        let fish_tmp = tempfile::NamedTempFile::new().expect("temp fish file");
        fs::write(fish_tmp.path(), &fish_out).expect("write fish script");
        let fish_check = Command::new("fish")
            .arg("--no-execute")
            .arg(fish_tmp.path())
            .output()
            .expect("invoke fish --no-execute");
        assert!(
            fish_check.status.success(),
            "fish --no-execute failed: {}",
            String::from_utf8_lossy(&fish_check.stderr)
        );

        // Nushell rendering + syntax check.
        let nu_out = render_rust_cache_activation_env(&cfg, "nu").expect("render nu");
        assert!(nu_out.starts_with("load-env {\n"));
        assert!(nu_out.contains("RUSTC_WRAPPER: \"/opt/mantle/bin/mantle-rustc-wrapper\""));
        assert!(nu_out.contains("MANTLE_RUST_CACHE_QUORUM_PEERS: \"2\""));
        let nu_check = Command::new("nu")
            .arg("--no-config-file")
            .arg("-c")
            .arg(&nu_out)
            .output()
            .expect("invoke nu");
        assert!(
            nu_check.status.success(),
            "nu load-env failed: {}",
            String::from_utf8_lossy(&nu_check.stderr)
        );

        // JSON parse verification.
        let json_out = render_rust_cache_activation_env(&cfg, "json").expect("render json");
        let parsed: BTreeMap<String, String> = serde_json::from_str(&json_out).expect("parse json env");
        assert_eq!(parsed.get(ENV_RUSTC_WRAPPER).map(String::as_str), Some("/opt/mantle/bin/mantle-rustc-wrapper"));
        assert_eq!(
            parsed.get(ENV_RUST_CACHE_POLICY).map(String::as_str),
            Some("/tmp/mantle state/it's-cache/wrapper-policy.json")
        );
        assert_eq!(
            parsed.get(ENV_RUST_CACHE_PEERS).map(String::as_str),
            Some("http://100.64.0.10:7780,http://100.64.0.11:7780")
        );
        assert_eq!(parsed.get(ENV_RUST_CACHE_EARLY_CUTOFF).map(String::as_str), Some("1"));
        assert_eq!(parsed.get(ENV_RUST_CACHE_CANONICAL_ELF).map(String::as_str), Some("1"));
        assert_eq!(parsed.get(ENV_RUST_CACHE_QUORUM_PEERS).map(String::as_str), Some("2"));

        // Unsupported format fails cleanly.
        assert!(render_rust_cache_activation_env(&cfg, "powershell").is_err());
    }

    #[test]
    fn probe_fleet_peers_distinguishes_reachable_loopback_cas_from_unreachable_peer() {
        let store_dir = tempfile::tempdir().expect("tempdir");
        let bind_addr: SocketAddr = "127.0.0.1:0".parse().expect("loopback addr");
        let server = CasHttpServer::bind(bind_addr, store_dir.path().to_path_buf()).expect("bind cas server");
        let handle = server.spawn().expect("spawn cas server");
        let live_peer = format!("http://{}", handle.local_addr());

        // Bind and immediately drop a loopback listener to obtain a guaranteed-closed port.
        let closed_listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let dead_port = closed_listener.local_addr().expect("closed local_addr").port();
        drop(closed_listener);
        let dead_peer = format!("http://127.0.0.1:{dead_port}");

        let results = probe_fleet_rust_cache_peers(&[live_peer.clone(), dead_peer.clone()], 1_000);
        assert_eq!(results.len(), 2);

        assert_eq!(results[0].peer, live_peer);
        assert!(results[0].reachable, "live loopback CAS should be reachable: {:?}", results[0]);
        assert_eq!(results[0].status_code, Some(200));
        assert_eq!(results[0].service.as_deref(), Some("mantle-cas-http"));
        assert!(results[0].latency_ms.is_some());
        assert!(results[0].error.is_none());

        assert_eq!(results[1].peer, dead_peer);
        assert!(!results[1].reachable);
        assert!(results[1].latency_ms.is_none());
        assert!(results[1].error.is_some());

        handle.shutdown();
    }

    #[test]
    fn inspect_rust_cache_fleet_status_scans_cas_objects_abi_frontiers_and_peers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let state_dir = dir.path().join("rust-cache-state");
        let store = CasDirectoryStore::open(state_dir.clone()).expect("open cas store");

        let obj_a = b"mantle-cas-artifact-alpha-payload";
        let obj_b = b"mantle-cas-artifact-beta-payload-larger";
        store.put(&CasObjectId::from_bytes(obj_a), obj_a).expect("put obj_a");
        store.put(&CasObjectId::from_bytes(obj_b), obj_b).expect("put obj_b");

        let abi_frontier_path = state_dir
            .join(ABI_CUTOFF_DIR_NAME)
            .join(format!("{}.json", blake3::hash(b"unit-1").to_hex()));
        let dep = DownstreamAbiDependency::new("core_lib", "core_lib", blake3::hash(b"rmeta-v1").to_hex().as_str());
        let written_frontier = write_abi_frontier_atomic(&abi_frontier_path, vec![dep]).expect("write abi frontier");
        assert_eq!(written_frontier.dependencies.len(), 1);

        let server_dir = tempfile::tempdir().expect("server tempdir");
        let server = CasHttpServer::bind("127.0.0.1:0".parse().expect("addr"), server_dir.path().to_path_buf())
            .expect("bind server");
        let handle = server.spawn().expect("spawn server");
        let live_peer = format!("http://{}", handle.local_addr());

        let status = inspect_rust_cache_fleet_status(&state_dir, std::slice::from_ref(&live_peer));
        assert!(status.state_dir_exists);
        assert_eq!(status.cached_artifacts, 2);
        assert_eq!(status.early_cutoff_abi_entries, 1);
        assert!(status.total_bytes >= (obj_a.len() + obj_b.len()) as u64);
        assert_eq!(status.total_peers, 1);
        assert_eq!(status.reachable_peers, 1);

        let json = status.to_json_pretty().expect("serialize status json");
        let roundtrip: RustCacheFleetStatus = serde_json::from_str(&json).expect("deserialize status json");
        assert_eq!(roundtrip, status);

        let table = status.format_human_table();
        assert!(table.contains("Rust Cache Fleet Status"));
        assert!(table.contains("cached_artifacts: 2"));
        assert!(table.contains("abi_cutoff_count: 1"));
        assert!(table.contains("1/1 reachable"));
        assert!(table.contains("mantle-cas-http"));

        handle.shutdown();
    }

    #[test]
    fn early_cutoff_abi_invariance_matches_identical_rmeta_and_detects_interface_change() {
        let rmeta_v1 = b"RMETA-PUBLIC-SIGNATURE-V1\x00fn compute(x: u64) -> u64";
        let rmeta_v1_same_interface = b"RMETA-PUBLIC-SIGNATURE-V1\x00fn compute(x: u64) -> u64";
        let mut rmeta_v2_changed_interface = rmeta_v1.to_vec();
        rmeta_v2_changed_interface[24] = b'2';

        // Private body edit that leaves .rmeta bytes invariant -> early cutoff hit!
        assert!(verify_early_cutoff_abi_invariance(rmeta_v1, rmeta_v1_same_interface));

        // 1-byte public .rmeta interface change -> early cutoff miss (rebuild required)!
        assert!(!verify_early_cutoff_abi_invariance(rmeta_v1, &rmeta_v2_changed_interface));

        // Empty rmeta is also self-consistent.
        assert!(verify_early_cutoff_abi_invariance(b"", b""));
        assert!(!verify_early_cutoff_abi_invariance(b"", b"\x00"));
    }
}
