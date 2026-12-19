#![forbid(unsafe_code)]

use std::env;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(unix)]
use std::os::unix::process::CommandExt;

#[derive(Debug, Clone, PartialEq, Eq)]
enum DaemonOp {
    Status,
    Stop,
    Query {
        workspace: Option<PathBuf>,
        expr: String,
    },
    Build {
        workspace: Option<PathBuf>,
        out: PathBuf,
        trace_out: Option<PathBuf>,
        full_link: bool,
        stamp_provenance: bool,
    },
    CppBuild {
        manifest: PathBuf,
        out_dir: PathBuf,
    },
    CargoBuild {
        workspace: Option<PathBuf>,
        out_dir: PathBuf,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DaemonInvocation {
    socket: Option<PathBuf>,
    state_dir: Option<PathBuf>,
    json: bool,
    op: DaemonOp,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParseOutcome {
    Daemon(DaemonInvocation),
    Fallthrough,
    UsageError(String),
}

fn split_flag_eq(arg: &str) -> (&str, Option<&str>) {
    match arg.split_once('=') {
        Some((k, v)) => (k, Some(v)),
        None => (arg, None),
    }
}

fn take_value<'a>(
    flag: &str,
    inline: Option<&'a str>,
    args: &'a [String],
    idx: &mut usize,
) -> Result<&'a str, String> {
    if let Some(v) = inline {
        if v.is_empty() {
            return Err(format!("flag {flag} requires a non-empty value"));
        }
        return Ok(v);
    }
    if *idx < args.len() {
        let v = args[*idx].as_str();
        *idx += 1;
        Ok(v)
    } else {
        Err(format!("flag {flag} requires a value"))
    }
}

fn parse_bool_flag(
    flag: &str,
    inline: Option<&str>,
    args: &[String],
    idx: &mut usize,
) -> Result<bool, String> {
    if let Some(v) = inline {
        return match v {
            "true" | "1" => Ok(true),
            "false" | "0" => Ok(false),
            _ => Err(format!("invalid boolean value for {flag}: {v}")),
        };
    }
    if *idx < args.len() {
        match args[*idx].as_str() {
            "true" => {
                *idx += 1;
                return Ok(true);
            }
            "false" => {
                *idx += 1;
                return Ok(false);
            }
            _ => {}
        }
    }
    Ok(true)
}

fn parse_args(args: &[String]) -> ParseOutcome {
    if args.is_empty() {
        return ParseOutcome::Fallthrough;
    }

    let mut json = false;
    let mut state_dir: Option<PathBuf> = None;
    let mut idx = 0usize;

    // Allow leading global flags (`--json`, `--state-dir`) before `daemon`.
    while idx < args.len() {
        let arg = args[idx].as_str();
        if arg == "daemon" {
            idx += 1;
            break;
        }
        if arg == "--help" || arg == "-h" {
            return ParseOutcome::Fallthrough;
        }
        let (flag, inline) = split_flag_eq(arg);
        match flag {
            "--json" if inline.is_none() => {
                json = true;
                idx += 1;
            }
            "--state-dir" => {
                idx += 1;
                match take_value(flag, inline, args, &mut idx) {
                    Ok(v) => state_dir = Some(PathBuf::from(v)),
                    Err(e) => return ParseOutcome::UsageError(e),
                }
            }
            _ => return ParseOutcome::Fallthrough,
        }
    }

    // If we never saw `"daemon"`, fall through.
    if idx == 0 || (idx <= args.len() && args.get(idx - 1).map(String::as_str) != Some("daemon")) {
        return ParseOutcome::Fallthrough;
    }

    let mut socket: Option<PathBuf> = None;
    let mut subcommand: Option<&str> = None;
    let mut workspace: Option<PathBuf> = None;
    let mut out: Option<PathBuf> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut trace_out: Option<PathBuf> = None;
    let mut manifest: Option<PathBuf> = None;
    let mut full_link = true;
    let mut stamp_provenance = false;
    let mut query_expr: Option<String> = None;

    while idx < args.len() {
        let raw = args[idx].as_str();
        if raw == "--help" || raw == "-h" {
            return ParseOutcome::Fallthrough;
        }

        if raw.starts_with('-') {
            let (flag, inline) = split_flag_eq(raw);
            idx += 1;
            match flag {
                "--json" if inline.is_none() => {
                    json = true;
                }
                "--socket" => match take_value(flag, inline, args, &mut idx) {
                    Ok(v) => socket = Some(PathBuf::from(v)),
                    Err(e) => return ParseOutcome::UsageError(e),
                },
                "--state-dir" => match take_value(flag, inline, args, &mut idx) {
                    Ok(v) => state_dir = Some(PathBuf::from(v)),
                    Err(e) => return ParseOutcome::UsageError(e),
                },
                "--workspace" => {
                    if !matches!(subcommand, Some("query" | "build" | "cargo-build")) {
                        return ParseOutcome::Fallthrough;
                    }
                    match take_value(flag, inline, args, &mut idx) {
                        Ok(v) => workspace = Some(PathBuf::from(v)),
                        Err(e) => return ParseOutcome::UsageError(e),
                    }
                }
                "--out" => {
                    if subcommand != Some("build") {
                        return ParseOutcome::Fallthrough;
                    }
                    match take_value(flag, inline, args, &mut idx) {
                        Ok(v) => out = Some(PathBuf::from(v)),
                        Err(e) => return ParseOutcome::UsageError(e),
                    }
                }
                "--out-dir" => {
                    if !matches!(subcommand, Some("cpp-build" | "cargo-build")) {
                        return ParseOutcome::Fallthrough;
                    }
                    match take_value(flag, inline, args, &mut idx) {
                        Ok(v) => out_dir = Some(PathBuf::from(v)),
                        Err(e) => return ParseOutcome::UsageError(e),
                    }
                }
                "--trace-out" => {
                    if subcommand != Some("build") {
                        return ParseOutcome::Fallthrough;
                    }
                    match take_value(flag, inline, args, &mut idx) {
                        Ok(v) => trace_out = Some(PathBuf::from(v)),
                        Err(e) => return ParseOutcome::UsageError(e),
                    }
                }
                "--manifest" => {
                    if subcommand != Some("cpp-build") {
                        return ParseOutcome::Fallthrough;
                    }
                    match take_value(flag, inline, args, &mut idx) {
                        Ok(v) => manifest = Some(PathBuf::from(v)),
                        Err(e) => return ParseOutcome::UsageError(e),
                    }
                }
                "--full-link" => {
                    if subcommand != Some("build") {
                        return ParseOutcome::Fallthrough;
                    }
                    match parse_bool_flag(flag, inline, args, &mut idx) {
                        Ok(v) => full_link = v,
                        Err(e) => return ParseOutcome::UsageError(e),
                    }
                }
                "--stamp-provenance" => {
                    if subcommand != Some("build") {
                        return ParseOutcome::Fallthrough;
                    }
                    match parse_bool_flag(flag, inline, args, &mut idx) {
                        Ok(v) => stamp_provenance = v,
                        Err(e) => return ParseOutcome::UsageError(e),
                    }
                }
                _ => return ParseOutcome::Fallthrough,
            }
        } else if subcommand.is_none() {
            match raw {
                "status" | "stop" | "query" | "build" | "cpp-build" | "cargo-build" => {
                    subcommand = Some(raw);
                    idx += 1;
                }
                _ => return ParseOutcome::Fallthrough,
            }
        } else if subcommand == Some("query") && query_expr.is_none() {
            query_expr = Some(raw.to_string());
            idx += 1;
        } else {
            return ParseOutcome::Fallthrough;
        }
    }

    let op = match subcommand {
        Some("status") => DaemonOp::Status,
        Some("stop") => DaemonOp::Stop,
        Some("query") => match query_expr {
            Some(expr) => DaemonOp::Query { workspace, expr },
            None => return ParseOutcome::UsageError("daemon query requires <expr>".to_string()),
        },
        Some("build") => match out {
            Some(out) => DaemonOp::Build {
                workspace,
                out,
                trace_out,
                full_link,
                stamp_provenance,
            },
            None => return ParseOutcome::UsageError("daemon build requires --out <dir>".to_string()),
        },
        Some("cpp-build") => match (manifest, out_dir) {
            (Some(manifest), Some(out_dir)) => DaemonOp::CppBuild { manifest, out_dir },
            (None, _) => {
                return ParseOutcome::UsageError(
                    "daemon cpp-build requires --manifest <path>".to_string(),
                );
            }
            (_, None) => {
                return ParseOutcome::UsageError(
                    "daemon cpp-build requires --out-dir <dir>".to_string(),
                );
            }
        },
        Some("cargo-build") => match out_dir {
            Some(out_dir) => DaemonOp::CargoBuild { workspace, out_dir },
            None => {
                return ParseOutcome::UsageError(
                    "daemon cargo-build requires --out-dir <dir>".to_string(),
                );
            }
        },
        _ => return ParseOutcome::Fallthrough,
    };

    ParseOutcome::Daemon(DaemonInvocation {
        socket,
        state_dir,
        json,
        op,
    })
}

fn resolve_socket_path(socket: Option<&Path>, state_dir: Option<&Path>) -> PathBuf {
    if let Some(sock) = socket {
        return sock.to_path_buf();
    }
    let resolved_state = if let Some(dir) = state_dir {
        dir.to_path_buf()
    } else if let Some(val) = env::var_os("CRUNCH_STATE_DIR").filter(|v| !v.is_empty()) {
        PathBuf::from(val)
    } else if let Some(val) = env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        PathBuf::from(val).join("crunch")
    } else if let Some(val) = env::var_os("HOME").filter(|v| !v.is_empty()) {
        PathBuf::from(val).join(".local/state/crunch")
    } else {
        PathBuf::from("/tmp/.local/state/crunch")
    };
    resolved_state.join("mantled.sock")
}

