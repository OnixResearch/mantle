#![forbid(unsafe_code)]
//! Imperative CLI shell for `mantle receipt {append, verify, lineage}` backed by Aspen CAS
//! (`/v1/cas/objects/<b3>`) and the pure-core Merkle receipt log in
//! `crunch_store::ca_receipt_log`.

use std::fs;
use std::io::Write;
use std::net::SocketAddr;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;
use std::str::FromStr;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use clap::Parser;
use clap::Subcommand;
use crunch_rust_cache::cas_server::CasHttpClient;
use crunch_rust_cache::load_ucan_token_from_env;
use crunch_rust_cache_core::cas_http::CasObjectId;
use crunch_rust_cache_core::cas_http::MAX_CAS_OBJECT_BYTES;
use crunch_rust_cache_core::cas_http::parse_peer_http_endpoint;
use crunch_store::ca_receipt_log::CaReceiptChainState;
use crunch_store::ca_receipt_log::CaReceiptError;
use crunch_store::ca_receipt_log::CaReceiptKind;
use crunch_store::ca_receipt_log::CaReceiptNode;
use crunch_store::ca_receipt_log::CaReceiptNodeFields;
use crunch_store::ca_receipt_log::DEFAULT_RECEIPT_CHAIN_MAX_DEPTH;
use crunch_store::ca_receipt_log::decode_receipt_node_cas_bytes;
use crunch_store::ca_receipt_log::encode_receipt_node_cas_bytes;
use crunch_store::ca_receipt_log::export_valence_lineage;
use crunch_store::ca_receipt_log::verify_receipt_chain;
use serde::Deserialize;
use serde::Serialize;

use crate::errors::RunError;

/// Schema identifier for `mantle receipt append` JSON output.
pub const CA_RECEIPT_APPEND_OUTPUT_SCHEMA_V1: &str = "mantle.ca-receipt-append.v1";
/// Schema identifier for `mantle receipt verify` JSON output.
pub const CA_RECEIPT_VERIFY_OUTPUT_SCHEMA_V1: &str = "mantle.ca-receipt-verify.v1";

const MAX_CHAIN_FILE_BYTES: u64 = 64 * 1024 * 1024;
const CA_RECEIPT_SUBCOMMANDS: [&str; 3] = ["append", "verify", "lineage"];

#[derive(Debug, Parser)]
#[command(name = "mantle receipt", about = "CA Merkle receipt logs and Valence lineage")]
struct CaReceiptCli {
    /// Emit machine-readable JSON output.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    action: CaReceiptSubcommand,
}

#[derive(Debug, Subcommand)]
enum CaReceiptSubcommand {
    /// Append a new receipt node to the CA Merkle receipt log and optionally push to Aspen CAS.
    Append {
        /// Receipt event kind: deploy|ratchet|quorum|eval|build|sync.
        #[arg(long)]
        kind: String,

        /// Originating host identifier.
        #[arg(long)]
        host: String,

        /// Path to the receipt payload file to hash and upload.
        #[arg(long = "payload-file")]
        payload_file: PathBuf,

        /// Optional short human-readable summary.
        #[arg(long, default_value = "")]
        summary: String,

        /// Optional local chain index file updated atomically after CAS push.
        #[arg(long = "chain-file")]
        chain_file: Option<PathBuf>,

        /// Optional Aspen CAS HTTP base URL (e.g. http://127.0.0.1:7780).
        #[arg(long = "cas-url")]
        cas_url: Option<String>,
    },
    /// Pull and cryptographically verify a full Merkle receipt chain from Aspen CAS.
    Verify {
        /// Head receipt node 64-hex BLAKE3 digest.
        #[arg(long)]
        head: String,

        /// Aspen CAS HTTP base URL (e.g. http://127.0.0.1:7780).
        #[arg(long = "cas-url")]
        cas_url: String,

        /// Maximum chain traversal depth before failing closed.
        #[arg(long = "max-depth", default_value_t = DEFAULT_RECEIPT_CHAIN_MAX_DEPTH)]
        max_depth: usize,
    },
    /// Verify a Merkle receipt chain from Aspen CAS and emit Valence-compatible lineage JSON.
    Lineage {
        /// Head receipt node 64-hex BLAKE3 digest.
        #[arg(long)]
        head: String,

        /// Aspen CAS HTTP base URL (e.g. http://127.0.0.1:7780).
        #[arg(long = "cas-url")]
        cas_url: String,

        /// Maximum chain traversal depth before failing closed.
        #[arg(long = "max-depth", default_value_t = DEFAULT_RECEIPT_CHAIN_MAX_DEPTH)]
        max_depth: usize,
    },
}

