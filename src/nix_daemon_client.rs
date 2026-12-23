//! Minimal, zero-dependency pure-Rust client for the local Nix daemon Unix socket
//! (`/nix/var/nix/daemon-socket/socket`).
//!
//! Used as an opportunistic O(1) fast path for read-only store metadata queries
//! (`path-info`, `nix-store -q --references|--hash|--size`, `why-depends`) on
//! registered `/nix/store` paths. When the socket is unavailable, disabled via
//! `MANTLE_DISABLE_NIX_DAEMON_FASTPATH=1`, or a path is unregistered, callers
//! transparently fall back to Mantle's pure-Rust NAR hasher and Horspool refscanner.

use std::io;
use std::io::BufReader;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use nix_compat::nixhash::NixHash;

const DEFAULT_DAEMON_SOCKET: &str = "/nix/var/nix/daemon-socket/socket";
const ENV_DAEMON_SOCKET: &str = "MANTLE_NIX_DAEMON_SOCKET";
const ENV_DISABLE_FASTPATH: &str = "MANTLE_DISABLE_NIX_DAEMON_FASTPATH";

const WORKER_MAGIC_1: u64 = 0x6e69_7863;
const WORKER_MAGIC_2: u64 = 0x6478_696f;
const CLIENT_PROTOCOL_VERSION: u64 = (1 << 8) | 35; // 1.35
const MIN_SERVER_PROTOCOL_MINOR: u64 = 16;

const OP_QUERY_PATH_INFO: u64 = 26;

const STDERR_NEXT: u64 = 0x6f6c_6d67;
const STDERR_LAST: u64 = 0x616c_7473;
const STDERR_ERROR: u64 = 0x6378_7470;
const STDERR_START_ACTIVITY: u64 = 0x5354_5254;
const STDERR_STOP_ACTIVITY: u64 = 0x5354_4f50;
const STDERR_RESULT: u64 = 0x5253_4c54;

const MAX_WIRE_STRING_BYTES: u64 = 8 * 1024 * 1024;
const MAX_WIRE_LIST_ITEMS: u64 = 262_144;
const MAX_STDERR_FRAMES: usize = 4_096;
const SOCKET_IO_TIMEOUT: Duration = Duration::from_secs(2);

/// Store path metadata returned by `wopQueryPathInfo` over the local Nix daemon socket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DaemonPathInfo {
    pub(crate) deriver: String,
    pub(crate) nar_hash_sri: String,
    pub(crate) nar_size: u64,
    pub(crate) references: Vec<String>,
    pub(crate) signatures: Vec<String>,
}

/// Persistent blocking connection to the local Nix daemon Unix socket.
#[cfg(unix)]
pub(crate) struct NixDaemonClient {
    reader: BufReader<std::os::unix::net::UnixStream>,
    writer: std::os::unix::net::UnixStream,
    negotiated_minor: u64,
}

#[cfg(not(unix))]
pub(crate) struct NixDaemonClient;

