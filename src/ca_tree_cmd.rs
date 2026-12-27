#![forbid(unsafe_code)]

//! Imperative CLI shell for `mantle tree` (Layer 2: Immutable CA `tree://<blake3>`
//! Source Snapshots, Verified Materialization, Verification, and Direct Nickel Eval).

use std::fs;
use std::io::Write;
use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Instant;

use crunch_rust_cache::cas_http::CasHttpError;
use crunch_rust_cache::cas_http::CasObjectId;
use crunch_rust_cache::cas_http::parse_peer_http_endpoint;
use crunch_rust_cache::cas_server::CasHttpClient;
use crunch_rust_cache::cas_server::CasServerError;
use crunch_rust_cache::load_ucan_token_from_env;
use crunch_store::ca_tree::CA_TREE_MANIFEST_SCHEMA;
use crunch_store::ca_tree::CaTreeError;
use crunch_store::ca_tree::CaTreeManifest;
use crunch_store::ca_tree::decode_manifest_object;
use crunch_store::ca_tree::encode_manifest_object;
use crunch_store::ca_tree::materialize_tree_verified;
use crunch_store::ca_tree::parse_tree_ref;
use crunch_store::ca_tree::snapshot_directory;
use crunch_store::ca_tree::validate_ca_tree_path;
use crunch_store::ca_tree::verify_directory_matches_tree;
use serde::Deserialize;
use serde::Serialize;

use crate::errors::RunError;
use crate::nickel_fast_eval::NickelFastEvalRequest;
use crate::nickel_fast_eval::eval_nickel_fast;
use crate::rust_cache_cas_cmd::RankedCasSession;

/// Default local Aspen CAS HTTP URL when `--cas-url` and `MANTLE_CAS_URL` are unset.
pub const DEFAULT_CA_TREE_CAS_URL: &str = "http://127.0.0.1:7780";
/// Output JSON schema for `mantle tree materialize`.
pub const CA_TREE_MATERIALIZE_SCHEMA: &str = "mantle.ca-tree-materialize.v1";
/// Output JSON schema for `mantle tree verify`.
pub const CA_TREE_VERIFY_SCHEMA: &str = "mantle.ca-tree-verify.v1";
/// Output JSON schema for `mantle tree eval`.
pub const CA_TREE_EVAL_SCHEMA: &str = "mantle.ca-tree-eval.v1";

/// Request parameters for `mantle tree snapshot`.
#[derive(Debug, Clone)]
pub struct TreeSnapshotRequest {
    pub dir: PathBuf,
    pub cas_url: Option<String>,
    pub push: bool,
    pub exclude_vcs: bool,
}

/// Structured output emitted by `mantle tree snapshot`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeSnapshotOutput {
    pub schema: String,
    pub tree_root: String,
    pub uri: String,
    pub entry_count: usize,
    pub total_bytes: u64,
    pub pushed_objects: usize,
    pub elapsed_ms: u64,
}

/// Request parameters for `mantle tree materialize`.
#[derive(Debug, Clone)]
pub struct TreeMaterializeRequest {
    pub tree_ref: String,
    pub dest_dir: PathBuf,
    pub cas_url: Option<String>,
    pub peers_file: Option<PathBuf>,
    pub host: Option<String>,
}

/// Structured output emitted by `mantle tree materialize`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeMaterializeOutput {
    pub schema: String,
    pub tree_root: String,
    pub uri: String,
    pub dest: String,
    pub entry_count: usize,
    pub files_written: usize,
    pub symlinks_created: usize,
    pub total_bytes: u64,
    pub elapsed_ms: u64,
}

/// Request parameters for `mantle tree verify`.
#[derive(Debug, Clone)]
pub struct TreeVerifyRequest {
    pub tree_ref: String,
    pub dir: PathBuf,
    pub cas_url: Option<String>,
    pub peers_file: Option<PathBuf>,
    pub host: Option<String>,
}

/// Structured output emitted by `mantle tree verify`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TreeVerifyOutput {
    pub schema: String,
    pub tree_root: String,
    pub uri: String,
    pub dir: String,
    pub verified: bool,
    pub entry_count: usize,
    pub total_bytes: u64,
    pub elapsed_ms: u64,
}

/// Request parameters for `mantle tree eval`.
#[derive(Debug, Clone)]
pub struct TreeEvalRequest {
    pub tree_ref: String,
    pub rel_ncl_path: String,
    pub cas_url: Option<String>,
    pub cache_dir: Option<PathBuf>,
    pub peers_file: Option<PathBuf>,
    pub host: Option<String>,
    pub field: Option<String>,
}

/// Structured output emitted by `mantle tree eval`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TreeEvalOutput {
    pub schema: String,
    pub tree_root: String,
    pub tree_uri: String,
    pub rel_path: String,
    pub cache_hit: bool,
    pub closure_blake3: String,
    pub nix_invocations: u32,
    pub nickel_subprocesses: u32,
    pub elapsed_ms: u64,
    pub value: serde_json::Value,
}

struct CasTreeFetcher {
    http_addr: Option<SocketAddr>,
    http_client: CasHttpClient,
    peer_session: Option<RankedCasSession>,
}

impl CasTreeFetcher {
    fn open(cas_url: Option<&str>, peers_file: Option<&Path>, host: Option<&str>) -> Result<Self, RunError> {
        let http_addr = match cas_url {
            Some(url) => Some(parse_cas_http_addr(url)?),
            None if peers_file.is_none() => Some(parse_cas_http_addr(&resolve_default_cas_url())?),
            None => None,
        };
        let peer_session = match peers_file {
            Some(path) => {
                let resolved_host = resolve_local_host_name(host);
                Some(RankedCasSession::open(path, &resolved_host, Some("rust-cache"))?)
            }
            None => None,
        };
        Ok(Self {
            http_addr,
            http_client: CasHttpClient::default(),
            peer_session,
        })
    }