/// Request parameters for [`execute_append_receipt`].
#[derive(Debug, Clone)]
pub struct AppendReceiptRequest<'a> {
    pub kind: CaReceiptKind,
    pub host: &'a str,
    pub payload_file: &'a Path,
    pub summary: &'a str,
    pub chain_file: Option<&'a Path>,
    pub cas_url: Option<&'a str>,
    pub timestamp_ms: u64,
}

/// Structured output emitted by `mantle receipt append`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppendReceiptOutput {
    pub schema: String,
    pub status: String,
    pub node_digest: String,
    pub parent_digest: Option<String>,
    pub payload_digest: String,
    pub payload_bytes: u64,
    pub seq: u64,
    pub kind: CaReceiptKind,
    pub host: String,
    pub timestamp_ms: u64,
    pub summary: String,
    pub cas_pushed: bool,
    pub cas_url: Option<String>,
    pub chain_file: Option<String>,
    pub node: CaReceiptNode,
}

/// Request parameters for [`execute_verify_receipt`] and [`execute_lineage_receipt`].
#[derive(Debug, Clone)]
pub struct VerifyReceiptRequest<'a> {
    pub head_digest: &'a str,
    pub cas_url: &'a str,
    pub max_depth: usize,
}

/// Structured output emitted by `mantle receipt verify`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyReceiptOutput {
    pub schema: String,
    pub verified: bool,
    pub head_digest: String,
    pub genesis_digest: String,
    pub chain_len: usize,
    pub head_seq: u64,
    pub cas_url: String,
    pub nodes: Vec<CaReceiptNode>,
}

/// Fast-path dispatcher for `mantle receipt {append, verify, lineage}`.
///
/// Returns `None` for any non-matching command (including `mantle receipt bundle ...` and
/// `mantle receipt --help`) so existing `clap` routing handles them without change.
pub(crate) fn try_dispatch_ca_receipt_cli() -> Option<ExitCode> {
    let raw_args: Vec<String> =
        std::env::args_os().skip(1).map(|arg| arg.into_string().ok()).collect::<Option<Vec<_>>>()?;
    try_dispatch_ca_receipt_args(&raw_args)
}

fn try_dispatch_ca_receipt_args(raw_args: &[String]) -> Option<ExitCode> {
    let mut idx = 0usize;
    let mut is_leading_json = false;
    while let Some(tok) = raw_args.get(idx).map(String::as_str) {
        if tok == "--json" {
            is_leading_json = true;
            idx += 1;
            continue;
        }
        break;
    }

    if raw_args.get(idx).map(String::as_str) != Some("receipt") {
        return None;
    }
    let subcmd = raw_args.get(idx + 1).map(String::as_str)?;
    if !CA_RECEIPT_SUBCOMMANDS.contains(&subcmd) {
        return None;
    }

    let mut parse_argv = Vec::with_capacity(raw_args.len() + 2);
    parse_argv.push("mantle receipt".to_string());
    if is_leading_json {
        parse_argv.push("--json".to_string());
    }
    parse_argv.extend(raw_args[idx + 1..].iter().cloned());

    let parsed = match CaReceiptCli::try_parse_from(parse_argv) {
        Ok(cli) => cli,
        Err(err) => {
            let exit_code = if err.use_stderr() {
                eprint!("{err}");
                ExitCode::from(2)
            } else {
                print!("{err}");
                ExitCode::SUCCESS
            };
            return Some(exit_code);
        }
    };

    Some(run_parsed_ca_receipt_cli(parsed))
}

