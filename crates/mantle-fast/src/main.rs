//! Ultra-lightweight, zero-dependency thin client for `mantle fast-daemon`.
//!
//! Connects to the local Unix socket (`$MANTLE_FAST_SOCKET`,
//! `$XDG_RUNTIME_DIR/mantle-fast.sock`, or `$HOME/.cache/mantle/mantle-fast.sock`),
//! dispatches hot read-only / cached commands in sub-millisecond wall time, and
//! transparently `exec`s the full `mantle` binary whenever the daemon is unavailable
//! or returns `FALLBACK`.

use std::env;
use std::io;
use std::io::Read;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::Command;
use std::process::ExitCode;
use std::time::Duration;

unsafe extern "C" {
    fn geteuid() -> u32;
}

const MAGIC: &[u8; 6] = b"MFST01";
const RESP_HANDLED: u8 = 0;
const RESP_EXEC_LOCAL: u8 = 1;
const RESP_FALLBACK: u8 = 2;
const MAX_PAYLOAD: usize = 64 * 1024 * 1024;

const FORWARD_ENV_KEYS: &[&str] = &[
    "HOME",
    "XDG_CACHE_HOME",
    "PATH",
    "MANTLE_MESH_HEALTH_CACHE_DIR",
    "MANTLE_MESH_HEALTH_CACHE_TTL_MS",
    "MANTLE_DISABLE_NIX_DAEMON_FASTPATH",
    "MANTLE_NIX_DAEMON_SOCKET",
];

fn socket_path() -> io::Result<PathBuf> {
    if let Some(p) = env::var_os("MANTLE_FAST_SOCKET")
        && !p.is_empty()
    {
        return Ok(PathBuf::from(p));
    }
    if let Some(dir) = env::var_os("XDG_RUNTIME_DIR")
        && !dir.is_empty()
    {
        return Ok(PathBuf::from(dir).join("mantle-fast.sock"));
    }
    if let Some(home) = env::var_os("HOME")
        && !home.is_empty()
    {
        return Ok(PathBuf::from(home).join(".cache").join("mantle").join("mantle-fast.sock"));
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "MANTLE_FAST_SOCKET, XDG_RUNTIME_DIR, and HOME are all unset",
    ))
}

fn connect_verified_socket() -> io::Result<UnixStream> {
    let sock = socket_path()?;
    let meta = std::fs::symlink_metadata(&sock)?;
    let ft = meta.file_type();
    if ft.is_symlink() || !ft.is_socket() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "mantle-fast socket path is not a local Unix socket",
        ));
    }
    let euid = unsafe { geteuid() };
    if meta.uid() != euid {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "mantle-fast socket is owned by a different UID"));
    }
    UnixStream::connect(&sock)
}

fn resolve_full_mantle_bin() -> PathBuf {
    if let Some(bin) = env::var_os("MANTLE_BIN")
        && !bin.is_empty()
    {
        return PathBuf::from(bin);
    }
    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("mantle");
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from("mantle")
}

fn fallback_exec(args: &[std::ffi::OsString]) -> ExitCode {
    let bin = resolve_full_mantle_bin();
    let err = Command::new(&bin).args(args).exec();
    eprintln!("mantle-fast: fallback exec '{}' failed: {err}", bin.display());
    ExitCode::from(127)
}

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
    put_u32(out, len);
    out.extend_from_slice(bytes);
}

fn read_u8<R: Read>(r: &mut R) -> io::Result<u8> {
    let mut b = [0u8; 1];
    r.read_exact(&mut b)?;
    Ok(b[0])
}

fn read_u32<R: Read>(r: &mut R) -> io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn read_i32<R: Read>(r: &mut R) -> io::Result<i32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(i32::from_le_bytes(b))
}

fn read_vec<R: Read>(r: &mut R) -> io::Result<Vec<u8>> {
    let len = read_u32(r)? as usize;
    if len > MAX_PAYLOAD {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "payload exceeds bound"));
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