fn push_json_escaped_str(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn path_to_str(path: &Path) -> Result<&str, String> {
    path.to_str()
        .ok_or_else(|| format!("non-UTF-8 path not supported in JSON RPC: {}", path.display()))
}

fn resolve_workspace(workspace: Option<&Path>) -> Result<PathBuf, String> {
    match workspace {
        Some(dir) => Ok(dir.to_path_buf()),
        None => env::current_dir().map_err(|e| format!("resolving current directory: {e}")),
    }
}

fn encode_request_json(op: &DaemonOp) -> Result<String, String> {
    let mut out = String::with_capacity(256);
    match op {
        DaemonOp::Status => out.push_str(r#"{"op":"ping"}"#),
        DaemonOp::Stop => out.push_str(r#"{"op":"shutdown"}"#),
        DaemonOp::Query { workspace, expr } => {
            let ws = resolve_workspace(workspace.as_deref())?;
            let ws_str = path_to_str(&ws)?;
            out.push_str(r#"{"op":"query","workspace":"#);
            push_json_escaped_str(&mut out, ws_str);
            out.push_str(r#","expr":"#);
            push_json_escaped_str(&mut out, expr);
            out.push('}');
        }
        DaemonOp::Build {
            workspace,
            out: out_dir,
            trace_out,
            full_link,
            stamp_provenance,
        } => {
            let ws = resolve_workspace(workspace.as_deref())?;
            let ws_str = path_to_str(&ws)?;
            let out_str = path_to_str(out_dir)?;
            out.push_str(r#"{"op":"build_workspace","workspace":"#);
            push_json_escaped_str(&mut out, ws_str);
            out.push_str(r#","out_dir":"#);
            push_json_escaped_str(&mut out, out_str);
            out.push_str(r#","trace_out":"#);
            if let Some(trace) = trace_out {
                push_json_escaped_str(&mut out, path_to_str(trace)?);
            } else {
                out.push_str("null");
            }
            out.push_str(r#","full_link":"#);
            out.push_str(if *full_link { "true" } else { "false" });
            out.push_str(r#","stamp_provenance":"#);
            out.push_str(if *stamp_provenance { "true" } else { "false" });
            out.push('}');
        }
        DaemonOp::CppBuild { manifest, out_dir } => {
            let manifest_str = path_to_str(manifest)?;
            let out_str = path_to_str(out_dir)?;
            out.push_str(r#"{"op":"build_cpp_abi","manifest":"#);
            push_json_escaped_str(&mut out, manifest_str);
            out.push_str(r#","out_dir":"#);
            push_json_escaped_str(&mut out, out_str);
            out.push('}');
        }
        DaemonOp::CargoBuild { workspace, out_dir } => {
            let ws = resolve_workspace(workspace.as_deref())?;
            let ws_str = path_to_str(&ws)?;
            let out_str = path_to_str(out_dir)?;
            out.push_str(r#"{"op":"build_cargo_full","workspace":"#);
            push_json_escaped_str(&mut out, ws_str);
            out.push_str(r#","out_dir":"#);
            push_json_escaped_str(&mut out, out_str);
            out.push('}');
        }
    }
    Ok(out)
}

fn parse_json_string_at(bytes: &[u8], start: usize) -> Option<(String, usize)> {
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut i = start + 1;
    let mut out = String::new();
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            return Some((out, i + 1));
        }
        if b == b'\\' {
            i += 1;
            let esc = *bytes.get(i)?;
            match esc {
                b'"' => out.push('"'),
                b'\\' => out.push('\\'),
                b'/' => out.push('/'),
                b'b' => out.push('\u{0008}'),
                b'f' => out.push('\u{000C}'),
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                b'u' => {
                    let hex_slice = bytes.get(i + 1..i + 5)?;
                    let hex_str = std::str::from_utf8(hex_slice).ok()?;
                    let code = u32::from_str_radix(hex_str, 16).ok()?;
                    if let Some(ch) = char::from_u32(code) {
                        out.push(ch);
                    }
                    i += 4;
                }
                other => out.push(other as char),
            }
            i += 1;
            continue;
        }
        if b < 0x80 {
            out.push(b as char);
            i += 1;
            continue;
        }
        let end_slice = (i + 4).min(bytes.len());
        let s = match std::str::from_utf8(&bytes[i..end_slice]) {
            Ok(valid) => valid,
            Err(err) if err.valid_up_to() > 0 => {
                std::str::from_utf8(&bytes[i..i + err.valid_up_to()]).ok()?
            }
            Err(_) => return None,
        };
        let ch = s.chars().next()?;
        out.push(ch);
        i += ch.len_utf8();
    }
    None
}

fn skip_json_string_at(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start) != Some(&b'"') {
        return None;
    }
    let mut i = start + 1;
    while i < bytes.len() {
        match bytes[i] {
            b'"' => return Some(i + 1),
            b'\\' => {
                i += 2;
            }
            _ => {
                i += 1;
            }
        }
    }
    None
}

fn skip_ws(bytes: &[u8], mut i: usize) -> usize {
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn skip_json_value(bytes: &[u8], start: usize) -> Option<usize> {
    let i = skip_ws(bytes, start);
    let b = *bytes.get(i)?;
    match b {
        b'"' => skip_json_string_at(bytes, i),
        b'{' | b'[' => {
            let mut depth = 0usize;
            let mut j = i;
            while j < bytes.len() {
                match bytes[j] {
                    b'"' => {
                        j = skip_json_string_at(bytes, j)?;
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            return Some(j + 1);
                        }
                    }
                    _ => {}
                }
                j += 1;
            }
            None
        }
        _ => {
            let mut j = i;
            while j < bytes.len()
                && !matches!(bytes[j], b',' | b'}' | b']')
                && !bytes[j].is_ascii_whitespace()
            {
                j += 1;
            }
            Some(j)
        }
    }
}

fn find_top_level_field<'a>(json: &'a str, target_key: &str) -> Option<&'a str> {
    let bytes = json.as_bytes();
    let mut i = skip_ws(bytes, 0);
    if bytes.get(i) != Some(&b'{') {
        return None;
    }
    i += 1;
    loop {
        i = skip_ws(bytes, i);
        if i >= bytes.len() || bytes[i] == b'}' {
            return None;
        }
        let (key, next) = parse_json_string_at(bytes, i)?;
        i = skip_ws(bytes, next);
        if bytes.get(i) != Some(&b':') {
            return None;
        }
        i = skip_ws(bytes, i + 1);
        let val_start = i;
        let val_end = skip_json_value(bytes, val_start)?;
        if key == target_key {
            return Some(&json[val_start..val_end]);
        }
        i = skip_ws(bytes, val_end);
        match bytes.get(i) {
            Some(b',') => i += 1,
            Some(b'}') | None => return None,
            _ => return None,
        }
    }
}

fn extract_json_string(json: &str, key: &str) -> Option<String> {
    let raw = find_top_level_field(json, key)?;
    let (s, _) = parse_json_string_at(raw.as_bytes(), 0)?;
    Some(s)
}

fn extract_json_u64(json: &str, key: &str) -> Option<u64> {
    let raw = find_top_level_field(json, key)?;
    raw.trim().parse::<u64>().ok()
}

fn extract_json_array_len(json: &str, key: &str) -> Option<usize> {
    let raw = find_top_level_field(json, key)?;
    let bytes = raw.as_bytes();
    let mut i = skip_ws(bytes, 0);
    if bytes.get(i) != Some(&b'[') {
        return None;
    }
    i = skip_ws(bytes, i + 1);
    if bytes.get(i) == Some(&b']') {
        return Some(0);
    }
    let mut count = 0usize;
    loop {
        let end = skip_json_value(bytes, i)?;
        count += 1;
        i = skip_ws(bytes, end);
        match bytes.get(i) {
            Some(b',') => i = skip_ws(bytes, i + 1),
            Some(b']') => return Some(count),
            _ => return None,
        }
    }
}

fn extract_json_string_array(json: &str, key: &str) -> Option<Vec<String>> {
    let raw = find_top_level_field(json, key)?;
    let bytes = raw.as_bytes();
    let mut i = skip_ws(bytes, 0);
    if bytes.get(i) != Some(&b'[') {
        return None;
    }
    i = skip_ws(bytes, i + 1);
    let mut items = Vec::new();
    if bytes.get(i) == Some(&b']') {
        return Some(items);
    }
    loop {
        let (s, end) = parse_json_string_at(bytes, i)?;
        items.push(s);
        i = skip_ws(bytes, end);
        match bytes.get(i) {
            Some(b',') => i = skip_ws(bytes, i + 1),
            Some(b']') => return Some(items),
            _ => return None,
        }
    }
}

fn format_error_json(msg: &str) -> String {
    let mut out = String::with_capacity(msg.len() + 32);
    out.push_str(r#"{"status":"error","message":"#);
    push_json_escaped_str(&mut out, msg);
    out.push('}');
    out
}

fn format_human_summary(resp_line: &str) -> String {
    match extract_json_string(resp_line, "status").as_deref() {
        Some("pong") => {
            let version = extract_json_string(resp_line, "version").unwrap_or_default();
            let pid = extract_json_u64(resp_line, "pid").unwrap_or(0);
            let epoch = extract_json_u64(resp_line, "dice_epoch").unwrap_or(0);
            let watched = extract_json_array_len(resp_line, "watched_dirs").unwrap_or(0);
            let peers = extract_json_array_len(resp_line, "fleet_peers").unwrap_or(0);
            let pubkey = extract_json_string(resp_line, "signing_pubkey_hex").unwrap_or_default();
            let pubkey_prefix = &pubkey[..pubkey.len().min(16)];
            let sandbox = extract_json_string(resp_line, "sandbox_hash").unwrap_or_default();
            format!(
                "mantled v{version} pid={pid} epoch={epoch} watched={watched} fleet_peers={peers} pubkey={pubkey_prefix} sandbox={sandbox}"
            )
        }
        Some("build_workspace") => {
            let crates = extract_json_u64(resp_line, "crate_count").unwrap_or(0);
            let rmeta = extract_json_u64(resp_line, "compiled_rmeta").unwrap_or(0);
            let rlibs = extract_json_u64(resp_line, "compiled_rlibs").unwrap_or(0);
            let bins = extract_json_u64(resp_line, "linked_bins").unwrap_or(0);
            let skips =
                extract_json_u64(resp_line, "skipped_downstream_via_early_cutoff").unwrap_or(0);
            let stamped = extract_json_array_len(resp_line, "stamped_binaries").unwrap_or(0);
            let elapsed = extract_json_u64(resp_line, "elapsed_ms").unwrap_or(0);
            format!(
                "mantled build: crates={crates} rmeta={rmeta} rlibs={rlibs} bins={bins} early_cutoff_skips={skips} stamped={stamped} ({elapsed} ms)"
            )
        }
        Some("build_cpp_abi_result") => {
            let libs = extract_json_u64(resp_line, "compiled_libs").unwrap_or(0);
            let bins = extract_json_u64(resp_line, "linked_bins").unwrap_or(0);
            let skips =
                extract_json_u64(resp_line, "skipped_downstream_via_abi_cutoff").unwrap_or(0);
            let unchanged = extract_json_u64(resp_line, "skipped_unchanged").unwrap_or(0);
            let elapsed = extract_json_u64(resp_line, "elapsed_ms").unwrap_or(0);
            format!(
                "mantled cpp-build: libs={libs} bins={bins} abi_cutoff_skips={skips} unchanged={unchanged} ({elapsed} ms)"
            )
        }
        Some("build_cargo_full_result") => {
            let build_scripts = extract_json_u64(resp_line, "executed_build_scripts").unwrap_or(0);
            let proc_macros = extract_json_u64(resp_line, "compiled_proc_macros").unwrap_or(0);
            let ext = extract_json_u64(resp_line, "compiled_external_crates").unwrap_or(0);
            let libs = extract_json_u64(resp_line, "compiled_workspace_libs").unwrap_or(0);
            let bins = extract_json_u64(resp_line, "linked_bins").unwrap_or(0);
            let cas_hits = extract_json_u64(resp_line, "cas_hits").unwrap_or(0);
            let elapsed = extract_json_u64(resp_line, "elapsed_ms").unwrap_or(0);
            format!(
                "mantled cargo-build: build_scripts={build_scripts} proc_macros={proc_macros} ext={ext} libs={libs} bins={bins} cas_hits={cas_hits} ({elapsed} ms)"
            )
        }
        Some("query_result") => {
            if let Some(targets) = extract_json_string_array(resp_line, "targets") {
                targets.join("\n")
            } else {
                resp_line.to_string()
            }
        }
        Some("shutdown_ack") => "mantled stopped cleanly".to_string(),
        _ => resp_line.to_string(),
    }
}

#[cfg(unix)]
fn send_daemon_rpc(socket_path: &Path, request_json: &str) -> Result<String, String> {
    let mut stream = UnixStream::connect(socket_path).map_err(|e| {
        format!(
            "failed to connect to mantled socket {}: {e}",
            socket_path.display()
        )
    })?;
    stream
        .write_all(request_json.as_bytes())
        .and_then(|()| stream.write_all(b"\n"))
        .and_then(|()| stream.flush())
        .map_err(|e| format!("failed to write request to mantled: {e}"))?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let n = reader
        .read_line(&mut line)
        .map_err(|e| format!("failed to read response from mantled: {e}"))?;
    if n == 0 {
        return Err("mantled closed connection without responding".to_string());
    }
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

#[cfg(not(unix))]
fn send_daemon_rpc(_socket_path: &Path, _request_json: &str) -> Result<String, String> {
    Err("Unix domain sockets are only supported on Unix platforms".to_string())
}

fn execute_daemon_invocation(
    inv: &DaemonInvocation,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> ExitCode {
    let socket_path = resolve_socket_path(inv.socket.as_deref(), inv.state_dir.as_deref());
    let req_json = match encode_request_json(&inv.op) {
        Ok(j) => j,
        Err(msg) => {
            if inv.json {
                let _ = writeln!(stderr, "{}", format_error_json(&msg));
            } else {
                let _ = writeln!(stderr, "error: {msg}");
            }
            return ExitCode::FAILURE;
        }
    };

    let resp_line = match send_daemon_rpc(&socket_path, &req_json) {
        Ok(line) => line,
        Err(msg) => {
            if inv.json {
                let _ = writeln!(stderr, "{}", format_error_json(&msg));
            } else {
                let _ = writeln!(stderr, "error: {msg}");
            }
            return ExitCode::FAILURE;
        }
    };

    if extract_json_string(&resp_line, "status").as_deref() == Some("error") {
        if inv.json {
            let _ = writeln!(stderr, "{resp_line}");
        } else {
            let msg = extract_json_string(&resp_line, "message")
                .unwrap_or_else(|| resp_line.clone());
            let _ = writeln!(stderr, "error: {msg}");
        }
        return ExitCode::FAILURE;
    }

    if inv.json {
        let _ = writeln!(stdout, "{resp_line}");
    } else {
        let summary = format_human_summary(&resp_line);
        if !summary.is_empty() {
            let _ = writeln!(stdout, "{summary}");
        }
    }
    ExitCode::SUCCESS
}

fn find_mantle_core_binary() -> PathBuf {
    if let Ok(exe) = env::current_exe()
        && let Some(parent) = exe.parent()
    {
        let sibling = parent.join("mantle-core");
        if sibling.is_file() {
            return sibling;
        }
    }
    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join("mantle-core");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from("mantle-core")
}

fn exec_mantle_core(raw_args: &[OsString]) -> ExitCode {
    let bin = find_mantle_core_binary();
    let mut cmd = Command::new(&bin);
    cmd.args(raw_args);

    #[cfg(unix)]
    {
        let err = cmd.exec();
        eprintln!(
            "error: failed to exec {} ({err})",
            bin.display()
        );
        ExitCode::FAILURE
    }

    #[cfg(not(unix))]
    {
        match cmd.status() {
            Ok(status) => {
                if status.success() {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                }
            }
            Err(err) => {
                eprintln!("error: failed to run {} ({err})", bin.display());
                ExitCode::FAILURE
            }
        }
    }
}

fn main() -> ExitCode {
    let raw_args: Vec<OsString> = env::args_os().skip(1).collect();

    // If any argument is non-UTF-8, delegate directly to mantle-core.
    let utf8_args: Option<Vec<String>> = raw_args
        .iter()
        .map(|a| a.to_str().map(ToOwned::to_owned))
        .collect();

    let Some(args) = utf8_args else {
        return exec_mantle_core(&raw_args);
    };

    match parse_args(&args) {
        ParseOutcome::Daemon(inv) => {
            let mut out = std::io::stdout().lock();
            let mut err = std::io::stderr().lock();
            execute_daemon_invocation(&inv, &mut out, &mut err)
        }
        ParseOutcome::Fallthrough => exec_mantle_core(&raw_args),
        ParseOutcome::UsageError(msg) => {
            eprintln!("error: {msg}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sv(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn json_escaping_and_error_extraction() {
        let mut escaped = String::new();
        push_json_escaped_str(&mut escaped, "a\"b\\c\nd\te\u{0007}");
        assert_eq!(escaped, "\"a\\\"b\\\\c\\nd\\te\\u0007\"");

        let err_json = r#"{"status":"error","message":"failed \"build\" at line 1\nsee /tmp\\out"}"#;
        assert_eq!(extract_json_string(err_json, "status").as_deref(), Some("error"));
        assert_eq!(
            extract_json_string(err_json, "message").as_deref(),
            Some("failed \"build\" at line 1\nsee /tmp\\out")
        );

        // Nested "status" inside "report" must not shadow top-level "status".
        let nested = r#"{"report":{"status":"error","message":"inner"},"status":"build_workspace","crate_count":12,"compiled_rmeta":2,"compiled_rlibs":2,"linked_bins":1,"skipped_downstream_via_early_cutoff":9,"stamped_binaries":["/a","/b"],"elapsed_ms":42}"#;
        assert_eq!(
            extract_json_string(nested, "status").as_deref(),
            Some("build_workspace")
        );
        assert_eq!(extract_json_u64(nested, "crate_count"), Some(12));
        assert_eq!(extract_json_array_len(nested, "stamped_binaries"), Some(2));
        assert_eq!(
            format_human_summary(nested),
            "mantled build: crates=12 rmeta=2 rlibs=2 bins=1 early_cutoff_skips=9 stamped=2 (42 ms)"
        );
    }

    #[test]
    fn parses_all_daemon_subcommands_and_flags() {
        // status + --socket + --json
        assert_eq!(
            parse_args(&sv(&["daemon", "--socket", "/tmp/m.sock", "--json", "status"])),
            ParseOutcome::Daemon(DaemonInvocation {
                socket: Some(PathBuf::from("/tmp/m.sock")),
                state_dir: None,
                json: true,
                op: DaemonOp::Status,
            })
        );

        // stop with leading --json and --state-dir
        assert_eq!(
            parse_args(&sv(&["--json", "--state-dir=/tmp/st", "daemon", "stop"])),
            ParseOutcome::Daemon(DaemonInvocation {
                socket: None,
                state_dir: Some(PathBuf::from("/tmp/st")),
                json: true,
                op: DaemonOp::Stop,
            })
        );

        // query with --workspace
        assert_eq!(
            parse_args(&sv(&[
                "daemon",
                "query",
                "rdeps(//...)",
                "--workspace",
                "/ws"
            ])),
            ParseOutcome::Daemon(DaemonInvocation {
                socket: None,
                state_dir: None,
                json: false,
                op: DaemonOp::Query {
                    workspace: Some(PathBuf::from("/ws")),
                    expr: "rdeps(//...)".to_string(),
                },
            })
        );

        // build defaults full_link=true, stamp_provenance=false
        assert_eq!(
            parse_args(&sv(&["daemon", "build", "--out", "/tmp/out"])),
            ParseOutcome::Daemon(DaemonInvocation {
                socket: None,
                state_dir: None,
                json: false,
                op: DaemonOp::Build {
                    workspace: None,
                    out: PathBuf::from("/tmp/out"),
                    trace_out: None,
                    full_link: true,
                    stamp_provenance: false,
                },
            })
        );

        // build with --full-link=false, --stamp-provenance, --trace-out
        assert_eq!(
            parse_args(&sv(&[
                "daemon",
                "--socket=/tmp/x.sock",
                "build",
                "--workspace",
                "/ws",
                "--out",
                "/out",
                "--trace-out",
                "/trace.json",
                "--full-link=false",
                "--stamp-provenance",
                "--json"
            ])),
            ParseOutcome::Daemon(DaemonInvocation {
                socket: Some(PathBuf::from("/tmp/x.sock")),
                state_dir: None,
                json: true,
                op: DaemonOp::Build {
                    workspace: Some(PathBuf::from("/ws")),
                    out: PathBuf::from("/out"),
                    trace_out: Some(PathBuf::from("/trace.json")),
                    full_link: false,
                    stamp_provenance: true,
                },
            })
        );

        // cpp-build
        assert_eq!(
            parse_args(&sv(&[
                "daemon",
                "--socket",
                "/tmp/c.sock",
                "cpp-build",
                "--manifest",
                "/ws/cpp.json",
                "--out-dir",
                "/tmp/cpp-out",
                "--json"
            ])),
            ParseOutcome::Daemon(DaemonInvocation {
                socket: Some(PathBuf::from("/tmp/c.sock")),
                state_dir: None,
                json: true,
                op: DaemonOp::CppBuild {
                    manifest: PathBuf::from("/ws/cpp.json"),
                    out_dir: PathBuf::from("/tmp/cpp-out"),
                },
            })
        );

        // cargo-build
        assert_eq!(
            parse_args(&sv(&[
                "daemon",
                "cargo-build",
                "--workspace",
                "/ws/cargo",
                "--out-dir",
                "/tmp/cargo-out"
            ])),
            ParseOutcome::Daemon(DaemonInvocation {
                socket: None,
                state_dir: None,
                json: false,
                op: DaemonOp::CargoBuild {
                    workspace: Some(PathBuf::from("/ws/cargo")),
                    out_dir: PathBuf::from("/tmp/cargo-out"),
                },
            })
        );
    }

    #[test]
    fn falls_through_on_non_daemon_and_help_and_unknown_flags() {
        assert_eq!(parse_args(&sv(&[])), ParseOutcome::Fallthrough);
        assert_eq!(parse_args(&sv(&["--help"])), ParseOutcome::Fallthrough);
        assert_eq!(parse_args(&sv(&["build", "."])), ParseOutcome::Fallthrough);
        assert_eq!(
            parse_args(&sv(&["serve", "daemon"])),
            ParseOutcome::Fallthrough
        );
        assert_eq!(
            parse_args(&sv(&["daemon", "--help"])),
            ParseOutcome::Fallthrough
        );
        assert_eq!(
            parse_args(&sv(&["daemon", "build", "-h"])),
            ParseOutcome::Fallthrough
        );
        assert_eq!(
            parse_args(&sv(&["daemon", "unknown-subcmd"])),
            ParseOutcome::Fallthrough
        );
        assert_eq!(
            parse_args(&sv(&["daemon", "status", "--bogus"])),
            ParseOutcome::Fallthrough
        );
    }

    #[test]
    fn encodes_exact_wire_json() {
        assert_eq!(encode_request_json(&DaemonOp::Status).unwrap(), r#"{"op":"ping"}"#);
        assert_eq!(encode_request_json(&DaemonOp::Stop).unwrap(), r#"{"op":"shutdown"}"#);
        assert_eq!(
            encode_request_json(&DaemonOp::Query {
                workspace: Some(PathBuf::from("/ws")),
                expr: "deps(//a)".to_string(),
            })
            .unwrap(),
            r#"{"op":"query","workspace":"/ws","expr":"deps(//a)"}"#
        );
        assert_eq!(
            encode_request_json(&DaemonOp::Build {
                workspace: Some(PathBuf::from("/ws")),
                out: PathBuf::from("/out"),
                trace_out: None,
                full_link: true,
                stamp_provenance: false,
            })
            .unwrap(),
            r#"{"op":"build_workspace","workspace":"/ws","out_dir":"/out","trace_out":null,"full_link":true,"stamp_provenance":false}"#
        );
        assert_eq!(
            encode_request_json(&DaemonOp::CppBuild {
                manifest: PathBuf::from("/ws/m.json"),
                out_dir: PathBuf::from("/out"),
            })
            .unwrap(),
            r#"{"op":"build_cpp_abi","manifest":"/ws/m.json","out_dir":"/out"}"#
        );
        assert_eq!(
            encode_request_json(&DaemonOp::CargoBuild {
                workspace: Some(PathBuf::from("/ws")),
                out_dir: PathBuf::from("/out"),
            })
            .unwrap(),
            r#"{"op":"build_cargo_full","workspace":"/ws","out_dir":"/out"}"#
        );
    }

    #[cfg(unix)]
    #[test]
    fn live_unix_listener_roundtrip_status_build_cpp_build_and_error() {
        use std::os::unix::net::UnixListener;
        use std::thread;

        let dir = env::temp_dir().join(format!(
            "mantle-client-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("mantled.sock");
        let listener = UnixListener::bind(&sock_path).unwrap();

        let server = thread::spawn(move || {
            for expected_idx in 0..4 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut req = String::new();
                reader.read_line(&mut req).unwrap();
                let req = req.trim();

                let resp = match expected_idx {
                    0 => {
                        assert_eq!(req, r#"{"op":"ping"}"#);
                        r#"{"status":"pong","version":"0.1.0","pid":42,"dice_epoch":7,"watched_dirs":["/ws"],"fleet_peers":[],"sandbox_hash":"abc","signing_pubkey_hex":"0123456789abcdef9999"}"#
                    }
                    1 => {
                        assert!(req.contains(r#""op":"build_workspace""#));
                        assert!(req.contains(r#""full_link":true"#));
                        r#"{"status":"build_workspace","crate_count":5,"compiled_rmeta":1,"compiled_rlibs":1,"linked_bins":1,"skipped_downstream_via_early_cutoff":4,"stamped_binaries":[],"elapsed_ms":12}"#
                    }
                    2 => {
                        assert_eq!(
                            req,
                            r#"{"op":"build_cpp_abi","manifest":"/ws/m.json","out_dir":"/out"}"#
                        );
                        r#"{"status":"build_cpp_abi_result","compiled_libs":3,"linked_bins":1,"skipped_downstream_via_abi_cutoff":2,"skipped_unchanged":14,"elapsed_ms":8}"#
                    }
                    3 => {
                        assert_eq!(req, r#"{"op":"shutdown"}"#);
                        r#"{"status":"error","message":"simulated daemon error"}"#
                    }
                    _ => unreachable!(),
                };
                stream.write_all(resp.as_bytes()).unwrap();
                stream.write_all(b"\n").unwrap();
                stream.flush().unwrap();
            }
        });

        // 1. status (human summary)
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = execute_daemon_invocation(
            &DaemonInvocation {
                socket: Some(sock_path.clone()),
                state_dir: None,
                json: false,
                op: DaemonOp::Status,
            },
            &mut out,
            &mut err,
        );
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(err.is_empty());
        assert_eq!(
            String::from_utf8(out).unwrap().trim(),
            "mantled v0.1.0 pid=42 epoch=7 watched=1 fleet_peers=0 pubkey=0123456789abcdef sandbox=abc"
        );

        // 2. build (--json)
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = execute_daemon_invocation(
            &DaemonInvocation {
                socket: Some(sock_path.clone()),
                state_dir: None,
                json: true,
                op: DaemonOp::Build {
                    workspace: Some(PathBuf::from("/ws")),
                    out: PathBuf::from("/out"),
                    trace_out: None,
                    full_link: true,
                    stamp_provenance: false,
                },
            },
            &mut out,
            &mut err,
        );
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(err.is_empty());
        assert!(String::from_utf8(out).unwrap().contains(r#""status":"build_workspace""#));

        // 3. cpp-build (human summary)
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = execute_daemon_invocation(
            &DaemonInvocation {
                socket: Some(sock_path.clone()),
                state_dir: None,
                json: false,
                op: DaemonOp::CppBuild {
                    manifest: PathBuf::from("/ws/m.json"),
                    out_dir: PathBuf::from("/out"),
                },
            },
            &mut out,
            &mut err,
        );
        assert_eq!(code, ExitCode::SUCCESS);
        assert!(err.is_empty());
        assert_eq!(
            String::from_utf8(out).unwrap().trim(),
            "mantled cpp-build: libs=3 bins=1 abi_cutoff_skips=2 unchanged=14 (8 ms)"
        );

        // 4. error response -> non-zero exit code + message on stderr
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = execute_daemon_invocation(
            &DaemonInvocation {
                socket: Some(sock_path.clone()),
                state_dir: None,
                json: false,
                op: DaemonOp::Stop,
            },
            &mut out,
            &mut err,
        );
        assert_eq!(code, ExitCode::FAILURE);
        assert!(out.is_empty());
        assert_eq!(
            String::from_utf8(err).unwrap().trim(),
            "error: simulated daemon error"
        );

        server.join().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
