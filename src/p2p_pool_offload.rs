//! Native Unix-socket client for offloading `.ncl` builds to `kiln pool daemon`
//! and materializing BLAKE3-verified canonical `nix-archive-1` NAR outputs into `--store`.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::io::Read;
use std::io::Write;
use std::net::Shutdown;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use clap::ValueEnum;
use serde::Deserialize;
use serde::Serialize;

use crate::build_cmd::BuildOutputMode;
use crate::errors::RunError;

pub const DEFAULT_P2P_POOL_SOCKET: &str = "/run/p2p-builder-pool/socket";
pub const P2P_BUILD_REPORT_SCHEMA: &str = "mantle-p2p-build-report-v1";
pub const MIN_AUTO_OFFLOAD_PEERS: usize = 2;

const STATUS_IO_TIMEOUT: Duration = Duration::from_secs(5);
const DISPATCH_IO_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_DISPATCH_INPUT_BYTES: u64 = 16 * 1024 * 1024;
const MAX_SOCKET_RESPONSE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_NAR_DEPTH: usize = 128;
const MAX_NAR_NODES: usize = 100_000;
const NAR_MAGIC: &[u8] = b"nix-archive-1";

static STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum P2pOffloadMode {
    #[default]
    Never,
    Auto,
    Always,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct P2pBuildReport {
    pub schema: String,
    pub output_path: String,
    pub materialized_path: String,
    pub blake3_digest: String,
    pub verified_builders: Vec<String>,
    pub nar_bytes_len: usize,
    pub drv_hash: String,
    pub socket_path: String,
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum PoolSocketRequest<'a> {
    PoolStatus,
    BuildDispatch {
        drv_hash: &'a str,
        drv_path: &'a str,
        nar_input_bytes: &'a [u8],
        include_nar_bytes: bool,
    },
}

#[derive(Debug, Deserialize)]
struct PoolPeerStatus {
    #[serde(default)]
    builder_id: String,
    #[serde(default)]
    endpoint_id: String,
    #[serde(default)]
    quarantined: bool,
    #[serde(default)]
    reachable: bool,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum PoolSocketResponse {
    PoolStatus {
        #[serde(default)]
        active_peers: Vec<PoolPeerStatus>,
    },
    BuildDispatched {
        #[serde(default)]
        drv_hash: String,
        #[serde(default, rename = "drv_path")]
        _drv_path: String,
        output_path: String,
        blake3_digest: String,
        #[serde(default)]
        verified_builders: Vec<String>,
        nar_bytes_len: usize,
        #[serde(default)]
        nar_bytes: Option<Vec<u8>>,
    },
    Error {
        code: String,
        message: String,
    },
}

/// Attempt to offload a `.ncl` file build to the local `kiln pool daemon`.
///
/// - `Never`: always returns `Ok(None)` without touching the socket.
/// - `Auto`: returns `Ok(None)` (silent fallback to local build) if the target
///   is not a `.ncl` file, the socket is absent, `pool_status` fails, or fewer
///   than [`MIN_AUTO_OFFLOAD_PEERS`] distinct non-quarantined peers are reachable.
/// - `Always`: fails closed with a descriptive error if the target is not a
///   `.ncl` file, the pool socket is unreachable, or dispatch/verification fails.
pub fn try_p2p_pool_offload(
    mode: P2pOffloadMode,
    socket_path: &Path,
    file: &Path,
    store_output_dir: &Path,
) -> Result<Option<P2pBuildReport>, RunError> {
    assert!(!store_output_dir.as_os_str().is_empty(), "store output dir must not be empty");
    if mode == P2pOffloadMode::Never {
        return Ok(None);
    }

    let is_ncl = file.extension().and_then(OsStr::to_str) == Some("ncl");
    if !is_ncl {
        return match mode {
            P2pOffloadMode::Auto => Ok(None),
            P2pOffloadMode::Always => Err(RunError::Build(format!(
                "p2p-offload=always requires a .ncl build file, got {}",
                file.display()
            ))),
            P2pOffloadMode::Never => Ok(None),
        };
    }

    if mode == P2pOffloadMode::Auto {
        if !socket_path.exists() {
            return Ok(None);
        }
        let Ok(PoolSocketResponse::PoolStatus { active_peers }) =
            exchange_socket(socket_path, &PoolSocketRequest::PoolStatus, STATUS_IO_TIMEOUT)
        else {
            return Ok(None);
        };
        if count_distinct_reachable_peers(&active_peers) < MIN_AUTO_OFFLOAD_PEERS {
            return Ok(None);
        }
    }

    let nar_input_bytes = read_bounded_file(file, MAX_DISPATCH_INPUT_BYTES)?;
    let drv_hash = blake3::hash(&nar_input_bytes).to_hex().to_string();
    let drv_path = file.to_string_lossy();
    let request = PoolSocketRequest::BuildDispatch {
        drv_hash: &drv_hash,
        drv_path: &drv_path,
        nar_input_bytes: &nar_input_bytes,
        include_nar_bytes: true,
    };
    let response = exchange_socket(socket_path, &request, DISPATCH_IO_TIMEOUT).map_err(RunError::Build)?;
    let (output_path, blake3_digest, verified_builders, nar_bytes_len, nar_bytes, response_drv_hash) = match response {
        PoolSocketResponse::BuildDispatched {
            drv_hash: resp_hash,
            _drv_path: _,
            output_path,
            blake3_digest,
            verified_builders,
            nar_bytes_len,
            nar_bytes,
        } => (output_path, blake3_digest, verified_builders, nar_bytes_len, nar_bytes, resp_hash),
        PoolSocketResponse::Error { code, message } => {
            return Err(RunError::Build(format!("p2p pool dispatch failed ({code}): {message}")));
        }
        PoolSocketResponse::PoolStatus { .. } => {
            return Err(RunError::Build("p2p pool daemon returned unexpected pool_status response".to_string()));
        }
    };

    if verified_builders.is_empty() {
        return Err(RunError::Build("p2p pool dispatch rejected: verified_builders is empty".to_string()));
    }
    let nar_bytes = nar_bytes.ok_or_else(|| {
        RunError::Build("p2p pool dispatch rejected: daemon response omitted nar_bytes payload".to_string())
    })?;
    if nar_bytes.len() != nar_bytes_len {
        return Err(RunError::Build(format!(
            "p2p pool dispatch rejected: nar_bytes length {} does not match declared nar_bytes_len {}",
            nar_bytes.len(),
            nar_bytes_len
        )));
    }
    let computed_blake3 = blake3::hash(&nar_bytes).to_hex().to_string();
    if computed_blake3 != blake3_digest {
        return Err(RunError::Build(format!(
            "p2p pool dispatch rejected: NAR BLAKE3 mismatch (expected {blake3_digest}, computed {computed_blake3})"
        )));
    }

    let basename = extract_safe_store_basename(&output_path)?;
    let materialized = materialize_canonical_nar(&nar_bytes, store_output_dir, basename)?;
    let final_drv_hash = if response_drv_hash.is_empty() {
        drv_hash
    } else {
        response_drv_hash
    };

    Ok(Some(P2pBuildReport {
        schema: P2P_BUILD_REPORT_SCHEMA.to_string(),
        output_path,
        materialized_path: materialized.display().to_string(),
        blake3_digest,
        verified_builders,
        nar_bytes_len,
        drv_hash: final_drv_hash,
        socket_path: socket_path.display().to_string(),
    }))
}

/// Emit the offloaded P2P build report in human or JSON mode.
pub fn emit_p2p_offload_report(report: &P2pBuildReport, output_mode: BuildOutputMode) -> Result<(), RunError> {
    assert_eq!(report.schema, P2P_BUILD_REPORT_SCHEMA);
    let stdout = std::io::stdout();
    let mut handle = stdout.lock();
    match output_mode {
        BuildOutputMode::Json => {
            let encoded = serde_json::to_string_pretty(report)
                .map_err(|err| RunError::Internal(format!("encoding p2p build report JSON: {err}")))?;
            writeln!(handle, "{encoded}")
                .map_err(|err| RunError::Internal(format!("writing p2p build report JSON: {err}")))?;
        }
        BuildOutputMode::Human | BuildOutputMode::EvaluationStream => {
            writeln!(handle, "{}", report.materialized_path)
                .map_err(|err| RunError::Internal(format!("writing p2p build output path: {err}")))?;
        }
    }
    handle.flush().map_err(|err| RunError::Internal(format!("flushing p2p build output: {err}")))?;
    Ok(())
}

fn count_distinct_reachable_peers(peers: &[PoolPeerStatus]) -> usize {
    let mut distinct = BTreeSet::new();
    for peer in peers {
        if !peer.reachable || peer.quarantined {
            continue;
        }
        let identity = if !peer.endpoint_id.is_empty() {
            peer.endpoint_id.as_str()
        } else {
            peer.builder_id.as_str()
        };
        if !identity.is_empty() {
            distinct.insert(identity);
        }
    }
    distinct.len()
}

fn read_bounded_file(path: &Path, max_bytes: u64) -> Result<Vec<u8>, RunError> {
    let file = fs::File::open(path)
        .map_err(|err| RunError::Build(format!("opening .ncl file {} for p2p offload: {err}", path.display())))?;
    let mut raw = Vec::new();
    let limit = max_bytes.saturating_add(1);
    file.take(limit)
        .read_to_end(&mut raw)
        .map_err(|err| RunError::Build(format!("reading .ncl file {} for p2p offload: {err}", path.display())))?;
    if u64::try_from(raw.len()).unwrap_or(u64::MAX) > max_bytes {
        return Err(RunError::Build(format!(
            ".ncl file {} exceeds maximum p2p dispatch input size of {max_bytes} bytes",
            path.display()
        )));
    }
    Ok(raw)
}

fn exchange_socket(
    socket_path: &Path,
    request: &PoolSocketRequest<'_>,
    io_timeout: Duration,
) -> Result<PoolSocketResponse, String> {
    let mut stream = UnixStream::connect(socket_path)
        .map_err(|err| format!("failed to connect to p2p builder pool socket {}: {err}", socket_path.display()))?;
    stream
        .set_read_timeout(Some(io_timeout))
        .map_err(|err| format!("failed to set p2p pool socket read timeout: {err}"))?;
    stream
        .set_write_timeout(Some(io_timeout))
        .map_err(|err| format!("failed to set p2p pool socket write timeout: {err}"))?;

    let mut payload = serde_json::to_vec(request).map_err(|err| format!("failed to encode p2p pool request: {err}"))?;
    payload.push(b'\n');
    stream.write_all(&payload).map_err(|err| format!("failed to write p2p pool request: {err}"))?;
    stream.flush().map_err(|err| format!("failed to flush p2p pool request: {err}"))?;
    let _ = stream.shutdown(Shutdown::Write);

    let mut raw = Vec::new();
    let limit = MAX_SOCKET_RESPONSE_BYTES.saturating_add(1);
    stream.take(limit).read_to_end(&mut raw).map_err(|err| format!("failed to read p2p pool response: {err}"))?;
    if u64::try_from(raw.len()).unwrap_or(u64::MAX) > MAX_SOCKET_RESPONSE_BYTES {
        return Err(format!("p2p pool response exceeds maximum size of {MAX_SOCKET_RESPONSE_BYTES} bytes"));
    }
    let text = std::str::from_utf8(&raw).map_err(|_| "p2p pool response is not valid UTF-8".to_string())?.trim();
    if text.is_empty() {
        return Err("p2p pool socket returned an empty response".to_string());
    }
    serde_json::from_str(text).map_err(|err| format!("failed to decode p2p pool response: {err}"))
}

fn extract_safe_store_basename(output_path: &str) -> Result<&str, RunError> {
    let trimmed = output_path.trim_end_matches('/');
    let basename = trimmed.rsplit('/').next().unwrap_or("");
    let is_unsafe = basename.is_empty()
        || basename == "."
        || basename == ".."
        || basename.contains('\0')
        || basename.contains('/')
        || basename.starts_with('.');
    if is_unsafe {
        return Err(RunError::Build(format!("p2p pool returned unsafe output_path '{output_path}'")));
    }
    Ok(basename)
}

#[derive(Debug)]
enum NarNode<'a> {
    Regular { executable: bool, contents: &'a [u8] },
    Symlink { target: &'a [u8] },
    Directory { entries: Vec<(&'a [u8], NarNode<'a>)> },
}

struct NarCursor<'a> {
    bytes: &'a [u8],
    offset: usize,
    node_count: usize,
}

impl<'a> NarCursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            offset: 0,
            node_count: 0,
        }
    }

    fn read_str(&mut self) -> Result<&'a [u8], RunError> {
        let len_end = self
            .offset
            .checked_add(8)
            .ok_or_else(|| RunError::Build("malformed NAR: length header overflow".to_string()))?;
        if len_end > self.bytes.len() {
            return Err(RunError::Build("malformed NAR: unexpected EOF reading string length".to_string()));
        }
        let len_arr: [u8; 8] = self.bytes[self.offset..len_end]
            .try_into()
            .map_err(|_| RunError::Build("malformed NAR: length header slice error".to_string()))?;
        let data_len = usize::try_from(u64::from_le_bytes(len_arr))
            .map_err(|_| RunError::Build("malformed NAR: string length does not fit usize".to_string()))?;
        let pad = (8 - (data_len % 8)) % 8;
        let data_end = len_end
            .checked_add(data_len)
            .ok_or_else(|| RunError::Build("malformed NAR: string length overflow".to_string()))?;
        let padded_end = data_end
            .checked_add(pad)
            .ok_or_else(|| RunError::Build("malformed NAR: padded length overflow".to_string()))?;
        if padded_end > self.bytes.len() {
            return Err(RunError::Build("malformed NAR: unexpected EOF reading string bytes".to_string()));
        }
        if self.bytes[data_end..padded_end].iter().any(|&byte| byte != 0) {
            return Err(RunError::Build("malformed NAR: non-zero alignment padding bytes".to_string()));
        }
        let slice = &self.bytes[len_end..data_end];
        self.offset = padded_end;
        Ok(slice)
    }

    fn expect_str(&mut self, expected: &[u8]) -> Result<(), RunError> {
        let actual = self.read_str()?;
        if actual != expected {
            return Err(RunError::Build(format!(
                "malformed NAR: expected token '{}', got '{}'",
                String::from_utf8_lossy(expected),
                String::from_utf8_lossy(actual)
            )));
        }
        Ok(())
    }

    fn parse_node(&mut self, depth: usize) -> Result<NarNode<'a>, RunError> {
        if depth > MAX_NAR_DEPTH {
            return Err(RunError::Build(format!("malformed NAR: directory nesting exceeded {MAX_NAR_DEPTH}")));
        }
        self.node_count = self.node_count.saturating_add(1);
        if self.node_count > MAX_NAR_NODES {
            return Err(RunError::Build(format!("malformed NAR: node count exceeded {MAX_NAR_NODES}")));
        }
        self.expect_str(b"(")?;
        self.expect_str(b"type")?;
        let kind = self.read_str()?;
        let node = match kind {
            b"regular" => {
                let mut next = self.read_str()?;
                let executable = if next == b"executable" {
                    self.expect_str(b"")?;
                    next = self.read_str()?;
                    true
                } else {
                    false
                };
                if next != b"contents" {
                    return Err(RunError::Build("malformed NAR: regular node missing 'contents'".to_string()));
                }
                let contents = self.read_str()?;
                self.expect_str(b")")?;
                NarNode::Regular { executable, contents }
            }
            b"symlink" => {
                self.expect_str(b"target")?;
                let target = self.read_str()?;
                if target.is_empty() || target.contains(&0) {
                    return Err(RunError::Build("malformed NAR: invalid symlink target".to_string()));
                }
                self.expect_str(b")")?;
                NarNode::Symlink { target }
            }
            b"directory" => {
                let mut entries: Vec<(&'a [u8], NarNode<'a>)> = Vec::new();
                let mut prev_name: Option<&'a [u8]> = None;
                loop {
                    let token = self.read_str()?;
                    if token == b")" {
                        break;
                    }
                    if token != b"entry" {
                        return Err(RunError::Build("malformed NAR: expected 'entry' or ')' in directory".to_string()));
                    }
                    self.expect_str(b"(")?;
                    self.expect_str(b"name")?;
                    let name = self.read_str()?;
                    validate_nar_entry_name(name)?;
                    if let Some(prev) = prev_name
                        && name <= prev
                    {
                        return Err(RunError::Build(
                            "malformed NAR: directory entries are not strictly sorted".to_string(),
                        ));
                    }
                    prev_name = Some(name);
                    self.expect_str(b"node")?;
                    let child = self.parse_node(depth.saturating_add(1))?;
                    self.expect_str(b")")?;
                    entries.push((name, child));
                }
                NarNode::Directory { entries }
            }
            other => {
                return Err(RunError::Build(format!(
                    "malformed NAR: unsupported node type '{}'",
                    String::from_utf8_lossy(other)
                )));
            }
        };
        Ok(node)
    }
}