fn run_parsed_ca_receipt_cli(cli: CaReceiptCli) -> ExitCode {
    let is_json = cli.json;
    let result = match cli.action {
        CaReceiptSubcommand::Append {
            kind,
            host,
            payload_file,
            summary,
            chain_file,
            cas_url,
        } => run_append_action(&kind, &host, &payload_file, &summary, chain_file.as_deref(), cas_url.as_deref()),
        CaReceiptSubcommand::Verify {
            head,
            cas_url,
            max_depth,
        } => run_verify_action(&head, &cas_url, max_depth, is_json),
        CaReceiptSubcommand::Lineage {
            head,
            cas_url,
            max_depth,
        } => run_lineage_action(&head, &cas_url, max_depth),
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            if is_json {
                eprintln!("{}", err.format_json());
            } else {
                eprintln!("error: {}", err.message());
            }
            err.exit_code()
        }
    }
}

fn run_append_action(
    kind_raw: &str,
    host: &str,
    payload_file: &Path,
    summary: &str,
    chain_file: Option<&Path>,
    cas_url: Option<&str>,
) -> Result<(), RunError> {
    let kind = CaReceiptKind::from_str(kind_raw).map_err(|err| RunError::Build(err.to_string()))?;
    let req = AppendReceiptRequest {
        kind,
        host,
        payload_file,
        summary,
        chain_file,
        cas_url,
        timestamp_ms: now_epoch_ms(),
    };
    let out = execute_append_receipt(&req)?;
    let rendered = serde_json::to_string_pretty(&out)
        .map_err(|err| RunError::Internal(format!("serialize append JSON: {err}")))?;
    println!("{rendered}");
    Ok(())
}

fn run_verify_action(head: &str, cas_url: &str, max_depth: usize, is_json: bool) -> Result<(), RunError> {
    let req = VerifyReceiptRequest {
        head_digest: head,
        cas_url,
        max_depth,
    };
    let out = execute_verify_receipt(&req)?;
    if is_json {
        let rendered = serde_json::to_string_pretty(&out)
            .map_err(|err| RunError::Internal(format!("serialize verify JSON: {err}")))?;
        println!("{rendered}");
    } else {
        println!(
            "verified receipt chain head={} genesis={} len={} seq={}",
            out.head_digest, out.genesis_digest, out.chain_len, out.head_seq
        );
    }
    Ok(())
}

fn run_lineage_action(head: &str, cas_url: &str, max_depth: usize) -> Result<(), RunError> {
    let req = VerifyReceiptRequest {
        head_digest: head,
        cas_url,
        max_depth,
    };
    let lineage = execute_lineage_receipt(&req)?;
    let rendered = serde_json::to_string_pretty(&lineage)
        .map_err(|err| RunError::Internal(format!("serialize lineage JSON: {err}")))?;
    println!("{rendered}");
    Ok(())
}