    fn fetch_object(&self, hex_id: &str) -> Result<Vec<u8>, CaTreeError> {
        let object_id = CasObjectId::parse(hex_id).map_err(|err| CaTreeError::InvalidDigest {
            field: "cas_object_id",
            value: err.to_string(),
        })?;

        let mut primary_error: Option<CaTreeError> = None;

        if let Some(addr) = self.http_addr {
            match self.http_client.get_object(addr, &object_id) {
                Ok(Some(bytes)) => return Ok(bytes),
                Ok(None) => {
                    primary_error = Some(CaTreeError::FetchBlob {
                        blob_blake3: hex_id.to_string(),
                        reason: format!("CAS object not found at {addr}"),
                    });
                }
                Err(CasServerError::Protocol(CasHttpError::DigestMismatch { expected, actual })) => {
                    primary_error = Some(CaTreeError::BlobDigestMismatch {
                        path: hex_id.to_string(),
                        expected,
                        actual,
                    });
                }
                Err(err) => {
                    primary_error = Some(CaTreeError::FetchBlob {
                        blob_blake3: hex_id.to_string(),
                        reason: err.to_string(),
                    });
                }
            }
        }

        if let Some(session) = &self.peer_session {
            match session.fetch_object(&object_id) {
                Ok((_peer, bytes)) => return Ok(bytes),
                Err(peer_err) => {
                    return Err(primary_error.unwrap_or_else(|| CaTreeError::FetchBlob {
                        blob_blake3: hex_id.to_string(),
                        reason: peer_err.to_string(),
                    }));
                }
            }
        }

        Err(primary_error.unwrap_or_else(|| CaTreeError::FetchBlob {
            blob_blake3: hex_id.to_string(),
            reason: "no CAS endpoint or peers file configured".to_string(),
        }))
    }
}

/// Fast-path CLI intercept for `mantle tree <snapshot|materialize|verify|eval>`.
///
/// Returns `None` when the command is not `tree`, leaving normal `clap` parsing untouched.
pub fn try_dispatch_tree_cli() -> Option<ExitCode> {
    let raw_args: Vec<String> =
        std::env::args_os().skip(1).map(|arg| arg.into_string().ok()).collect::<Option<Vec<_>>>()?;

    let mut idx = 0usize;
    let mut is_json = false;
    while let Some(tok) = raw_args.get(idx).map(String::as_str) {
        if tok == "--json" {
            is_json = true;
            idx = idx.saturating_add(1);
        } else {
            break;
        }
    }

    if raw_args.get(idx).map(String::as_str) != Some("tree") {
        return None;
    }

    let sub_args = &raw_args[idx.saturating_add(1)..];
    if !is_ca_tree_subcommand(sub_args.first().map(String::as_str)) {
        // `mantle tree <store-path> [--depth N]` is the clap-parsed closure size tree
        // (`Command::Tree`); only the CA-tree subcommands are intercepted here.
        return None;
    }
    Some(dispatch_tree_subcommand(sub_args, is_json))
}

/// Whether the first `mantle tree` argument selects a CA-tree subcommand (or help) rather than
/// a store path for the closure size tree.
fn is_ca_tree_subcommand(first: Option<&str>) -> bool {
    matches!(first, None | Some("snapshot" | "materialize" | "verify" | "eval" | "help" | "-h" | "--help"))
}

fn dispatch_tree_subcommand(args: &[String], global_json: bool) -> ExitCode {
    let Some(subcmd) = args.first().map(String::as_str) else {
        print_tree_usage();
        return ExitCode::from(2);
    };
    if subcmd == "-h" || subcmd == "--help" || subcmd == "help" {
        print_tree_usage();
        return ExitCode::from(0);
    }

    let rest = &args[1..];
    let has_help = rest.iter().any(|arg| arg == "-h" || arg == "--help");
    if has_help {
        print_tree_usage();
        return ExitCode::from(0);
    }

    let is_json = global_json || rest.iter().any(|arg| arg == "--json");
    let result = match subcmd {
        "snapshot" => handle_cli_snapshot(rest, is_json),
        "materialize" => handle_cli_materialize(rest, is_json),
        "verify" => handle_cli_verify(rest, is_json),
        "eval" => handle_cli_eval(rest, is_json),
        other => Err(RunError::Build(format!(
            "unknown `mantle tree` subcommand '{other}' (expected: snapshot, materialize, verify, eval)"
        ))),
    };

    match result {
        Ok(code) => code,
        Err(err) => {
            if is_json {
                eprintln!("{}", err.format_json());
            } else {
                eprintln!("mantle tree error: {err}");
            }
            err.exit_code()
        }
    }
}

fn print_tree_usage() {
    let usage = "\
Usage: mantle tree <SUBCOMMAND> [OPTIONS]

Subcommands:
  snapshot <dir> [--cas-url <url>] [--push] [--include-vcs] [--json]
      Snapshot a directory into a deterministic BLAKE3 CA tree and optionally push to Aspen CAS.
  materialize <tree-ref> <dest-dir> --cas-url <url> [--peers-file <path>] [--host <host>] [--json]
      Pull manifest & blobs from Aspen CAS, verify every BLAKE3 digest, and materialize atomically.
  verify <tree-ref> <dir> --cas-url <url> [--peers-file <path>] [--host <host>] [--json]
      Verify that a local directory matches tree://<blake3> bit-for-bit.
  eval <tree-ref> <rel-ncl-path> --cas-url <url> [--cache-dir <dir>] [--peers-file <path>] [--host <host>] [--field <path>] [--json]
      Materialize tree://<blake3> into a verified local cache and evaluate <rel-ncl-path> with Mantle's embedded Nickel evaluator.
";
    let _ = std::io::stdout().write_all(usage.as_bytes());
}