fn try_dispatch(args: &[std::ffi::OsString]) -> io::Result<Option<ExitCode>> {
    let mut stream = connect_verified_socket()?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;

    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let mut req = Vec::with_capacity(512);
    req.extend_from_slice(MAGIC);
    put_bytes(&mut req, cwd.as_os_str().as_bytes());
    put_u32(&mut req, u32::try_from(args.len()).unwrap_or(0));
    for a in args {
        put_bytes(&mut req, a.as_bytes());
    }
    let mut env_pairs: Vec<(&str, std::ffi::OsString)> = Vec::new();
    for &k in FORWARD_ENV_KEYS {
        if let Some(v) = env::var_os(k) {
            env_pairs.push((k, v));
        }
    }
    put_u32(&mut req, u32::try_from(env_pairs.len()).unwrap_or(0));
    for (k, v) in &env_pairs {
        put_bytes(&mut req, k.as_bytes());
        put_bytes(&mut req, v.as_bytes());
    }
    stream.write_all(&req)?;
    stream.flush()?;

    let kind = read_u8(&mut stream)?;
    match kind {
        RESP_HANDLED => {
            let code = read_i32(&mut stream)?;
            let stdout_bytes = read_vec(&mut stream)?;
            let stderr_bytes = read_vec(&mut stream)?;
            if !stdout_bytes.is_empty() {
                let mut out = io::stdout().lock();
                out.write_all(&stdout_bytes)?;
                out.flush()?;
            }
            if !stderr_bytes.is_empty() {
                let mut err = io::stderr().lock();
                err.write_all(&stderr_bytes)?;
                err.flush()?;
            }
            Ok(Some(ExitCode::from(u8::try_from(code).unwrap_or(1))))
        }
        RESP_EXEC_LOCAL => {
            let program = std::ffi::OsString::from_vec(read_vec(&mut stream)?);
            let argc = read_u32(&mut stream)? as usize;
            let mut exec_args = Vec::with_capacity(argc.min(1024));
            for _ in 0..argc {
                exec_args.push(std::ffi::OsString::from_vec(read_vec(&mut stream)?));
            }
            let new_path = std::ffi::OsString::from_vec(read_vec(&mut stream)?);
            let mut cmd = Command::new(&program);
            cmd.args(&exec_args);
            if !new_path.is_empty() {
                cmd.env("PATH", new_path);
            }
            let err = cmd.exec();
            Err(err)
        }
        RESP_FALLBACK => Ok(None),
        _ => Err(io::Error::new(io::ErrorKind::InvalidData, "unknown response tag")),
    }
}

fn encode_request_frame(req: &mut Vec<u8>, cwd: &[u8], args: &[&[u8]], env_pairs: &[(&str, std::ffi::OsString)]) {
    req.clear();
    req.extend_from_slice(MAGIC);
    put_bytes(req, cwd);
    put_u32(req, u32::try_from(args.len()).unwrap_or(0));
    for a in args {
        put_bytes(req, a);
    }
    put_u32(req, u32::try_from(env_pairs.len()).unwrap_or(0));
    for (k, v) in env_pairs {
        put_bytes(req, k.as_bytes());
        put_bytes(req, v.as_bytes());
    }
}

fn run_batch(input: &str) -> io::Result<ExitCode> {
    let mut stream = connect_verified_socket()?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;

    let cwd = env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    let cwd_bytes = cwd.as_os_str().as_bytes();
    let mut env_pairs: Vec<(&str, std::ffi::OsString)> = Vec::new();
    for &k in FORWARD_ENV_KEYS {
        if let Some(v) = env::var_os(k) {
            env_pairs.push((k, v));
        }
    }

    let mut req = Vec::with_capacity(512);
    let mut out = io::stdout().lock();
    let mut err = io::stderr().lock();
    let mut worst_code: u8 = 0;

    for line in input.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let tokens: Vec<&[u8]> = trimmed.split_whitespace().map(str::as_bytes).collect();
        if tokens.is_empty() {
            continue;
        }
        encode_request_frame(&mut req, cwd_bytes, &tokens, &env_pairs);
        stream.write_all(&req)?;
        stream.flush()?;

        let kind = read_u8(&mut stream)?;
        match kind {
            RESP_HANDLED => {
                let code = read_i32(&mut stream)?;
                let stdout_bytes = read_vec(&mut stream)?;
                let stderr_bytes = read_vec(&mut stream)?;
                if !stdout_bytes.is_empty() {
                    out.write_all(&stdout_bytes)?;
                }
                if !stderr_bytes.is_empty() {
                    err.write_all(&stderr_bytes)?;
                }
                if code != 0 && worst_code == 0 {
                    worst_code = u8::try_from(code).unwrap_or(1);
                }
            }
            RESP_FALLBACK => {
                worst_code = 1;
            }
            _ => return Err(io::Error::new(io::ErrorKind::InvalidData, "unsupported batch response tag")),
        }
    }
    out.flush()?;
    err.flush()?;
    Ok(ExitCode::from(worst_code))
}

fn main() -> ExitCode {
    let args: Vec<std::ffi::OsString> = env::args_os().skip(1).collect();
    if args.len() == 1 && args[0] == "--batch" {
        let mut input = String::new();
        if io::stdin().read_to_string(&mut input).is_ok()
            && let Ok(code) = run_batch(&input)
        {
            return code;
        }
        return ExitCode::from(1);
    }
    if args.len() == 2 && args[0] == "--batch-file" {
        if let Ok(input) = std::fs::read_to_string(&args[1])
            && let Ok(code) = run_batch(&input)
        {
            return code;
        }
        return ExitCode::from(1);
    }
    match try_dispatch(&args) {
        Ok(Some(code)) => code,
        Ok(None) | Err(_) => fallback_exec(&args),
    }
}