/// Append a receipt node from `req.payload_file`, optionally push payload + node blobs to Aspen
/// CAS, and atomically update `req.chain_file` when provided.
pub fn execute_append_receipt(req: &AppendReceiptRequest<'_>) -> Result<AppendReceiptOutput, RunError> {
    let payload_bytes = read_bounded_payload(req.payload_file)?;
    let payload_digest = blake3::hash(&payload_bytes).to_hex().to_string();
    let payload_len =
        u64::try_from(payload_bytes.len()).map_err(|_| RunError::Build("payload byte length overflow".to_string()))?;

    let mut existing_state = match req.chain_file {
        Some(path) => read_optional_chain_state(path)?,
        None => None,
    };

    let (seq, parent_digest) = match existing_state.as_ref() {
        Some(state) => {
            let (next_seq, parent) = state.next_link().map_err(|err| RunError::Build(err.to_string()))?;
            (next_seq, Some(parent))
        }
        None => (1, None),
    };

    let node = CaReceiptNode::new(CaReceiptNodeFields {
        seq,
        kind: req.kind,
        host: req.host,
        timestamp_ms: req.timestamp_ms,
        parent_digest: parent_digest.as_deref(),
        payload_digest: &payload_digest,
        payload_bytes: payload_len,
        summary: req.summary,
    })
    .map_err(|err| RunError::Build(err.to_string()))?;

    let node_cas_bytes = encode_receipt_node_cas_bytes(&node).map_err(|err| RunError::Build(err.to_string()))?;

    let is_cas_pushed = if let Some(cas_url) = req.cas_url {
        let addr = parse_cas_http_url(cas_url)?;
        let mut client = CasHttpClient::default();
        if let Some(ucan_token) =
            load_ucan_token_from_env().map_err(|err| RunError::Build(format!("loading UCAN token from env: {err}")))?
        {
            client = client.with_ucan_token(ucan_token);
        }
        let payload_id = CasObjectId::parse(&payload_digest)
            .map_err(|err| RunError::Build(format!("invalid payload object id: {err}")))?;
        let node_id = CasObjectId::parse(&node.node_digest)
            .map_err(|err| RunError::Build(format!("invalid node object id: {err}")))?;
        client
            .put_object(addr, &payload_id, &payload_bytes)
            .map_err(|err| RunError::Build(format!("push receipt payload {payload_digest} to {cas_url}: {err}")))?;
        client
            .put_object(addr, &node_id, &node_cas_bytes)
            .map_err(|err| RunError::Build(format!("push receipt node {} to {cas_url}: {err}", node.node_digest)))?;
        true
    } else {
        false
    };

    if let Some(chain_path) = req.chain_file {
        let updated_state = match existing_state.take() {
            Some(mut state) => {
                state.append_next(node.clone()).map_err(|err| RunError::Build(err.to_string()))?;
                state
            }
            None => CaReceiptChainState::from_genesis(node.clone()).map_err(|err| RunError::Build(err.to_string()))?,
        };
        write_chain_state_atomic(chain_path, &updated_state)?;
    }

    Ok(AppendReceiptOutput {
        schema: CA_RECEIPT_APPEND_OUTPUT_SCHEMA_V1.to_string(),
        status: "appended".to_string(),
        node_digest: node.node_digest.clone(),
        parent_digest: node.parent_digest.clone(),
        payload_digest: node.payload_digest.clone(),
        payload_bytes: node.payload_bytes,
        seq: node.seq,
        kind: node.kind,
        host: node.host.clone(),
        timestamp_ms: node.timestamp_ms,
        summary: node.summary.clone(),
        cas_pushed: is_cas_pushed,
        cas_url: req.cas_url.map(str::to_string),
        chain_file: req.chain_file.map(|p| p.display().to_string()),
        node,
    })
}

/// Pull a full Merkle receipt chain and verify all node links and payload digests from Aspen CAS.
pub fn execute_verify_receipt(req: &VerifyReceiptRequest<'_>) -> Result<VerifyReceiptOutput, RunError> {
    let addr = parse_cas_http_url(req.cas_url)?;
    let client = CasHttpClient::default();

    let verification = verify_receipt_chain(
        req.head_digest,
        req.max_depth,
        |digest| fetch_cas_receipt_node(&client, addr, digest),
        |payload_digest| verify_cas_payload_digest(&client, addr, payload_digest),
    )
    .map_err(|err| RunError::Build(format!("receipt chain verification failed: {err}")))?;

    Ok(VerifyReceiptOutput {
        schema: CA_RECEIPT_VERIFY_OUTPUT_SCHEMA_V1.to_string(),
        verified: verification.verified,
        head_digest: verification.head_digest,
        genesis_digest: verification.genesis_digest,
        chain_len: verification.chain_len,
        head_seq: verification.head_seq,
        cas_url: req.cas_url.to_string(),
        nodes: verification.nodes,
    })
}

/// Verify a Merkle receipt chain from Aspen CAS and export a Valence-compatible lineage trace JSON.
pub fn execute_lineage_receipt(req: &VerifyReceiptRequest<'_>) -> Result<serde_json::Value, RunError> {
    let verified = execute_verify_receipt(req)?;
    Ok(export_valence_lineage(&verified.nodes))
}

fn fetch_cas_receipt_node(
    client: &CasHttpClient,
    addr: SocketAddr,
    digest: &str,
) -> Result<CaReceiptNode, CaReceiptError> {
    let id = CasObjectId::parse(digest).map_err(|_| CaReceiptError::InvalidDigest {
        field: "node_digest",
        value: digest.to_string(),
    })?;
    let bytes = match client.get_object(addr, &id) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => {
            return Err(CaReceiptError::MissingNode {
                digest: digest.to_string(),
                detail: format!("object not found at {addr}"),
            });
        }
        Err(err) => {
            return Err(CaReceiptError::MissingNode {
                digest: digest.to_string(),
                detail: err.to_string(),
            });
        }
    };
    decode_receipt_node_cas_bytes(&bytes)
}