fn handle_cli_snapshot(args: &[String], is_json: bool) -> Result<ExitCode, RunError> {
    let req = parse_snapshot_args(args)?;
    let out = run_tree_snapshot(&req)?;
    if is_json {
        write_json_line(&out)?;
    } else {
        println!(
            "{} ({} entries, {} bytes, {} pushed, {}ms)",
            out.uri, out.entry_count, out.total_bytes, out.pushed_objects, out.elapsed_ms
        );
    }
    Ok(ExitCode::from(0))
}

fn handle_cli_materialize(args: &[String], is_json: bool) -> Result<ExitCode, RunError> {
    let req = parse_materialize_args(args)?;
    let out = run_tree_materialize(&req)?;
    if is_json {
        write_json_line(&out)?;
    } else {
        println!(
            "materialized {} -> {} ({} files, {} symlinks, {} bytes, {}ms)",
            out.uri, out.dest, out.files_written, out.symlinks_created, out.total_bytes, out.elapsed_ms
        );
    }
    Ok(ExitCode::from(0))
}

fn handle_cli_verify(args: &[String], is_json: bool) -> Result<ExitCode, RunError> {
    let req = parse_verify_args(args)?;
    let out = run_tree_verify(&req)?;
    if is_json {
        write_json_line(&out)?;
    } else {
        println!(
            "verify {} against {}: {} ({}ms)",
            out.uri,
            out.dir,
            if out.verified { "OK" } else { "MISMATCH" },
            out.elapsed_ms
        );
    }
    if out.verified {
        Ok(ExitCode::from(0))
    } else {
        Ok(ExitCode::from(1))
    }
}

fn handle_cli_eval(args: &[String], is_json: bool) -> Result<ExitCode, RunError> {
    let req = parse_eval_args(args)?;
    let out = run_tree_eval(&req)?;
    if is_json {
        write_json_line(&out)?;
    } else {
        let rendered = serde_json::to_string_pretty(&out)
            .map_err(|err| RunError::Internal(format!("serializing tree eval output: {err}")))?;
        println!("{rendered}");
    }
    Ok(ExitCode::from(0))
}

fn write_json_line<T: Serialize>(value: &T) -> Result<(), RunError> {
    let encoded =
        serde_json::to_string(value).map_err(|err| RunError::Internal(format!("serializing JSON output: {err}")))?;
    let mut stdout = std::io::stdout().lock();
    writeln!(stdout, "{encoded}")
        .and_then(|()| stdout.flush())
        .map_err(|err| RunError::Internal(format!("writing stdout: {err}")))?;
    Ok(())
}

fn take_flag_value(args: &[String], idx: &mut usize, flag: &str) -> Result<String, RunError> {
    let current = &args[*idx];
    if let Some((_, val)) = current.split_once('=') {
        return Ok(val.to_string());
    }
    let next = idx.saturating_add(1);
    let Some(val) = args.get(next) else {
        return Err(RunError::Build(format!("missing value for flag '{flag}'")));
    };
    *idx = next;
    Ok(val.clone())
}

fn parse_snapshot_args(args: &[String]) -> Result<TreeSnapshotRequest, RunError> {
    let mut positional: Vec<String> = Vec::new();
    let mut cas_url: Option<String> = None;
    let mut push = false;
    let mut exclude_vcs = true;

    let mut idx = 0usize;
    while idx < args.len() {
        let tok = args[idx].as_str();
        if tok == "--json" {
            // Handled at dispatch level.
        } else if tok == "--push" {
            push = true;
        } else if tok == "--include-vcs" {
            exclude_vcs = false;
        } else if tok == "--cas-url" || tok.starts_with("--cas-url=") {
            cas_url = Some(take_flag_value(args, &mut idx, "--cas-url")?);
        } else if tok.starts_with('-') {
            return Err(RunError::Build(format!("unknown flag '{tok}' for `mantle tree snapshot`")));
        } else {
            positional.push(tok.to_string());
        }
        idx = idx.saturating_add(1);
    }

    if positional.len() != 1 {
        return Err(RunError::Build(
            "usage: mantle tree snapshot <dir> [--cas-url <url>] [--push] [--json]".to_string(),
        ));
    }
    Ok(TreeSnapshotRequest {
        dir: PathBuf::from(&positional[0]),
        cas_url,
        push,
        exclude_vcs,
    })
}

fn parse_materialize_args(args: &[String]) -> Result<TreeMaterializeRequest, RunError> {
    let mut positional: Vec<String> = Vec::new();
    let mut cas_url: Option<String> = None;
    let mut peers_file: Option<PathBuf> = None;
    let mut host: Option<String> = None;

    let mut idx = 0usize;
    while idx < args.len() {
        let tok = args[idx].as_str();
        if tok == "--json" {
            // Handled at dispatch level.
        } else if tok == "--cas-url" || tok.starts_with("--cas-url=") {
            cas_url = Some(take_flag_value(args, &mut idx, "--cas-url")?);
        } else if tok == "--peers-file" || tok.starts_with("--peers-file=") {
            peers_file = Some(PathBuf::from(take_flag_value(args, &mut idx, "--peers-file")?));
        } else if tok == "--host" || tok.starts_with("--host=") {
            host = Some(take_flag_value(args, &mut idx, "--host")?);
        } else if tok.starts_with('-') {
            return Err(RunError::Build(format!("unknown flag '{tok}' for `mantle tree materialize`")));
        } else {
            positional.push(tok.to_string());
        }
        idx = idx.saturating_add(1);
    }

    if positional.len() != 2 {
        return Err(RunError::Build(
            "usage: mantle tree materialize <tree-ref> <dest-dir> --cas-url <url> [--peers-file <path>] [--json]"
                .to_string(),
        ));
    }
    Ok(TreeMaterializeRequest {
        tree_ref: positional[0].clone(),
        dest_dir: PathBuf::from(&positional[1]),
        cas_url,
        peers_file,
        host,
    })
}