fn validate_nar_entry_name(name: &[u8]) -> Result<(), RunError> {
    if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') || name.contains(&0) {
        return Err(RunError::Build(format!(
            "malformed NAR: unsafe directory entry name '{}'",
            String::from_utf8_lossy(name)
        )));
    }
    Ok(())
}

fn parse_canonical_nar(bytes: &[u8]) -> Result<NarNode<'_>, RunError> {
    let mut cursor = NarCursor::new(bytes);
    cursor.expect_str(NAR_MAGIC)?;
    let root = cursor.parse_node(0)?;
    if cursor.offset != bytes.len() {
        return Err(RunError::Build(format!(
            "malformed NAR: {} trailing bytes after root node",
            bytes.len().saturating_sub(cursor.offset)
        )));
    }
    Ok(root)
}

fn materialize_canonical_nar(nar_bytes: &[u8], store_output_dir: &Path, basename: &str) -> Result<PathBuf, RunError> {
    let root_node = parse_canonical_nar(nar_bytes)?;
    fs::create_dir_all(store_output_dir).map_err(|err| {
        RunError::Build(format!("creating store directory {} for p2p output: {err}", store_output_dir.display()))
    })?;

    let final_path = store_output_dir.join(basename);
    if fs::symlink_metadata(&final_path).is_ok() {
        return Ok(final_path);
    }

    let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let stage_path = store_output_dir.join(format!(".p2p-stage-{}-{seq}-{basename}", std::process::id()));
    if let Err(err) = write_nar_node(&root_node, &stage_path) {
        cleanup_stage_path(&stage_path);
        return Err(err);
    }
    if let Err(err) = set_canonical_permissions(&root_node, &stage_path) {
        cleanup_stage_path(&stage_path);
        return Err(err);
    }

    match fs::rename(&stage_path, &final_path) {
        Ok(()) => Ok(final_path),
        Err(err) => {
            cleanup_stage_path(&stage_path);
            if fs::symlink_metadata(&final_path).is_ok() {
                Ok(final_path)
            } else {
                Err(RunError::Build(format!(
                    "atomically materializing p2p output {}: {err}",
                    final_path.display()
                )))
            }
        }
    }
}