fn verify_cas_payload_digest(
    client: &CasHttpClient,
    addr: SocketAddr,
    payload_digest: &str,
) -> Result<bool, CaReceiptError> {
    let id = CasObjectId::parse(payload_digest).map_err(|_| CaReceiptError::InvalidDigest {
        field: "payload_digest",
        value: payload_digest.to_string(),
    })?;
    match client.get_object(addr, &id) {
        Ok(Some(bytes)) => Ok(blake3::hash(&bytes).to_hex().as_str() == payload_digest),
        Ok(None) => Ok(false),
        Err(err) => Err(CaReceiptError::PayloadVerificationFailed {
            node_digest: String::new(),
            payload_digest: payload_digest.to_string(),
            detail: err.to_string(),
        }),
    }
}

fn parse_cas_http_url(cas_url: &str) -> Result<SocketAddr, RunError> {
    let trimmed = cas_url.trim();
    let normalized = if let Some(rest) = trimmed.strip_prefix("http://localhost:") {
        format!("http://127.0.0.1:{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http://localhost/") {
        format!("http://127.0.0.1/{rest}")
    } else if trimmed == "http://localhost" {
        "http://127.0.0.1".to_string()
    } else {
        trimmed.to_string()
    };
    let (addr, prefix) = parse_peer_http_endpoint(&normalized)
        .map_err(|err| RunError::Build(format!("invalid --cas-url '{cas_url}': {err}")))?;
    if !prefix.is_empty() {
        return Err(RunError::Build(format!("invalid --cas-url '{cas_url}': path prefix '{prefix}' is not supported")));
    }
    Ok(SocketAddr::V4(addr))
}

fn read_bounded_payload(path: &Path) -> Result<Vec<u8>, RunError> {
    let meta =
        fs::metadata(path).map_err(|err| RunError::Build(format!("stat payload file '{}': {err}", path.display())))?;
    let max_bytes = u64::try_from(MAX_CAS_OBJECT_BYTES).unwrap_or(u64::MAX);
    if meta.len() > max_bytes {
        return Err(RunError::Build(format!(
            "payload file '{}' ({} bytes) exceeds maximum CAS object size ({max_bytes} bytes)",
            path.display(),
            meta.len()
        )));
    }
    let bytes =
        fs::read(path).map_err(|err| RunError::Build(format!("read payload file '{}': {err}", path.display())))?;
    assert!(u64::try_from(bytes.len()).unwrap_or(u64::MAX) <= max_bytes);
    Ok(bytes)
}

fn validate_chain_path_no_traversal(path: &Path) -> Result<(), RunError> {
    if path.as_os_str().is_empty() {
        return Err(RunError::Build("chain file path must not be empty".to_string()));
    }
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(RunError::Build(format!(
            "chain file path '{}' must not contain '..' traversal segments",
            path.display()
        )));
    }
    Ok(())
}

fn read_optional_chain_state(path: &Path) -> Result<Option<CaReceiptChainState>, RunError> {
    validate_chain_path_no_traversal(path)?;
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(RunError::Build(format!("stat chain file '{}': {err}", path.display())));
        }
    };
    if meta.len() > MAX_CHAIN_FILE_BYTES {
        return Err(RunError::Build(format!(
            "chain file '{}' ({} bytes) exceeds limit ({MAX_CHAIN_FILE_BYTES} bytes)",
            path.display(),
            meta.len()
        )));
    }
    let bytes =
        fs::read(path).map_err(|err| RunError::Build(format!("read chain file '{}': {err}", path.display())))?;
    let state: CaReceiptChainState = serde_json::from_slice(&bytes)
        .map_err(|err| RunError::Build(format!("parse chain file '{}': {err}", path.display())))?;
    state.validate().map_err(|err| RunError::Build(err.to_string()))?;
    Ok(Some(state))
}