fn parse_verify_args(args: &[String]) -> Result<TreeVerifyRequest, RunError> {
    let mut positional: Vec<String> = Vec::new();
    let mut cas_url: Option<String> = None;
    let mut peers_file: Option<PathBuf> = None;
    let mut host: Option<String> = None;

    let mut idx = 0usize;
    while idx < args.len() {
        let tok = args[idx].as_str();
        if tok == "--json" {
            // Handled at dispatch level.
        } else if tok == "--cas-url" || tok.starts_with("--cas-url=") {
            cas_url = Some(take_flag_value(args, &mut idx, "--cas-url")?);
        } else if tok == "--peers-file" || tok.starts_with("--peers-file=") {
            peers_file = Some(PathBuf::from(take_flag_value(args, &mut idx, "--peers-file")?));
        } else if tok == "--host" || tok.starts_with("--host=") {
            host = Some(take_flag_value(args, &mut idx, "--host")?);
        } else if tok.starts_with('-') {
            return Err(RunError::Build(format!("unknown flag '{tok}' for `mantle tree verify`")));
        } else {
            positional.push(tok.to_string());
        }
        idx = idx.saturating_add(1);
    }

    if positional.len() != 2 {
        return Err(RunError::Build("usage: mantle tree verify <tree-ref> <dir> --cas-url <url> [--json]".to_string()));
    }
    Ok(TreeVerifyRequest {
        tree_ref: positional[0].clone(),
        dir: PathBuf::from(&positional[1]),
        cas_url,
        peers_file,
        host,
    })
}

fn parse_eval_args(args: &[String]) -> Result<TreeEvalRequest, RunError> {
    let mut positional: Vec<String> = Vec::new();
    let mut cas_url: Option<String> = None;
    let mut cache_dir: Option<PathBuf> = None;
    let mut peers_file: Option<PathBuf> = None;
    let mut host: Option<String> = None;
    let mut field: Option<String> = None;

    let mut idx = 0usize;
    while idx < args.len() {
        let tok = args[idx].as_str();
        if tok == "--json" {
            // Handled at dispatch level.
        } else if tok == "--cas-url" || tok.starts_with("--cas-url=") {
            cas_url = Some(take_flag_value(args, &mut idx, "--cas-url")?);
        } else if tok == "--cache-dir" || tok.starts_with("--cache-dir=") {
            cache_dir = Some(PathBuf::from(take_flag_value(args, &mut idx, "--cache-dir")?));
        } else if tok == "--peers-file" || tok.starts_with("--peers-file=") {
            peers_file = Some(PathBuf::from(take_flag_value(args, &mut idx, "--peers-file")?));
        } else if tok == "--host" || tok.starts_with("--host=") {
            host = Some(take_flag_value(args, &mut idx, "--host")?);
        } else if tok == "--field" || tok.starts_with("--field=") {
            field = Some(take_flag_value(args, &mut idx, "--field")?);
        } else if tok.starts_with('-') {
            return Err(RunError::Build(format!("unknown flag '{tok}' for `mantle tree eval`")));
        } else {
            positional.push(tok.to_string());
        }
        idx = idx.saturating_add(1);
    }

    if positional.len() != 2 {
        return Err(RunError::Build(
            "usage: mantle tree eval <tree-ref> <rel-ncl-path> --cas-url <url> [--cache-dir <dir>] [--peers-file <path>] [--json]"
                .to_string(),
        ));
    }
    Ok(TreeEvalRequest {
        tree_ref: positional[0].clone(),
        rel_ncl_path: positional[1].clone(),
        cas_url,
        cache_dir,
        peers_file,
        host,
        field,
    })
}

/// Snapshot a directory into a deterministic CA tree and optionally push all objects to Aspen CAS.
pub fn run_tree_snapshot(req: &TreeSnapshotRequest) -> Result<TreeSnapshotOutput, RunError> {
    let start = Instant::now();
    let (manifest, unique_blobs) = snapshot_directory(&req.dir, req.exclude_vcs)
        .map_err(|err| RunError::Build(format!("tree snapshot failed: {err}")))?;
    let (manifest_root, manifest_wire) =
        encode_manifest_object(&manifest).map_err(|err| RunError::Build(format!("encoding tree manifest: {err}")))?;

    let mut pushed_objects: usize = 0;
    if req.push {
        let cas_url = req.cas_url.clone().unwrap_or_else(resolve_default_cas_url);
        let addr = parse_cas_http_addr(&cas_url)?;
        let mut client = CasHttpClient::default();
        if let Some(ucan_token) =
            load_ucan_token_from_env().map_err(|err| RunError::Build(format!("loading UCAN token from env: {err}")))?
        {
            client = client.with_ucan_token(ucan_token);
        }

        // Push every unique file blob before publishing the root manifest so readers
        // never observe a dangling manifest reference.
        for (blob_hex, blob_wire) in &unique_blobs {
            let blob_id = CasObjectId::parse(blob_hex)
                .map_err(|err| RunError::Build(format!("invalid blob object id '{blob_hex}': {err}")))?;
            client
                .put_object(addr, &blob_id, blob_wire)
                .map_err(|err| RunError::Build(format!("pushing blob {blob_hex} to {cas_url}: {err}")))?;
            pushed_objects = pushed_objects.saturating_add(1);
        }

        let manifest_id = CasObjectId::parse(&manifest_root)
            .map_err(|err| RunError::Build(format!("invalid manifest object id '{manifest_root}': {err}")))?;
        client
            .put_object(addr, &manifest_id, &manifest_wire)
            .map_err(|err| RunError::Build(format!("pushing tree manifest {manifest_root} to {cas_url}: {err}")))?;
        pushed_objects = pushed_objects.saturating_add(1);
    }

    let elapsed_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok(TreeSnapshotOutput {
        schema: CA_TREE_MANIFEST_SCHEMA.to_string(),
        tree_root: format!("b3:{manifest_root}"),
        uri: format!("tree://{manifest_root}"),
        entry_count: manifest.entry_count,
        total_bytes: manifest.total_bytes,
        pushed_objects,
        elapsed_ms,
    })
}