fn write_nar_node(node: &NarNode<'_>, dest: &Path) -> Result<(), RunError> {
    match node {
        NarNode::Regular { contents, .. } => {
            let mut file = fs::File::create(dest)
                .map_err(|err| RunError::Build(format!("creating materialized file {}: {err}", dest.display())))?;
            file.write_all(contents)
                .map_err(|err| RunError::Build(format!("writing materialized file {}: {err}", dest.display())))?;
            file.sync_all()
                .map_err(|err| RunError::Build(format!("syncing materialized file {}: {err}", dest.display())))?;
            Ok(())
        }
        NarNode::Symlink { target } => {
            let target_path = Path::new(OsStr::from_bytes(target));
            symlink(target_path, dest)
                .map_err(|err| RunError::Build(format!("creating materialized symlink {}: {err}", dest.display())))?;
            Ok(())
        }
        NarNode::Directory { entries } => {
            fs::create_dir(dest)
                .map_err(|err| RunError::Build(format!("creating materialized directory {}: {err}", dest.display())))?;
            for (name, child) in entries {
                let child_path = dest.join(OsStr::from_bytes(name));
                write_nar_node(child, &child_path)?;
            }
            Ok(())
        }
    }
}

fn set_canonical_permissions(node: &NarNode<'_>, dest: &Path) -> Result<(), RunError> {
    match node {
        NarNode::Regular { executable, .. } => {
            let mode = if *executable { 0o555 } else { 0o444 };
            fs::set_permissions(dest, fs::Permissions::from_mode(mode))
                .map_err(|err| RunError::Build(format!("setting permissions on {}: {err}", dest.display())))?;
            Ok(())
        }
        NarNode::Symlink { .. } => Ok(()),
        NarNode::Directory { entries } => {
            for (name, child) in entries {
                let child_path = dest.join(OsStr::from_bytes(name));
                set_canonical_permissions(child, &child_path)?;
            }
            fs::set_permissions(dest, fs::Permissions::from_mode(0o555))
                .map_err(|err| RunError::Build(format!("setting directory permissions on {}: {err}", dest.display())))?;
            Ok(())
        }
    }
}