impl NixDaemonClient {
    /// Attempt to connect to the local Nix daemon socket. Returns `None` cleanly if
    /// disabled, missing, or unreachable so callers fall back to pure-Rust scanning.
    pub(crate) fn try_connect_default() -> Option<Self> {
        if std::env::var(ENV_DISABLE_FASTPATH).is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true")) {
            return None;
        }
        let path = std::env::var_os(ENV_DAEMON_SOCKET)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_DAEMON_SOCKET));
        Self::connect(&path).ok()
    }

    #[cfg(unix)]
    pub(crate) fn connect(socket_path: &Path) -> io::Result<Self> {
        let stream = std::os::unix::net::UnixStream::connect(socket_path)?;
        stream.set_read_timeout(Some(SOCKET_IO_TIMEOUT))?;
        stream.set_write_timeout(Some(SOCKET_IO_TIMEOUT))?;
        let writer = stream.try_clone()?;
        let mut reader = BufReader::new(stream);
        let mut writer = writer;

        // 1. Magic + protocol version handshake.
        write_u64(&mut writer, WORKER_MAGIC_1)?;
        writer.flush()?;

        let server_magic = read_u64(&mut reader)?;
        if server_magic != WORKER_MAGIC_2 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected Nix daemon magic {server_magic:#x}"),
            ));
        }
        let server_version = read_u64(&mut reader)?;
        let negotiated = server_version.min(CLIENT_PROTOCOL_VERSION);
        let minor = negotiated & 0xff;
        if (negotiated >> 8) != 1 || minor < MIN_SERVER_PROTOCOL_MINOR {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unsupported Nix daemon protocol version {negotiated:#x}"),
            ));
        }

        let mut handshake = Vec::with_capacity(24);
        put_u64(&mut handshake, CLIENT_PROTOCOL_VERSION);
        if minor >= 14 {
            put_u64(&mut handshake, 0); // cpu affinity = false
        }
        if minor >= 11 {
            put_u64(&mut handshake, 0); // reserve space = false
        }
        writer.write_all(&handshake)?;
        writer.flush()?;

        if minor >= 33 {
            let _daemon_version = read_string(&mut reader)?;
        }
        if minor >= 35 {
            let _trusted = read_u64(&mut reader)?;
        }
        drain_stderr(&mut reader)?;

        Ok(Self {
            reader,
            writer,
            negotiated_minor: minor,
        })
    }

    #[cfg(not(unix))]
    pub(crate) fn connect(_socket_path: &Path) -> io::Result<Self> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "nix daemon socket requires unix"))
    }

    /// Query `ValidPathInfo` for an absolute `/nix/store/...` path in O(1).
    /// Returns `Ok(None)` when the path is not registered in the daemon.
    #[cfg(unix)]
    pub(crate) fn query_path_info(&mut self, store_path: &str) -> io::Result<Option<DaemonPathInfo>> {
        if !store_path.starts_with('/') {
            return Ok(None);
        }
        let mut req = Vec::with_capacity(16 + store_path.len() + 8);
        put_u64(&mut req, OP_QUERY_PATH_INFO);
        put_string(&mut req, store_path);
        self.writer.write_all(&req)?;
        self.writer.flush()?;

        drain_stderr(&mut self.reader)?;

        let valid = read_u64(&mut self.reader)?;
        if valid == 0 {
            return Ok(None);
        }
        let deriver = read_string(&mut self.reader)?;
        let nar_hash_raw = read_string(&mut self.reader)?;
        let mut references = read_strings(&mut self.reader)?;
        references.sort();
        references.dedup();
        let _registration_time = read_u64(&mut self.reader)?;
        let nar_size = read_u64(&mut self.reader)?;
        let signatures = if self.negotiated_minor >= 16 {
            let _ultimate = read_u64(&mut self.reader)?;
            let sigs = read_strings(&mut self.reader)?;
            let _ca = read_string(&mut self.reader)?;
            sigs
        } else {
            Vec::new()
        };

        let nar_hash_sri = format_daemon_nar_hash_sri(&nar_hash_raw)?;
        Ok(Some(DaemonPathInfo {
            deriver,
            nar_hash_sri,
            nar_size,
            references,
            signatures,
        }))
    }

    #[cfg(not(unix))]
    pub(crate) fn query_path_info(&mut self, _store_path: &str) -> io::Result<Option<DaemonPathInfo>> {
        Ok(None)
    }
}

fn format_daemon_nar_hash_sri(raw: &str) -> io::Result<String> {
    if raw.starts_with("sha256-") {
        return Ok(raw.to_string());
    }
    let hex_part = raw.strip_prefix("sha256:").unwrap_or(raw);
    if hex_part.len() == 64 {
        let decoded = data_encoding::HEXLOWER_PERMISSIVE
            .decode(hex_part.as_bytes())
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, format!("invalid daemon sha256 hex: {err}")))?;
        let digest: [u8; 32] = decoded
            .try_into()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "daemon sha256 digest length mismatch"))?;
        return Ok(NixHash::Sha256(digest).to_sri_string());
    }
    if let Ok(parsed) = NixHash::from_str(raw, None) {
        return Ok(parsed.to_sri_string());
    }
    Err(io::Error::new(io::ErrorKind::InvalidData, format!("unrecognized daemon narHash '{raw}'")))
}

fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_string(out: &mut Vec<u8>, s: &str) {
    let bytes = s.as_bytes();
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    put_u64(out, len);
    out.extend_from_slice(bytes);
    let rem = bytes.len() & 7;
    if rem != 0 {
        out.extend_from_slice(&[0u8; 8][..8 - rem]);
    }
}

fn write_u64<W: Write>(w: &mut W, value: u64) -> io::Result<()> {
    w.write_all(&value.to_le_bytes())
}

fn read_u64<R: Read>(r: &mut R) -> io::Result<u64> {
    let mut buf = [0u8; 8];
    r.read_exact(&mut buf)?;
    Ok(u64::from_le_bytes(buf))
}

fn read_string<R: Read>(r: &mut R) -> io::Result<String> {
    let len = read_u64(r)?;
    if len > MAX_WIRE_STRING_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("nix daemon wire string {len} exceeds bound")));
    }
    let len_usize = usize::try_from(len).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "len overflow"))?;
    let mut bytes = vec![0u8; len_usize];
    r.read_exact(&mut bytes)?;
    let rem = len_usize & 7;
    if rem != 0 {
        let mut pad = [0u8; 8];
        r.read_exact(&mut pad[..8 - rem])?;
    }
    String::from_utf8(bytes).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

fn read_strings<R: Read>(r: &mut R) -> io::Result<Vec<String>> {
    let count = read_u64(r)?;
    if count > MAX_WIRE_LIST_ITEMS {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("nix daemon wire list {count} exceeds bound")));
    }
    let count_usize =
        usize::try_from(count).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "count overflow"))?;
    let mut out = Vec::with_capacity(count_usize.min(256));
    for _ in 0..count_usize {
        out.push(read_string(r)?);
    }
    Ok(out)
}