/// Pull a CA tree manifest and its blobs from Aspen CAS (or Iroh peers), verify every
/// BLAKE3 digest, and materialize atomically into `req.dest_dir`.
pub fn run_tree_materialize(req: &TreeMaterializeRequest) -> Result<TreeMaterializeOutput, RunError> {
    let start = Instant::now();
    let root_hex =
        parse_tree_ref(&req.tree_ref).map_err(|err| RunError::Build(format!("invalid tree reference: {err}")))?;
    let fetcher = CasTreeFetcher::open(req.cas_url.as_deref(), req.peers_file.as_deref(), req.host.as_deref())?;

    let (manifest, _manifest_wire) = fetch_and_decode_manifest(&fetcher, &root_hex)?;
    let stats =
        materialize_tree_verified(&manifest, &root_hex, |blob_hex| fetcher.fetch_object(blob_hex), &req.dest_dir)
            .map_err(|err| RunError::Build(format!("tree materialize failed: {err}")))?;

    let elapsed_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok(TreeMaterializeOutput {
        schema: CA_TREE_MATERIALIZE_SCHEMA.to_string(),
        tree_root: format!("b3:{root_hex}"),
        uri: format!("tree://{root_hex}"),
        dest: req.dest_dir.display().to_string(),
        entry_count: stats.entry_count,
        files_written: stats.files_written,
        symlinks_created: stats.symlinks_created,
        total_bytes: stats.total_bytes,
        elapsed_ms,
    })
}

/// Pull the verified manifest for `req.tree_ref` and verify `req.dir` bit-for-bit.
pub fn run_tree_verify(req: &TreeVerifyRequest) -> Result<TreeVerifyOutput, RunError> {
    let start = Instant::now();
    let root_hex =
        parse_tree_ref(&req.tree_ref).map_err(|err| RunError::Build(format!("invalid tree reference: {err}")))?;
    let fetcher = CasTreeFetcher::open(req.cas_url.as_deref(), req.peers_file.as_deref(), req.host.as_deref())?;
    let (manifest, _manifest_wire) = fetch_and_decode_manifest(&fetcher, &root_hex)?;

    let verified = verify_directory_matches_tree(&req.dir, &manifest, &root_hex)
        .map_err(|err| RunError::Build(format!("tree verify failed: {err}")))?;

    let elapsed_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok(TreeVerifyOutput {
        schema: CA_TREE_VERIFY_SCHEMA.to_string(),
        tree_root: format!("b3:{root_hex}"),
        uri: format!("tree://{root_hex}"),
        dir: req.dir.display().to_string(),
        verified,
        entry_count: manifest.entry_count,
        total_bytes: manifest.total_bytes,
        elapsed_ms,
    })
}

/// Materialize `req.tree_ref` into a verified local cache directory (instant cache hit if
/// already present and verified) and evaluate `req.rel_ncl_path` with Mantle's embedded
/// Nickel evaluator under strict `--allow-root` confinement to the materialized tree.
pub fn run_tree_eval(req: &TreeEvalRequest) -> Result<TreeEvalOutput, RunError> {
    let start = Instant::now();
    let root_hex =
        parse_tree_ref(&req.tree_ref).map_err(|err| RunError::Build(format!("invalid tree reference: {err}")))?;
    validate_ca_tree_path(&req.rel_ncl_path)
        .map_err(|err| RunError::Build(format!("invalid relative Nickel path: {err}")))?;

    let cache_root = req.cache_dir.clone().unwrap_or_else(default_ca_tree_cache_dir);
    let tree_dir = cache_root.join(&root_hex);
    let manifest_sidecar = cache_root.join(format!("{root_hex}.manifest.bin"));

    let cache_hit = is_verified_cached_tree(&tree_dir, &manifest_sidecar, &root_hex);
    if !cache_hit {
        let fetcher = CasTreeFetcher::open(req.cas_url.as_deref(), req.peers_file.as_deref(), req.host.as_deref())?;
        let (manifest, manifest_wire) = fetch_and_decode_manifest(&fetcher, &root_hex)?;
        let _stats =
            materialize_tree_verified(&manifest, &root_hex, |blob_hex| fetcher.fetch_object(blob_hex), &tree_dir)
                .map_err(|err| RunError::Build(format!("materializing CA tree for eval: {err}")))?;
        write_manifest_sidecar_atomic(&cache_root, &manifest_sidecar, &manifest_wire)?;
    }

    let target_ncl = tree_dir.join(&req.rel_ncl_path);
    if !target_ncl.is_file() {
        return Err(RunError::Eval(format!("Nickel entry '{}' not found inside tree://{root_hex}", req.rel_ncl_path)));
    }

    let eval_cache_dir = cache_root.join("_nickel-eval-cache");
    let import_paths = vec![tree_dir.clone()];
    let allow_roots = vec![tree_dir];
    let eval_req = NickelFastEvalRequest {
        file: &target_ncl,
        field: req.field.as_deref(),
        fields: &[],
        import_paths: &import_paths,
        allow_roots: &allow_roots,
        cache_dir: Some(&eval_cache_dir),
        is_no_cache: false,
        peers: None,
        host: None,
        is_receipt: false,
        stdlib_dir_override: None,
        ram_cache: None,
        projection_ram_cache: None,
        existing_cas_session: None,
    };

    let eval_result = eval_nickel_fast(&eval_req)?;
    let value: serde_json::Value = serde_json::from_str(&eval_result.json)
        .map_err(|err| RunError::Eval(format!("parsing evaluated Nickel JSON: {err}")))?;

    let elapsed_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok(TreeEvalOutput {
        schema: CA_TREE_EVAL_SCHEMA.to_string(),
        tree_root: format!("b3:{root_hex}"),
        tree_uri: format!("tree://{root_hex}"),
        rel_path: req.rel_ncl_path.clone(),
        cache_hit,
        closure_blake3: eval_result.closure_blake3,
        nix_invocations: eval_result.nix_invocations,
        nickel_subprocesses: eval_result.nickel_subprocesses,
        elapsed_ms,
        value,
    })
}