fn cleanup_stage_path(path: &Path) {
    make_tree_writable(path);
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_dir() {
            let _ = fs::remove_dir_all(path);
        } else {
            let _ = fs::remove_file(path);
        }
    }
}

fn make_tree_writable(path: &Path) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_symlink() {
        return;
    }
    if meta.is_dir() {
        let mode = meta.permissions().mode();
        if mode & 0o700 != 0o700 {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode | 0o700));
        }
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                make_tree_writable(&entry.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::BufRead;
    use std::io::BufReader;
    use std::os::unix::net::UnixListener;
    use std::thread;

    use super::*;

    fn write_nar_str(out: &mut Vec<u8>, data: &[u8]) {
        let pad = (8 - (data.len() % 8)) % 8;
        out.extend_from_slice(&(data.len() as u64).to_le_bytes());
        out.extend_from_slice(data);
        out.resize(out.len() + pad, 0);
    }

    fn encode_regular_nar(contents: &[u8], executable: bool) -> Vec<u8> {
        let mut out = Vec::new();
        write_nar_str(&mut out, NAR_MAGIC);
        write_nar_str(&mut out, b"(");
        write_nar_str(&mut out, b"type");
        write_nar_str(&mut out, b"regular");
        if executable {
            write_nar_str(&mut out, b"executable");
            write_nar_str(&mut out, b"");
        }
        write_nar_str(&mut out, b"contents");
        write_nar_str(&mut out, contents);
        write_nar_str(&mut out, b")");
        out
    }

    fn encode_dir_nar() -> Vec<u8> {
        let mut out = Vec::new();
        write_nar_str(&mut out, NAR_MAGIC);
        write_nar_str(&mut out, b"(");
        write_nar_str(&mut out, b"type");
        write_nar_str(&mut out, b"directory");

        // Entry 1: bin/hello (executable)
        write_nar_str(&mut out, b"entry");
        write_nar_str(&mut out, b"(");
        write_nar_str(&mut out, b"name");
        write_nar_str(&mut out, b"bin");
        write_nar_str(&mut out, b"node");
        write_nar_str(&mut out, b"(");
        write_nar_str(&mut out, b"type");
        write_nar_str(&mut out, b"directory");
        write_nar_str(&mut out, b"entry");
        write_nar_str(&mut out, b"(");
        write_nar_str(&mut out, b"name");
        write_nar_str(&mut out, b"hello");
        write_nar_str(&mut out, b"node");
        write_nar_str(&mut out, b"(");
        write_nar_str(&mut out, b"type");
        write_nar_str(&mut out, b"regular");
        write_nar_str(&mut out, b"executable");
        write_nar_str(&mut out, b"");
        write_nar_str(&mut out, b"contents");
        write_nar_str(&mut out, b"#!/bin/sh\necho hi\n");
        write_nar_str(&mut out, b")");
        write_nar_str(&mut out, b")");
        write_nar_str(&mut out, b")");
        write_nar_str(&mut out, b")");

        // Entry 2: link -> bin/hello
        write_nar_str(&mut out, b"entry");
        write_nar_str(&mut out, b"(");
        write_nar_str(&mut out, b"name");
        write_nar_str(&mut out, b"link");
        write_nar_str(&mut out, b"node");
        write_nar_str(&mut out, b"(");
        write_nar_str(&mut out, b"type");
        write_nar_str(&mut out, b"symlink");
        write_nar_str(&mut out, b"target");
        write_nar_str(&mut out, b"bin/hello");
        write_nar_str(&mut out, b")");
        write_nar_str(&mut out, b")");

        // Entry 3: readme.txt
        write_nar_str(&mut out, b"entry");
        write_nar_str(&mut out, b"(");
        write_nar_str(&mut out, b"name");
        write_nar_str(&mut out, b"readme.txt");
        write_nar_str(&mut out, b"node");
        write_nar_str(&mut out, b"(");
        write_nar_str(&mut out, b"type");
        write_nar_str(&mut out, b"regular");
        write_nar_str(&mut out, b"contents");
        write_nar_str(&mut out, b"p2p directory nar\n");
        write_nar_str(&mut out, b")");
        write_nar_str(&mut out, b")");

        write_nar_str(&mut out, b")");
        out
    }

    fn spawn_mock_pool_daemon(
        socket_path: PathBuf,
        responses: Vec<serde_json::Value>,
    ) -> thread::JoinHandle<Vec<serde_json::Value>> {
        let listener = UnixListener::bind(&socket_path).expect("bind mock pool unix socket");
        thread::spawn(move || {
            let mut recorded = Vec::new();
            for response in responses {
                let (mut stream, _) = listener.accept().expect("accept client");
                let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
                let mut line = String::new();
                reader.read_line(&mut line).expect("read request line");
                let parsed: serde_json::Value = serde_json::from_str(line.trim()).expect("parse request json");
                recorded.push(parsed);
                let mut out = serde_json::to_vec(&response).expect("encode response json");
                out.push(b'\n');
                stream.write_all(&out).expect("write response");
                stream.flush().expect("flush response");
            }
            recorded
        })
    }

    #[test]
    fn always_mode_materializes_file_and_directory_nars_over_unix_socket() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ncl = tmp.path().join("demo.ncl");
        let ncl_bytes = b"{ name = \"demo\", builder = \"/bin/sh\" }\n";
        fs::write(&ncl, ncl_bytes).expect("write ncl");
        let expected_drv_hash = blake3::hash(ncl_bytes).to_hex().to_string();
        let store_dir = tmp.path().join("store");

        // 1. Single regular file NAR
        let file_nar = encode_regular_nar(b"hello from p2p pool\n", false);
        let file_digest = blake3::hash(&file_nar).to_hex().to_string();
        let file_sock = tmp.path().join("pool-file.sock");
        let server = spawn_mock_pool_daemon(
            file_sock.clone(),
            vec![serde_json::json!({
                "kind": "build_dispatched",
                "drv_hash": expected_drv_hash,
                "drv_path": ncl.display().to_string(),
                "output_path": "/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-demo-file",
                "blake3_digest": file_digest,
                "verified_builders": ["aspen1", "aspen2"],
                "nar_bytes_len": file_nar.len(),
                "nar_bytes": file_nar,
            })],
        );

        let report = try_p2p_pool_offload(P2pOffloadMode::Always, &file_sock, &ncl, &store_dir)
            .expect("always offload file NAR")
            .expect("report present");
        let requests = server.join().expect("join mock server");
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["kind"], "build_dispatch");
        assert_eq!(requests[0]["include_nar_bytes"], true);
        assert_eq!(requests[0]["drv_hash"], expected_drv_hash);

        assert_eq!(report.schema, P2P_BUILD_REPORT_SCHEMA);
        assert_eq!(report.verified_builders, vec!["aspen1", "aspen2"]);
        let materialized_file = PathBuf::from(&report.materialized_path);
        assert_eq!(fs::read(&materialized_file).expect("read materialized file"), b"hello from p2p pool\n");
        assert_eq!(fs::metadata(&materialized_file).expect("stat").permissions().mode() & 0o777, 0o444);

        // 2. Directory + executable + symlink NAR
        let dir_nar = encode_dir_nar();
        let dir_digest = blake3::hash(&dir_nar).to_hex().to_string();
        let dir_sock = tmp.path().join("pool-dir.sock");
        let server = spawn_mock_pool_daemon(
            dir_sock.clone(),
            vec![serde_json::json!({
                "kind": "build_dispatched",
                "drv_hash": expected_drv_hash,
                "drv_path": ncl.display().to_string(),
                "output_path": "/mantle/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-demo-dir",
                "blake3_digest": dir_digest,
                "verified_builders": ["aspen1", "aspen2"],
                "nar_bytes_len": dir_nar.len(),
                "nar_bytes": dir_nar,
            })],
        );

        let dir_report = try_p2p_pool_offload(P2pOffloadMode::Always, &dir_sock, &ncl, &store_dir)
            .expect("always offload dir NAR")
            .expect("dir report present");
        server.join().expect("join dir mock server");

        let dir_root = PathBuf::from(&dir_report.materialized_path);
        assert_eq!(fs::read(dir_root.join("readme.txt")).expect("read readme"), b"p2p directory nar\n");
        let bin_meta = fs::metadata(dir_root.join("bin/hello")).expect("stat bin/hello");
        assert_eq!(bin_meta.permissions().mode() & 0o777, 0o555);
        assert_eq!(fs::read_link(dir_root.join("link")).expect("readlink"), PathBuf::from("bin/hello"));
        cleanup_stage_path(&store_dir);
    }

    #[test]
    fn auto_mode_falls_back_when_socket_absent_or_under_quorum_and_offloads_when_ready() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ncl = tmp.path().join("auto.ncl");
        fs::write(&ncl, b"{ name = \"auto\" }\n").expect("write ncl");
        let store_dir = tmp.path().join("store");

        // Missing socket -> silent fallback Ok(None)
        let missing = tmp.path().join("does-not-exist.sock");
        assert_eq!(try_p2p_pool_offload(P2pOffloadMode::Auto, &missing, &ncl, &store_dir).unwrap(), None);

        // Only 1 reachable peer -> silent fallback Ok(None)
        let one_peer_sock = tmp.path().join("one-peer.sock");
        let server = spawn_mock_pool_daemon(
            one_peer_sock.clone(),
            vec![serde_json::json!({
                "kind": "pool_status",
                "active_peers": [
                    { "builder_id": "aspen1", "endpoint_id": "ep1", "quarantined": false, "reachable": true },
                    { "builder_id": "aspen2", "endpoint_id": "ep2", "quarantined": false, "reachable": false },
                    { "builder_id": "aspen3", "endpoint_id": "ep3", "quarantined": true, "reachable": true }
                ]
            })],
        );
        assert_eq!(try_p2p_pool_offload(P2pOffloadMode::Auto, &one_peer_sock, &ncl, &store_dir).unwrap(), None);
        server.join().expect("join one-peer server");

        // 2 distinct reachable peers -> offloads cleanly
        let nar = encode_regular_nar(b"auto offloaded\n", true);
        let digest = blake3::hash(&nar).to_hex().to_string();
        let ready_sock = tmp.path().join("ready-pool.sock");
        let server = spawn_mock_pool_daemon(
            ready_sock.clone(),
            vec![
                serde_json::json!({
                    "kind": "pool_status",
                    "active_peers": [
                        { "builder_id": "aspen1", "endpoint_id": "ep1", "quarantined": false, "reachable": true },
                        { "builder_id": "aspen2", "endpoint_id": "ep2", "quarantined": false, "reachable": true }
                    ]
                }),
                serde_json::json!({
                    "kind": "build_dispatched",
                    "drv_hash": blake3::hash(b"{ name = \"auto\" }\n").to_hex().to_string(),
                    "drv_path": ncl.display().to_string(),
                    "output_path": "/mantle/store/cccccccccccccccccccccccccccccccc-auto-out",
                    "blake3_digest": digest,
                    "verified_builders": ["aspen1", "aspen2"],
                    "nar_bytes_len": nar.len(),
                    "nar_bytes": nar,
                }),
            ],
        );
        let report = try_p2p_pool_offload(P2pOffloadMode::Auto, &ready_sock, &ncl, &store_dir)
            .expect("auto offload succeeds")
            .expect("auto offload returns report");
        let requests = server.join().expect("join ready server");
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0]["kind"], "pool_status");
        assert_eq!(requests[1]["kind"], "build_dispatch");
        assert_eq!(fs::read(&report.materialized_path).expect("read auto output"), b"auto offloaded\n");
        cleanup_stage_path(&store_dir);
    }

    #[test]
    fn fail_closed_on_blake3_mismatch_empty_builders_or_malformed_nar() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let ncl = tmp.path().join("bad.ncl");
        fs::write(&ncl, b"{ name = \"bad\" }\n").expect("write ncl");
        let store_dir = tmp.path().join("store");

        // 1. BLAKE3 mismatch
        let nar = encode_regular_nar(b"real bytes", false);
        let sock_hash = tmp.path().join("bad-hash.sock");
        let server = spawn_mock_pool_daemon(
            sock_hash.clone(),
            vec![serde_json::json!({
                "kind": "build_dispatched",
                "output_path": "/mantle/store/dddddddddddddddddddddddddddddddd-bad-hash",
                "blake3_digest": "0".repeat(64),
                "verified_builders": ["aspen1", "aspen2"],
                "nar_bytes_len": nar.len(),
                "nar_bytes": nar,
            })],
        );
        let err = try_p2p_pool_offload(P2pOffloadMode::Always, &sock_hash, &ncl, &store_dir).unwrap_err();
        server.join().expect("join bad-hash server");
        assert!(err.to_string().contains("BLAKE3 mismatch"), "{err}");

        // 2. Empty verified_builders
        let digest = blake3::hash(&nar).to_hex().to_string();
        let sock_empty = tmp.path().join("empty-builders.sock");
        let server = spawn_mock_pool_daemon(
            sock_empty.clone(),
            vec![serde_json::json!({
                "kind": "build_dispatched",
                "output_path": "/mantle/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-empty",
                "blake3_digest": digest,
                "verified_builders": [],
                "nar_bytes_len": nar.len(),
                "nar_bytes": nar,
            })],
        );
        let err = try_p2p_pool_offload(P2pOffloadMode::Always, &sock_empty, &ncl, &store_dir).unwrap_err();
        server.join().expect("join empty-builders server");
        assert!(err.to_string().contains("verified_builders is empty"), "{err}");

        // 3. Malformed NAR (valid BLAKE3 digest, garbage NAR payload)
        let garbage = b"not-a-valid-nar-stream".to_vec();
        let garbage_digest = blake3::hash(&garbage).to_hex().to_string();
        let sock_nar = tmp.path().join("bad-nar.sock");
        let server = spawn_mock_pool_daemon(
            sock_nar.clone(),
            vec![serde_json::json!({
                "kind": "build_dispatched",
                "output_path": "/mantle/store/ffffffffffffffffffffffffffffffff-bad-nar",
                "blake3_digest": garbage_digest,
                "verified_builders": ["aspen1", "aspen2"],
                "nar_bytes_len": garbage.len(),
                "nar_bytes": garbage,
            })],
        );
        let err = try_p2p_pool_offload(P2pOffloadMode::Always, &sock_nar, &ncl, &store_dir).unwrap_err();
        server.join().expect("join bad-nar server");
        assert!(err.to_string().contains("malformed NAR"), "{err}");
        assert!(!store_dir.join("ffffffffffffffffffffffffffffffff-bad-nar").exists());
    }

    #[test]
    fn cli_parses_p2p_offload_and_pool_socket_flags_with_defaults() {
        use clap::Parser;

        let parse_with_large_stack = |argv: Vec<String>| {
            thread::Builder::new()
                .stack_size(crate::command_input::test_support::CLI_PARSE_TEST_STACK_BYTES)
                .spawn(move || crate::cli::Args::try_parse_from(argv))
                .expect("spawn CLI parser test thread")
                .join()
                .expect("join CLI parser test thread")
                .expect("parse CLI args")
        };

        let default_args = parse_with_large_stack(
            ["mantle", "build", "demo.ncl"].into_iter().map(ToOwned::to_owned).collect(),
        );
        match default_args.command {
            crate::cli::Command::Build {
                p2p_offload,
                p2p_pool_socket,
                ..
            } => {
                assert_eq!(p2p_offload, P2pOffloadMode::Never);
                assert_eq!(p2p_pool_socket, PathBuf::from(DEFAULT_P2P_POOL_SOCKET));
            }
            other => panic!("expected Build command, got {other:?}"),
        }

        let explicit_args = parse_with_large_stack(
            [
                "mantle",
                "--json",
                "build",
                "--p2p-offload=auto",
                "--p2p-pool-socket=/tmp/custom-pool.sock",
                "demo.ncl",
            ]
            .into_iter()
            .map(ToOwned::to_owned)
            .collect(),
        );
        assert!(explicit_args.json);
        match explicit_args.command {
            crate::cli::Command::Build {
                p2p_offload,
                p2p_pool_socket,
                ..
            } => {
                assert_eq!(p2p_offload, P2pOffloadMode::Auto);
                assert_eq!(p2p_pool_socket, PathBuf::from("/tmp/custom-pool.sock"));
            }
            other => panic!("expected Build command, got {other:?}"),
        }
    }
}