fn write_chain_state_atomic(path: &Path, state: &CaReceiptChainState) -> Result<(), RunError> {
    validate_chain_path_no_traversal(path)?;
    state.validate().map_err(|err| RunError::Build(err.to_string()))?;

    let parent_dir = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    fs::create_dir_all(parent_dir).map_err(|err| {
        RunError::Build(format!("create parent directory '{}' for chain file: {err}", parent_dir.display()))
    })?;

    let mut json_bytes = serde_json::to_vec_pretty(state)
        .map_err(|err| RunError::Internal(format!("serialize chain state JSON: {err}")))?;
    json_bytes.push(b'\n');

    let mut temp = tempfile::Builder::new()
        .prefix(".ca-receipt-chain-")
        .suffix(".tmp")
        .tempfile_in(parent_dir)
        .map_err(|err| RunError::Build(format!("create staging temp file in '{}': {err}", parent_dir.display())))?;
    temp.write_all(&json_bytes)
        .map_err(|err| RunError::Build(format!("write staging chain file for '{}': {err}", path.display())))?;
    temp.flush()
        .map_err(|err| RunError::Build(format!("flush staging chain file for '{}': {err}", path.display())))?;
    temp.as_file()
        .sync_all()
        .map_err(|err| RunError::Build(format!("sync staging chain file for '{}': {err}", path.display())))?;
    temp.persist(path)
        .map_err(|err| RunError::Build(format!("atomically persist chain file '{}': {err}", path.display())))?;
    Ok(())
}