fn fetch_and_decode_manifest(fetcher: &CasTreeFetcher, root_hex: &str) -> Result<(CaTreeManifest, Vec<u8>), RunError> {
    let manifest_wire = fetcher
        .fetch_object(root_hex)
        .map_err(|err| RunError::Build(format!("fetching tree manifest {root_hex}: {err}")))?;
    let manifest = decode_manifest_object(root_hex, &manifest_wire)
        .map_err(|err| RunError::Build(format!("verifying tree manifest {root_hex}: {err}")))?;
    Ok((manifest, manifest_wire))
}

fn is_verified_cached_tree(tree_dir: &Path, manifest_sidecar: &Path, root_hex: &str) -> bool {
    if !tree_dir.is_dir() || !manifest_sidecar.is_file() {
        return false;
    }
    let Ok(wire) = fs::read(manifest_sidecar) else {
        return false;
    };
    let Ok(manifest) = decode_manifest_object(root_hex, &wire) else {
        return false;
    };
    matches!(verify_directory_matches_tree(tree_dir, &manifest, root_hex), Ok(true))
}

fn write_manifest_sidecar_atomic(cache_root: &Path, sidecar_path: &Path, wire_bytes: &[u8]) -> Result<(), RunError> {
    fs::create_dir_all(cache_root)
        .map_err(|err| RunError::Internal(format!("creating CA tree cache dir '{}': {err}", cache_root.display())))?;
    let mut temp = tempfile::NamedTempFile::new_in(cache_root)
        .map_err(|err| RunError::Internal(format!("creating manifest sidecar temp file: {err}")))?;
    temp.write_all(wire_bytes)
        .map_err(|err| RunError::Internal(format!("writing manifest sidecar: {err}")))?;
    temp.persist(sidecar_path).map_err(|err| {
        RunError::Internal(format!("persisting manifest sidecar '{}': {}", sidecar_path.display(), err.error))
    })?;
    Ok(())
}

/// Resolve the default disposable LRU cache directory for `mantle tree eval`.
#[must_use]
pub fn default_ca_tree_cache_dir() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg).join("mantle").join("ca-trees-v1");
    }
    if let Some(home) = std::env::var_os("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home).join(".cache").join("mantle").join("ca-trees-v1");
    }
    PathBuf::from("/tmp/mantle-ca-trees-v1")
}

fn resolve_default_cas_url() -> String {
    std::env::var("MANTLE_CAS_URL")
        .ok()
        .filter(|val| !val.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_CA_TREE_CAS_URL.to_string())
}