fn skip_activity_fields<R: Read>(r: &mut R) -> io::Result<()> {
    let count = read_u64(r)?;
    if count > 256 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "too many stderr activity fields"));
    }
    for _ in 0..count {
        let field_type = read_u64(r)?;
        match field_type {
            0 => {
                let _ = read_u64(r)?;
            }
            1 => {
                let _ = read_string(r)?;
            }
            other => {
                return Err(io::Error::new(io::ErrorKind::InvalidData, format!("unknown stderr field type {other}")));
            }
        }
    }
    Ok(())
}

fn drain_stderr<R: Read>(r: &mut R) -> io::Result<()> {
    for _ in 0..MAX_STDERR_FRAMES {
        let tag = read_u64(r)?;
        match tag {
            STDERR_LAST => return Ok(()),
            STDERR_NEXT => {
                let _ = read_string(r)?;
            }
            STDERR_START_ACTIVITY => {
                let _id = read_u64(r)?;
                let _level = read_u64(r)?;
                let _act_type = read_u64(r)?;
                let _text = read_string(r)?;
                skip_activity_fields(r)?;
                let _parent = read_u64(r)?;
            }
            STDERR_STOP_ACTIVITY => {
                let _id = read_u64(r)?;
            }
            STDERR_RESULT => {
                let _id = read_u64(r)?;
                let _res_type = read_u64(r)?;
                skip_activity_fields(r)?;
            }
            STDERR_ERROR => {
                return Err(io::Error::other("nix daemon returned STDERR_ERROR"));
            }
            other => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unexpected nix daemon stderr frame {other:#x}"),
                ));
            }
        }
    }
    Err(io::Error::new(io::ErrorKind::InvalidData, "exceeded max nix daemon stderr frames"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mock_nix_daemon_socket_roundtrips_handshake_and_query_path_info() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sock_path = tmp.path().join("daemon.sock");
        let listener = std::os::unix::net::UnixListener::bind(&sock_path).expect("bind unix sock");

        let sample_sha256 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let server_thread = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            assert_eq!(read_u64(&mut stream).unwrap(), WORKER_MAGIC_1);
            let mut reply = Vec::new();
            put_u64(&mut reply, WORKER_MAGIC_2);
            put_u64(&mut reply, (1 << 8) | 37);
            stream.write_all(&reply).unwrap();
            stream.flush().unwrap();

            assert_eq!(read_u64(&mut stream).unwrap(), CLIENT_PROTOCOL_VERSION);
            assert_eq!(read_u64(&mut stream).unwrap(), 0); // cpu affinity
            assert_eq!(read_u64(&mut stream).unwrap(), 0); // reserve space

            reply.clear();
            put_string(&mut reply, "2.36.0");
            put_u64(&mut reply, 1); // trusted
            put_u64(&mut reply, STDERR_LAST);
            stream.write_all(&reply).unwrap();
            stream.flush().unwrap();

            // Query 1: hit
            assert_eq!(read_u64(&mut stream).unwrap(), OP_QUERY_PATH_INFO);
            let q1 = read_string(&mut stream).unwrap();
            assert_eq!(q1, "/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-demo-1.0");
            reply.clear();
            put_u64(&mut reply, STDERR_LAST);
            put_u64(&mut reply, 1); // valid
            put_string(&mut reply, "/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-demo-1.0.drv");
            put_string(&mut reply, sample_sha256);
            put_u64(&mut reply, 2); // 2 refs
            put_string(&mut reply, "/nix/store/dddddddddddddddddddddddddddddddd-zdep");
            put_string(&mut reply, "/nix/store/cccccccccccccccccccccccccccccccc-adep");
            put_u64(&mut reply, 1_700_000_000); // reg time
            put_u64(&mut reply, 42_000); // nar size
            put_u64(&mut reply, 0); // ultimate
            put_u64(&mut reply, 1); // 1 sig
            put_string(&mut reply, "cache.nixos.org-1:test");
            put_string(&mut reply, ""); // ca
            stream.write_all(&reply).unwrap();
            stream.flush().unwrap();

            // Query 2: miss
            assert_eq!(read_u64(&mut stream).unwrap(), OP_QUERY_PATH_INFO);
            let _q2 = read_string(&mut stream).unwrap();
            reply.clear();
            put_u64(&mut reply, STDERR_LAST);
            put_u64(&mut reply, 0);
            stream.write_all(&reply).unwrap();
            stream.flush().unwrap();
        });

        let mut client = NixDaemonClient::connect(&sock_path).expect("connect mock daemon");
        let info = client
            .query_path_info("/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-demo-1.0")
            .expect("query hit")
            .expect("some info");
        assert_eq!(info.nar_size, 42_000);
        assert!(info.nar_hash_sri.starts_with("sha256-"));
        assert_eq!(info.references, vec![
            "/nix/store/cccccccccccccccccccccccccccccccc-adep".to_string(),
            "/nix/store/dddddddddddddddddddddddddddddddd-zdep".to_string(),
        ]);
        assert_eq!(info.signatures, vec!["cache.nixos.org-1:test".to_string()]);

        let miss = client.query_path_info("/nix/store/ffffffffffffffffffffffffffffffff-missing").expect("query miss");
        assert!(miss.is_none());

        server_thread.join().expect("server thread");
    }
}