fn now_epoch_ms() -> u64 {
    let millis = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    u64::try_from(millis).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;

    use crunch_rust_cache::cas_server::CasHttpServer;
    use crunch_store::ca_receipt_log::VALENCE_LINEAGE_TRACE_SCHEMA_V1;
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn loopback_cas_three_node_append_verify_lineage_and_tamper_rejection() {
        let _ucan_env_guard = crate::ucan_cmd::ucan_env_test_read_guard();
        let cas_dir = TempDir::new().expect("cas temp dir");
        let work_dir = TempDir::new().expect("work temp dir");

        let server = CasHttpServer::bind(SocketAddr::from(([127, 0, 0, 1], 0)), cas_dir.path().to_path_buf())
            .expect("bind loopback CAS server")
            .spawn()
            .expect("spawn loopback CAS server");
        let cas_url = format!("http://{}", server.local_addr());
        let chain_file = work_dir.path().join("receipts/chain.json");

        let p1 = work_dir.path().join("p1.json");
        let p2 = work_dir.path().join("p2.json");
        let p3 = work_dir.path().join("p3.json");
        fs::write(&p1, br#"{"step":1,"op":"deploy"}"#).expect("write p1");
        fs::write(&p2, br#"{"step":2,"op":"ratchet"}"#).expect("write p2");
        fs::write(&p3, br#"{"step":3,"op":"sync"}"#).expect("write p3");

        let out1 = execute_append_receipt(&AppendReceiptRequest {
            kind: CaReceiptKind::Deploy,
            host: "aspen2",
            payload_file: &p1,
            summary: "genesis deploy",
            chain_file: Some(&chain_file),
            cas_url: Some(&cas_url),
            timestamp_ms: 1_700_000_001_000,
        })
        .expect("append genesis");
        assert_eq!(out1.seq, 1);
        assert!(out1.parent_digest.is_none());
        assert!(out1.cas_pushed);

        let out2 = execute_append_receipt(&AppendReceiptRequest {
            kind: CaReceiptKind::Ratchet,
            host: "aspen2",
            payload_file: &p2,
            summary: "ratchet pass",
            chain_file: Some(&chain_file),
            cas_url: Some(&cas_url),
            timestamp_ms: 1_700_000_002_000,
        })
        .expect("append node 2");
        assert_eq!(out2.seq, 2);
        assert_eq!(out2.parent_digest.as_deref(), Some(out1.node_digest.as_str()));

        let out3 = execute_append_receipt(&AppendReceiptRequest {
            kind: CaReceiptKind::Sync,
            host: "aspen3",
            payload_file: &p3,
            summary: "failover sync",
            chain_file: Some(&chain_file),
            cas_url: Some(&cas_url),
            timestamp_ms: 1_700_000_003_000,
        })
        .expect("append node 3");
        assert_eq!(out3.seq, 3);
        assert_eq!(out3.parent_digest.as_deref(), Some(out2.node_digest.as_str()));

        // Verify chain from Aspen CAS using ONLY head digest + CAS URL (no local chain file!).
        let verified = execute_verify_receipt(&VerifyReceiptRequest {
            head_digest: &out3.node_digest,
            cas_url: &cas_url,
            max_depth: DEFAULT_RECEIPT_CHAIN_MAX_DEPTH,
        })
        .expect("verify 3-node chain via CAS");
        assert!(verified.verified);
        assert_eq!(verified.chain_len, 3);
        assert_eq!(verified.head_seq, 3);
        assert_eq!(verified.head_digest, out3.node_digest);
        assert_eq!(verified.genesis_digest, out1.node_digest);

        // Export Valence-compatible lineage trace via CAS.
        let lineage = execute_lineage_receipt(&VerifyReceiptRequest {
            head_digest: &out3.node_digest,
            cas_url: &cas_url,
            max_depth: DEFAULT_RECEIPT_CHAIN_MAX_DEPTH,
        })
        .expect("export valence lineage via CAS");
        assert_eq!(lineage["schema"], VALENCE_LINEAGE_TRACE_SCHEMA_V1);
        assert_eq!(lineage["head_digest"], out3.node_digest);
        assert_eq!(lineage["chain_len"], 3);
        let edges = lineage["edges"].as_array().expect("edges array");
        assert_eq!(edges.len(), 3);
        assert_eq!(edges[0]["child"], out3.node_digest);
        assert_eq!(edges[0]["parent"], out2.node_digest);
        assert_eq!(edges[1]["child"], out2.node_digest);
        assert_eq!(edges[1]["parent"], out1.node_digest);
        assert_eq!(edges[2]["child"], out1.node_digest);
        assert!(edges[2]["parent"].is_null());

        // Tamper with middle node blob on disk in CAS -> verify MUST fail closed!
        let mid_shard = &out2.node_digest[..2];
        let mid_path = cas_dir.path().join("objects").join(mid_shard).join(&out2.node_digest);
        let original_mid_bytes = fs::read(&mid_path).expect("read middle node CAS object");
        fs::write(&mid_path, b"corrupted-node-bytes").expect("corrupt middle node CAS object");
        let tamper_err = execute_verify_receipt(&VerifyReceiptRequest {
            head_digest: &out3.node_digest,
            cas_url: &cas_url,
            max_depth: DEFAULT_RECEIPT_CHAIN_MAX_DEPTH,
        })
        .expect_err("tampered CAS node must fail closed");
        assert!(tamper_err.message().contains("receipt chain verification failed"));

        // Restore middle node, then remove genesis payload blob -> verify MUST fail closed!
        fs::write(&mid_path, &original_mid_bytes).expect("restore middle node");
        let p1_shard = &out1.payload_digest[..2];
        let p1_path = cas_dir.path().join("objects").join(p1_shard).join(&out1.payload_digest);
        fs::remove_file(&p1_path).expect("remove genesis payload blob");
        let missing_payload_err = execute_verify_receipt(&VerifyReceiptRequest {
            head_digest: &out3.node_digest,
            cas_url: &cas_url,
            max_depth: DEFAULT_RECEIPT_CHAIN_MAX_DEPTH,
        })
        .expect_err("missing payload blob must fail closed");
        assert!(missing_payload_err.message().contains("payload"));

        // Remove middle node completely -> broken parent link MUST fail closed!
        fs::remove_file(&mid_path).expect("remove middle node");
        let missing_parent_err = execute_verify_receipt(&VerifyReceiptRequest {
            head_digest: &out3.node_digest,
            cas_url: &cas_url,
            max_depth: DEFAULT_RECEIPT_CHAIN_MAX_DEPTH,
        })
        .expect_err("broken parent link must fail closed");
        assert!(missing_parent_err.message().contains("missing receipt node"));

        server.shutdown();
    }

    #[test]
    fn dispatcher_leaves_receipt_bundle_untouched() {
        let bundle_args = vec![
            "receipt".to_string(),
            "bundle".to_string(),
            "list".to_string(),
            "--from".to_string(),
            "/tmp/example.bundle".to_string(),
        ];
        assert!(try_dispatch_ca_receipt_args(&bundle_args).is_none());

        let unrelated = vec!["build".to_string(), "foo".to_string()];
        assert!(try_dispatch_ca_receipt_args(&unrelated).is_none());
    }
}