fn resolve_local_host_name(explicit: Option<&str>) -> String {
    if let Some(host) = explicit.filter(|s| !s.trim().is_empty()) {
        return host.to_string();
    }
    if let Ok(env_host) = std::env::var("MANTLE_HOST")
        && !env_host.trim().is_empty()
    {
        return env_host;
    }
    if let Ok(etc_hostname) = fs::read_to_string("/etc/hostname") {
        let trimmed = etc_hostname.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    "local".to_string()
}

fn parse_cas_http_addr(raw_url: &str) -> Result<SocketAddr, RunError> {
    let trimmed = raw_url.trim();
    let normalized = if let Some(rest) = trimmed.strip_prefix("http://localhost:") {
        format!("http://127.0.0.1:{rest}")
    } else if trimmed == "http://localhost" || trimmed == "http://localhost/" {
        "http://127.0.0.1:80".to_string()
    } else if let Some(rest) = trimmed.strip_prefix("http://localhost/") {
        format!("http://127.0.0.1:80/{rest}")
    } else {
        trimmed.to_string()
    };

    let (addr_v4, _prefix) = parse_peer_http_endpoint(&normalized)
        .map_err(|err| RunError::Build(format!("invalid --cas-url '{raw_url}': {err}")))?;
    Ok(SocketAddr::V4(addr_v4))
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use crunch_rust_cache::cas_server::CasHttpServer;
    use crunch_store::ca_tree::CA_TREE_ROOT_DOMAIN;
    use crunch_store::ca_tree::CaTreeEntry;
    use crunch_store::ca_tree::CaTreeEntryKind;
    use crunch_store::ca_tree::encode_blob_object;

    use super::*;

    #[test]
    fn ca_tree_intercept_leaves_store_path_closure_tree_to_clap() {
        assert!(is_ca_tree_subcommand(None));
        assert!(is_ca_tree_subcommand(Some("snapshot")));
        assert!(is_ca_tree_subcommand(Some("eval")));
        assert!(is_ca_tree_subcommand(Some("--help")));
        assert!(!is_ca_tree_subcommand(Some("/nix/store/0vvpq4547vfdln9nqsxvk8fmhvjl72np-jq-1.8.2-bin")));
        assert!(!is_ca_tree_subcommand(Some("--depth")));
    }

    fn start_loopback_cas() -> (tempfile::TempDir, crunch_rust_cache::cas_server::CasServerHandle, String) {
        let store_dir = tempfile::tempdir().expect("cas store tempdir");
        let bind_addr = SocketAddr::from_str("127.0.0.1:0").expect("loopback addr");
        let server = CasHttpServer::bind(bind_addr, store_dir.path().to_path_buf()).expect("bind CAS server");
        let cas_url = format!("http://{}", server.local_addr());
        let handle = server.spawn().expect("spawn CAS server");
        (store_dir, handle, cas_url)
    }

    #[test]
    fn cas_roundtrip_snapshot_push_materialize_and_verify() {
        let _ucan_env_guard = crate::ucan_cmd::ucan_env_test_read_guard();
        let (_store_dir, handle, cas_url) = start_loopback_cas();

        let src_dir = tempfile::tempdir().expect("src tempdir");
        fs::create_dir_all(src_dir.path().join("nested")).expect("nested dir");
        fs::create_dir_all(src_dir.path().join(".git")).expect("git dir");
        fs::write(src_dir.path().join("README.md"), b"immutable ca tree\n").expect("write readme");
        fs::write(src_dir.path().join("nested/data.txt"), b"payload-12345").expect("write data");
        fs::write(src_dir.path().join(".git/config"), b"[core]\n").expect("write git config");

        let snap = run_tree_snapshot(&TreeSnapshotRequest {
            dir: src_dir.path().to_path_buf(),
            cas_url: Some(cas_url.clone()),
            push: true,
            exclude_vcs: true,
        })
        .expect("snapshot --push");

        assert_eq!(snap.schema, CA_TREE_MANIFEST_SCHEMA);
        assert!(snap.tree_root.starts_with("b3:"));
        assert!(snap.uri.starts_with("tree://"));
        assert_eq!(snap.entry_count, 2);
        // 2 unique file blobs + 1 manifest object = 3 pushed objects.
        assert_eq!(snap.pushed_objects, 3);

        // Materialize into a brand-new directory from the pushed tree URI.
        let dest_parent = tempfile::tempdir().expect("dest parent");
        let dest_dir = dest_parent.path().join("fresh-tree");
        let mat = run_tree_materialize(&TreeMaterializeRequest {
            tree_ref: snap.uri.clone(),
            dest_dir: dest_dir.clone(),
            cas_url: Some(cas_url.clone()),
            peers_file: None,
            host: None,
        })
        .expect("materialize");

        assert_eq!(mat.entry_count, 2);
        assert_eq!(mat.files_written, 2);
        assert_eq!(fs::read(dest_dir.join("README.md")).expect("read readme"), b"immutable ca tree\n");
        assert!(!dest_dir.join(".git").exists());

        let verified = run_tree_verify(&TreeVerifyRequest {
            tree_ref: snap.tree_root.clone(),
            dir: dest_dir.clone(),
            cas_url: Some(cas_url.clone()),
            peers_file: None,
            host: None,
        })
        .expect("verify");
        assert!(verified.verified);

        // Tampering the local materialized directory must flip verify to false.
        fs::write(dest_dir.join("nested/data.txt"), b"modified").expect("modify local file");
        let verified_after_edit = run_tree_verify(&TreeVerifyRequest {
            tree_ref: snap.uri,
            dir: dest_dir,
            cas_url: Some(cas_url),
            peers_file: None,
            host: None,
        })
        .expect("verify after edit");
        assert!(!verified_after_edit.verified);

        handle.shutdown();
    }

    #[test]
    fn cas_tampered_blob_fails_materialization_with_digest_mismatch() {
        let _ucan_env_guard = crate::ucan_cmd::ucan_env_test_read_guard();
        let (store_dir, handle, cas_url) = start_loopback_cas();

        let src_dir = tempfile::tempdir().expect("src tempdir");
        fs::write(src_dir.path().join("secret.txt"), b"authentic-bytes").expect("write file");

        let snap = run_tree_snapshot(&TreeSnapshotRequest {
            dir: src_dir.path().to_path_buf(),
            cas_url: Some(cas_url.clone()),
            push: true,
            exclude_vcs: true,
        })
        .expect("snapshot --push");

        // Locate the blob object in the CAS store and tamper its bytes on disk.
        let (blob_hex, _) = encode_blob_object(b"authentic-bytes");
        let blob_path = store_dir.path().join("objects").join(&blob_hex[..2]).join(&blob_hex);
        assert!(blob_path.is_file(), "blob must exist in CAS store before tampering");
        let mut raw = fs::read(&blob_path).expect("read blob");
        let last = raw.len().saturating_sub(1);
        raw[last] ^= 0x55;
        fs::write(&blob_path, &raw).expect("overwrite tampered blob");

        let dest_parent = tempfile::tempdir().expect("dest parent");
        let dest_dir = dest_parent.path().join("should-fail");
        let err = run_tree_materialize(&TreeMaterializeRequest {
            tree_ref: snap.uri,
            dest_dir: dest_dir.clone(),
            cas_url: Some(cas_url),
            peers_file: None,
            host: None,
        })
        .expect_err("tampered CAS blob must fail materialization");

        let err_msg = err.to_string().to_ascii_lowercase();
        assert!(
            err_msg.contains("digest") || err_msg.contains("mismatch"),
            "expected digest mismatch error, got: {err_msg}"
        );
        assert!(!dest_dir.exists(), "failed materialization must not leave dest behind");

        handle.shutdown();
    }

    #[test]
    fn cas_path_traversal_manifest_is_rejected_fail_closed() {
        let _ucan_env_guard = crate::ucan_cmd::ucan_env_test_read_guard();
        let (_store_dir, handle, cas_url) = start_loopback_cas();
        let addr = parse_cas_http_addr(&cas_url).expect("parse cas url");
        let client = CasHttpClient::default();

        let (blob_hex, blob_wire) = encode_blob_object(b"escape-attempt");
        let blob_id = CasObjectId::parse(&blob_hex).expect("blob id");
        client.put_object(addr, &blob_id, &blob_wire).expect("put blob");

        let malicious_entries = vec![CaTreeEntry {
            path: "../escape".to_string(),
            kind: CaTreeEntryKind::File,
            blob_blake3: Some(blob_hex),
            symlink_target: None,
            size_bytes: 14,
        }];
        let json_bytes = serde_json::to_vec(&malicious_entries).expect("serialize entries");
        let mut wire = Vec::from(CA_TREE_ROOT_DOMAIN);
        wire.extend_from_slice(&json_bytes);
        let root_id = CasObjectId::from_bytes(&wire);
        client.put_object(addr, &root_id, &wire).expect("put malicious manifest");

        let dest_parent = tempfile::tempdir().expect("dest parent");
        let dest_dir = dest_parent.path().join("confined");
        let err = run_tree_materialize(&TreeMaterializeRequest {
            tree_ref: format!("tree://{root_id}"),
            dest_dir: dest_dir.clone(),
            cas_url: Some(cas_url),
            peers_file: None,
            host: None,
        })
        .expect_err("path traversal manifest must fail closed");

        let err_msg = err.to_string().to_ascii_lowercase();
        assert!(
            err_msg.contains("traversal") || err_msg.contains(".."),
            "expected traversal rejection error, got: {err_msg}"
        );
        assert!(!dest_dir.exists());
        assert!(!dest_parent.path().join("escape").exists());

        handle.shutdown();
    }

    #[test]
    fn cas_tree_eval_evaluates_nickel_with_zero_source_checkout_and_cache_hit() {
        let _ucan_env_guard = crate::ucan_cmd::ucan_env_test_read_guard();
        let (_store_dir, handle, cas_url) = start_loopback_cas();

        // Build a Nickel project with a relative import, snapshot + push it, then DELETE source!
        let snap = {
            let src_dir = tempfile::tempdir().expect("src tempdir");
            fs::create_dir_all(src_dir.path().join("lib")).expect("lib dir");
            fs::write(src_dir.path().join("lib/constants.ncl"), b"{ layer = 2, mode = \"ca-tree\" }\n")
                .expect("write lib.ncl");
            fs::write(
                src_dir.path().join("main.ncl"),
                b"let c = import \"lib/constants.ncl\" in { status = \"ok\", layer = c.layer, mode = c.mode }\n",
            )
            .expect("write main.ncl");

            run_tree_snapshot(&TreeSnapshotRequest {
                dir: src_dir.path().to_path_buf(),
                cas_url: Some(cas_url.clone()),
                push: true,
                exclude_vcs: true,
            })
            .expect("snapshot --push")
        };
        // `src_dir` is now dropped and deleted — ZERO source checkout exists on disk!

        let cache_dir = tempfile::tempdir().expect("cache tempdir");

        // Cold eval: pulls from CAS, verifies, materializes into cache_dir/<hex>, evaluates in-process.
        let cold = run_tree_eval(&TreeEvalRequest {
            tree_ref: snap.uri.clone(),
            rel_ncl_path: "main.ncl".to_string(),
            cas_url: Some(cas_url.clone()),
            cache_dir: Some(cache_dir.path().to_path_buf()),
            peers_file: None,
            host: None,
            field: None,
        })
        .expect("cold tree eval");

        assert_eq!(cold.schema, CA_TREE_EVAL_SCHEMA);
        assert_eq!(cold.tree_uri, snap.uri);
        assert!(!cold.cache_hit, "first eval should materialize from CAS");
        assert_eq!(cold.nix_invocations, 0);
        assert_eq!(cold.nickel_subprocesses, 0);
        assert_eq!(cold.value["status"], "ok");
        assert_eq!(cold.value["layer"], 2);
        assert_eq!(cold.value["mode"], "ca-tree");

        // Shut down CAS server to prove the second eval is a pure offline verified cache hit!
        handle.shutdown();

        let warm = run_tree_eval(&TreeEvalRequest {
            tree_ref: snap.tree_root,
            rel_ncl_path: "main.ncl".to_string(),
            cas_url: Some(cas_url),
            cache_dir: Some(cache_dir.path().to_path_buf()),
            peers_file: None,
            host: None,
            field: None,
        })
        .expect("warm cached tree eval");

        assert!(warm.cache_hit, "second eval must hit verified local cache");
        assert_eq!(warm.value, cold.value);
        assert_eq!(warm.tree_uri, cold.tree_uri);
    }
}
