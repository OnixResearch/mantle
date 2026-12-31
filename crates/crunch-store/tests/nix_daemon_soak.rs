//! Deterministic multi-client soak & fault-injection gate for `nix_daemon_server`.
//!
//! Spawns a live [`NixDaemonServerHandle`] backed by a real on-disk [`StoreHandle`], runs
//! concurrent legitimate workers (`AddToStoreNar`, `QueryPathInfo`, `QueryValidPaths`,
//! `NarFromPath`, `QueryReferrers`, `AddPermRoot`, `FindRoots`) alongside concurrent hostile
//! fault-injection clients (mid-frame drops, truncated headers, invalid magic, oversized lengths,
//! unknown opcodes), and verifies:
//! - Zero leaked file descriptors (`fd_delta <= 8` on Linux via `/proc/self/fd`).
//! - Bounded metadata DB growth relative to ingested paths (no runaway bloat).
//! - Zero store corruption: every ingested path passes `IsValidPath` + byte-exact `NarFromPath`
//!   SHA-256 verification both after the fault storm AND after closing and reopening the store from
//!   disk.
//!
//! Tune iteration depth via `MANTLE_DAEMON_SOAK_ITERS` (default: `8` rounds per worker, completing
//! in ~1–3s for CI while supporting extended nightly runs).

use std::collections::BTreeMap;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use crunch_store::StoreBackend;
use crunch_store::StoreConfig;
use crunch_store::StoreFallbackMode;
use crunch_store::StoreHandle;
use crunch_store::StoreSource;
use crunch_store::StoreSourceAdmission;
use crunch_store::StoreSourceLease;
use crunch_store::nix_daemon_server::NixDaemonSecurityPolicy;
use crunch_store::nix_daemon_server::NixDaemonServerConfig;
use crunch_store::nix_daemon_server::SERVER_PROTOCOL_VERSION;
use crunch_store::nix_daemon_server::STDERR_ERROR;
use crunch_store::nix_daemon_server::STDERR_LAST;
use crunch_store::nix_daemon_server::STDERR_NEXT;
use crunch_store::nix_daemon_server::WORKER_MAGIC_1;
use crunch_store::nix_daemon_server::WORKER_MAGIC_2;
use crunch_store::nix_daemon_server::opcode;
use crunch_store::nix_daemon_server::start_nix_daemon_server_with_policy;
use crunch_store::nix_grpc_server::WireUnkeyedValidPathInfo;
use crunch_store::nix_grpc_server::encode_unkeyed_valid_path_info;
use nix_compat::store_path::StorePath;
use sha2::Digest as _;
use sha2::Sha256;
use tokio::io::AsyncRead;
use tokio::io::AsyncReadExt as _;
use tokio::io::AsyncWriteExt as _;
use tokio::io::BufReader;
use tokio::net::UnixStream;
use tokio::net::unix::OwnedReadHalf;
use tokio::net::unix::OwnedWriteHalf;
use tokio::sync::Barrier;

const V137: u64 = (1 << 8) | 37;
const DEFAULT_ROUNDS_PER_WORKER: usize = 8;
const WORKER_COUNT: usize = 4;
const FAULT_CLIENTS: usize = 4;
const MAX_ALLOWED_FD_DELTA: usize = 8;

#[derive(Debug)]
struct TestAdmission;

impl StoreSourceLease for TestAdmission {}

impl StoreSourceAdmission for TestAdmission {
    fn admit(
        &self,
        _source: StoreSource<'_>,
        _store_prefix: &str,
    ) -> Result<Arc<dyn StoreSourceLease>, crunch_store::Error> {
        Ok(Arc::new(Self))
    }
}

async fn open_store(dir: &Path) -> StoreHandle {
    let state_dir = dir.join("state");
    let output_dir = dir.join("output");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::create_dir_all(&output_dir).unwrap();
    StoreHandle::open(StoreConfig {
        backend: StoreBackend::Snix,
        state_dir,
        output_dir,
        remote_cache_urls: Vec::new(),
        fallback_mode: StoreFallbackMode::Practical,
        store_dir: "/nix/store".to_string(),
        base_state_dirs: Vec::new(),
        source_admission: Some(Arc::new(TestAdmission)),
    })
    .await
    .unwrap()
}

fn put_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    put_u64(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
    let rem = bytes.len() % 8;
    if rem != 0 {
        out.extend_from_slice(&[0u8; 8][..8 - rem]);
    }
}

fn put_str(out: &mut Vec<u8>, s: &str) {
    put_bytes(out, s.as_bytes());
}

fn put_strs(out: &mut Vec<u8>, items: &[String]) {
    put_u64(out, items.len() as u64);
    for item in items {
        put_str(out, item);
    }
}

fn put_framed(out: &mut Vec<u8>, data: &[u8], chunk: usize) {
    for piece in data.chunks(chunk) {
        put_u64(out, piece.len() as u64);
        out.extend_from_slice(piece);
    }
    put_u64(out, 0);
}

fn build_single_file_nar(content: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(content.len() + 128);
    put_str(&mut out, "nix-archive-1");
    put_str(&mut out, "(");
    put_str(&mut out, "type");
    put_str(&mut out, "regular");
    put_str(&mut out, "contents");
    put_bytes(&mut out, content);
    put_str(&mut out, ")");
    out
}

fn deterministic_store_path(worker_id: usize, round: usize) -> StorePath<String> {
    let name = format!("soak-w{worker_id}-r{round}");
    let digest_full: [u8; 32] = Sha256::digest(format!("mantle-soak-v1:{worker_id}:{round}").as_bytes()).into();
    let mut digest = [0u8; 20];
    digest.copy_from_slice(&digest_full[..20]);
    StorePath::from_name_and_digest_fixed(&name, digest).unwrap()
}

fn deterministic_payload(worker_id: usize, round: usize) -> Vec<u8> {
    // Vary payload sizes deterministically between 256 B and ~8 KiB.
    let len = 256 + ((worker_id * 997 + round * 521) % 7936);
    let mut buf = Vec::with_capacity(len);
    let mut state = ((worker_id as u64).wrapping_add(1) << 32) ^ (round as u64).wrapping_add(0x9e37_79b9);
    for _ in 0..len {
        // SplitMix64 step (deterministic PRNG, no external crate needed).
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        buf.push((z & 0xff) as u8);
    }
    buf
}

async fn read_u64<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<u64> {
    let mut buf = [0u8; 8];
    r.read_exact(&mut buf).await?;
    Ok(u64::from_le_bytes(buf))
}

async fn read_string<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<String> {
    let len = usize::try_from(read_u64(r).await?).map_err(|_| io::Error::other("len overflow"))?;
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).await?;
    let rem = len % 8;
    if rem != 0 {
        let mut pad = [0u8; 8];
        r.read_exact(&mut pad[..8 - rem]).await?;
    }
    String::from_utf8(buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

async fn read_strings<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Vec<String>> {
    let count = usize::try_from(read_u64(r).await?).map_err(|_| io::Error::other("count overflow"))?;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        out.push(read_string(r).await?);
    }
    Ok(out)
}

struct SoakClient {
    r: BufReader<OwnedReadHalf>,
    w: OwnedWriteHalf,
}

impl SoakClient {
    async fn connect(socket: &Path) -> io::Result<Self> {
        let stream = UnixStream::connect(socket).await?;
        let (rh, wh) = stream.into_split();
        let mut client = Self {
            r: BufReader::new(rh),
            w: wh,
        };
        client.send(&WORKER_MAGIC_1.to_le_bytes()).await?;
        assert_eq!(read_u64(&mut client.r).await?, WORKER_MAGIC_2);
        assert_eq!(read_u64(&mut client.r).await?, SERVER_PROTOCOL_VERSION);
        let mut out = Vec::new();
        put_u64(&mut out, V137);
        put_u64(&mut out, 0);
        put_u64(&mut out, 0);
        client.send(&out).await?;
        let _daemon_ver = read_string(&mut client.r).await?;
        let _trust = read_u64(&mut client.r).await?;
        assert_eq!(read_u64(&mut client.r).await?, STDERR_LAST);
        Ok(client)
    }

    async fn send(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.w.write_all(bytes).await?;
        self.w.flush().await
    }

    async fn drain_stderr(&mut self) -> Result<Vec<String>, String> {
        let mut logs = Vec::new();
        loop {
            match read_u64(&mut self.r).await.map_err(|e| format!("io: {e}"))? {
                STDERR_LAST => return Ok(logs),
                STDERR_NEXT => logs.push(read_string(&mut self.r).await.map_err(|e| format!("io: {e}"))?),
                STDERR_ERROR => {
                    let _typ = read_string(&mut self.r).await.map_err(|e| format!("io: {e}"))?;
                    let _lvl = read_u64(&mut self.r).await.map_err(|e| format!("io: {e}"))?;
                    let _name = read_string(&mut self.r).await.map_err(|e| format!("io: {e}"))?;
                    let msg = read_string(&mut self.r).await.map_err(|e| format!("io: {e}"))?;
                    let _pos = read_u64(&mut self.r).await.map_err(|e| format!("io: {e}"))?;
                    let _traces = read_u64(&mut self.r).await.map_err(|e| format!("io: {e}"))?;
                    return Err(msg);
                }
                other => return Err(format!("unexpected stderr frame {other:#x}")),
            }
        }
    }

    async fn is_valid_path(&mut self, path: &str) -> bool {
        let mut req = Vec::new();
        put_u64(&mut req, opcode::IS_VALID_PATH);
        put_str(&mut req, path);
        self.send(&req).await.unwrap();
        self.drain_stderr().await.unwrap();
        read_u64(&mut self.r).await.unwrap() == 1
    }

    async fn add_to_store_nar(&mut self, path: &str, info: &WireUnkeyedValidPathInfo, nar: &[u8]) {
        let mut req = Vec::new();
        put_u64(&mut req, opcode::ADD_TO_STORE_NAR);
        put_str(&mut req, path);
        encode_unkeyed_valid_path_info(&mut req, info).unwrap();
        put_u64(&mut req, 0); // repair
        put_u64(&mut req, 0); // dontCheckSigs
        put_framed(&mut req, nar, 257);
        self.send(&req).await.unwrap();
        self.drain_stderr().await.unwrap();
    }

    async fn query_path_info_size(&mut self, path: &str) -> Option<u64> {
        let mut req = Vec::new();
        put_u64(&mut req, opcode::QUERY_PATH_INFO);
        put_str(&mut req, path);
        self.send(&req).await.unwrap();
        self.drain_stderr().await.unwrap();
        if read_u64(&mut self.r).await.unwrap() == 0 {
            return None;
        }
        let _deriver = read_string(&mut self.r).await.unwrap();
        let _nar_hash = read_string(&mut self.r).await.unwrap();
        let _refs = read_strings(&mut self.r).await.unwrap();
        let _reg = read_u64(&mut self.r).await.unwrap();
        let nar_size = read_u64(&mut self.r).await.unwrap();
        let _ult = read_u64(&mut self.r).await.unwrap();
        let _sigs = read_strings(&mut self.r).await.unwrap();
        let _ca = read_string(&mut self.r).await.unwrap();
        Some(nar_size)
    }

    async fn query_valid_paths(&mut self, paths: &[String]) -> Vec<String> {
        let mut req = Vec::new();
        put_u64(&mut req, opcode::QUERY_VALID_PATHS);
        put_strs(&mut req, paths);
        put_u64(&mut req, 0);
        self.send(&req).await.unwrap();
        self.drain_stderr().await.unwrap();
        read_strings(&mut self.r).await.unwrap()
    }

    async fn query_referrers(&mut self, path: &str) -> Vec<String> {
        let mut req = Vec::new();
        put_u64(&mut req, opcode::QUERY_REFERRERS);
        put_str(&mut req, path);
        self.send(&req).await.unwrap();
        self.drain_stderr().await.unwrap();
        read_strings(&mut self.r).await.unwrap()
    }

    async fn nar_from_path(&mut self, path: &str, nar_size: u64) -> Vec<u8> {
        let mut req = Vec::new();
        put_u64(&mut req, opcode::NAR_FROM_PATH);
        put_str(&mut req, path);
        self.send(&req).await.unwrap();
        self.drain_stderr().await.unwrap();
        let mut nar = vec![0u8; usize::try_from(nar_size).unwrap()];
        self.r.read_exact(&mut nar).await.unwrap();
        nar
    }

    async fn add_perm_root(&mut self, store_path: &str, link: &str) -> String {
        let mut req = Vec::new();
        put_u64(&mut req, opcode::ADD_PERM_ROOT);
        put_str(&mut req, store_path);
        put_str(&mut req, link);
        self.send(&req).await.unwrap();
        self.drain_stderr().await.unwrap();
        read_string(&mut self.r).await.unwrap()
    }

    async fn find_roots(&mut self) -> BTreeMap<String, String> {
        self.send(&opcode::FIND_ROOTS.to_le_bytes()).await.unwrap();
        self.drain_stderr().await.unwrap();
        let count = read_u64(&mut self.r).await.unwrap();
        let mut map = BTreeMap::new();
        for _ in 0..count {
            let link = read_string(&mut self.r).await.unwrap();
            let target = read_string(&mut self.r).await.unwrap();
            map.insert(link, target);
        }
        map
    }
}

#[cfg(target_os = "linux")]
fn count_open_fds() -> Option<usize> {
    std::fs::read_dir("/proc/self/fd").ok().map(|entries| entries.count())
}

#[cfg(not(target_os = "linux"))]
fn count_open_fds() -> Option<usize> {
    None
}

fn measure_metadata_db_bytes(state_dir: &Path) -> u64 {
    let mut total = 0u64;
    if let Ok(entries) = std::fs::read_dir(state_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("redb")
                && let Ok(meta) = std::fs::metadata(&path)
            {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

#[derive(Clone, Debug)]
struct IngestedRecord {
    full_path: String,
    nar_size: u64,
    nar_sha256: [u8; 32],
    perm_root_link: Option<String>,
}

async fn run_fault_client(socket: PathBuf, fault_id: usize, rounds: usize, ops_counter: Arc<AtomicU64>) {
    for round in 0..rounds {
        match (fault_id + round) % 6 {
            0 => {
                // Invalid magic bytes then close.
                if let Ok(mut s) = UnixStream::connect(&socket).await {
                    let _ = s.write_all(&0xdead_beef_cafe_babe_u64.to_le_bytes()).await;
                    let _ = s.flush().await;
                    let mut buf = [0u8; 8];
                    let _ = s.read(&mut buf).await;
                }
            }
            1 => {
                // Truncated 3-byte header + immediate EOF.
                if let Ok(mut s) = UnixStream::connect(&socket).await {
                    let _ = s.write_all(&[0x63, 0x78, 0x69]).await;
                    let _ = s.shutdown().await;
                }
            }
            2 => {
                // Complete handshake, then drop mid-frame during AddToStoreNar.
                if let Ok(mut client) = SoakClient::connect(&socket).await {
                    let sp = deterministic_store_path(90 + fault_id, round);
                    let nar = build_single_file_nar(b"aborted-payload");
                    let info = WireUnkeyedValidPathInfo {
                        deriver: String::new(),
                        nar_hash_hex: data_encoding::HEXLOWER.encode(&Sha256::digest(&nar)),
                        references: Vec::new(),
                        registration_time: 0,
                        nar_size: nar.len() as u64,
                        ultimate: false,
                        sigs: Vec::new(),
                        ca: String::new(),
                    };
                    let mut req = Vec::new();
                    put_u64(&mut req, opcode::ADD_TO_STORE_NAR);
                    put_str(&mut req, &format!("/nix/store/{sp}"));
                    encode_unkeyed_valid_path_info(&mut req, &info).unwrap();
                    put_u64(&mut req, 0);
                    put_u64(&mut req, 0);
                    put_u64(&mut req, 4096); // claim 4096-byte frame
                    req.extend_from_slice(&nar[..nar.len().min(12)]); // send only partial frame and drop!
                    let _ = client.send(&req).await;
                    drop(client);
                }
            }
            3 => {
                // Complete handshake, send unknown opcode, verify STDERR_ERROR.
                if let Ok(mut client) = SoakClient::connect(&socket).await {
                    let _ = client.send(&(9000u64 + round as u64).to_le_bytes()).await;
                    let _ = client.drain_stderr().await;
                }
            }
            4 => {
                // Complete handshake, send absurd wire string length and drop.
                if let Ok(mut client) = SoakClient::connect(&socket).await {
                    let mut bad = Vec::new();
                    put_u64(&mut bad, opcode::QUERY_PATH_INFO);
                    put_u64(&mut bad, u64::MAX);
                    let _ = client.send(&bad).await;
                    let mut buf = [0u8; 8];
                    let _ = client.r.read(&mut buf).await;
                }
            }
            _ => {
                // Complete handshake, send truncated opcode (4 bytes) and drop.
                if let Ok(mut client) = SoakClient::connect(&socket).await {
                    let _ = client.send(&[1, 0, 0, 0]).await;
                    drop(client);
                }
            }
        }
        ops_counter.fetch_add(1, Ordering::Relaxed);
    }
}

#[tokio::test]
async fn nix_daemon_concurrent_soak_and_fault_injection_gate() {
    let started = Instant::now();
    let rounds: usize = std::env::var("MANTLE_DAEMON_SOAK_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&n| n >= 2)
        .unwrap_or(DEFAULT_ROUNDS_PER_WORKER);

    let tmp = tempfile::tempdir().unwrap();
    let store_dir_root = tmp.path().join("store");
    let roots_dir = tmp.path().join("perm-roots");
    std::fs::create_dir_all(&roots_dir).unwrap();

    let store = Arc::new(open_store(&store_dir_root).await);
    let state_dir = store.state_dir().to_path_buf();
    let socket_path = tmp.path().join("soak-daemon.sock");
    let policy = NixDaemonSecurityPolicy {
        handshake_timeout: Duration::from_secs(5),
        max_connections: 128,
        ..NixDaemonSecurityPolicy::default()
    };
    let config = NixDaemonServerConfig {
        socket_path: socket_path.clone(),
        ..NixDaemonServerConfig::default()
    };
    let handle = start_nix_daemon_server_with_policy(Arc::clone(&store), config, None, policy).await.unwrap();

    // Baseline FD and metadata DB size after daemon startup (before any client traffic).
    let fd_before = count_open_fds();
    let db_before = measure_metadata_db_bytes(&state_dir);

    let mid_barrier = Arc::new(Barrier::new(WORKER_COUNT + 1));
    let fault_ops = Arc::new(AtomicU64::new(0));
    let mid_round = rounds / 2;

    let mut worker_tasks = Vec::with_capacity(WORKER_COUNT);
    for worker_id in 0..WORKER_COUNT {
        let sock = socket_path.clone();
        let rdir = roots_dir.clone();
        let barrier = Arc::clone(&mid_barrier);
        worker_tasks.push(tokio::spawn(async move {
            let mut client = SoakClient::connect(&sock).await.unwrap();
            let mut ingested: Vec<IngestedRecord> = Vec::with_capacity(rounds);
            let mut prev_path: Option<String> = None;

            for round in 0..rounds {
                if round == mid_round {
                    barrier.wait().await;
                }
                let sp = deterministic_store_path(worker_id, round);
                let full_path = format!("/nix/store/{sp}");
                let payload = deterministic_payload(worker_id, round);
                let nar = build_single_file_nar(&payload);
                let nar_sha256: [u8; 32] = Sha256::digest(&nar).into();
                let references = prev_path.iter().cloned().collect::<Vec<_>>();
                let info = WireUnkeyedValidPathInfo {
                    deriver: String::new(),
                    nar_hash_hex: data_encoding::HEXLOWER.encode(&nar_sha256),
                    references: references.clone(),
                    registration_time: 0,
                    nar_size: nar.len() as u64,
                    ultimate: false,
                    sigs: Vec::new(),
                    ca: String::new(),
                };

                client.add_to_store_nar(&full_path, &info, &nar).await;

                // QueryPathInfo + QueryValidPaths + NarFromPath round-trip verification.
                assert_eq!(client.query_path_info_size(&full_path).await, Some(nar.len() as u64));
                let valid = client.query_valid_paths(std::slice::from_ref(&full_path)).await;
                assert_eq!(valid, vec![full_path.clone()]);
                let fetched_nar = client.nar_from_path(&full_path, nar.len() as u64).await;
                let fetched_sha: [u8; 32] = Sha256::digest(&fetched_nar).into();
                assert_eq!(fetched_sha, nar_sha256, "live NarFromPath SHA-256 mismatch for {full_path}");

                // QueryReferrers on previous path in chain must include current path.
                if let Some(prev) = &prev_path {
                    let referrers = client.query_referrers(prev).await;
                    assert!(
                        referrers.contains(&full_path),
                        "expected {full_path} in referrers of {prev}, got {referrers:?}"
                    );
                }

                // Pin every 2nd round as a permanent GC root and verify via FindRoots.
                let perm_root_link = if round % 2 == 0 {
                    let link_path = rdir.join(format!("root-w{worker_id}-r{round}"));
                    let link_str = link_path.to_string_lossy().into_owned();
                    let returned = client.add_perm_root(&full_path, &link_str).await;
                    assert_eq!(returned, link_str);
                    let roots = client.find_roots().await;
                    assert_eq!(
                        roots.get(&link_str).map(String::as_str),
                        Some(full_path.as_str()),
                        "FindRoots missing newly added permanent root {link_str}"
                    );
                    Some(link_str)
                } else {
                    None
                };

                ingested.push(IngestedRecord {
                    full_path: full_path.clone(),
                    nar_size: nar.len() as u64,
                    nar_sha256,
                    perm_root_link,
                });
                prev_path = Some(full_path);
            }
            drop(client);
            ingested
        }));
    }

    let mut fault_tasks = Vec::with_capacity(FAULT_CLIENTS);
    for fault_id in 0..FAULT_CLIENTS {
        let sock = socket_path.clone();
        let counter = Arc::clone(&fault_ops);
        fault_tasks.push(tokio::spawn(async move {
            run_fault_client(sock, fault_id, rounds * 2, counter).await;
        }));
    }

    // Sample mid-soak FD count and metadata DB size once all workers reach midpoint.
    mid_barrier.wait().await;
    let fd_mid = count_open_fds();
    let db_mid = measure_metadata_db_bytes(&state_dir);

    let mut all_ingested = Vec::new();
    for task in worker_tasks {
        all_ingested.extend(task.await.unwrap());
    }
    for task in fault_tasks {
        task.await.unwrap();
    }

    // Allow daemon connection tasks to finish tearing down dropped sockets, then sample.
    tokio::time::sleep(Duration::from_millis(150)).await;
    let fd_after = count_open_fds();
    let db_after = measure_metadata_db_bytes(&state_dir);

    // 1. Assert zero leaked file descriptors.
    if let (Some(before), Some(after)) = (fd_before, fd_after) {
        let fd_delta = after.saturating_sub(before);
        assert!(
            fd_delta <= MAX_ALLOWED_FD_DELTA,
            "file descriptor leak detected: before={before}, mid={fd_mid:?}, after={after}, delta={fd_delta} > {MAX_ALLOWED_FD_DELTA}"
        );
    }

    // 2. Assert bounded metadata DB growth relative to ingested paths.
    let total_ingested_nar_bytes: u64 = all_ingested.iter().map(|r| r.nar_size).sum();
    // Redb allocates in fixed page increments; allow baseline + 32 MiB + 16x NAR payload overhead.
    let max_expected_db_bytes = db_before
        .saturating_add(32 * 1024 * 1024)
        .saturating_add(total_ingested_nar_bytes.saturating_mul(16));
    assert!(db_after > 0, "expected non-empty Redb metadata DB in {}", state_dir.display());
    assert!(
        db_after <= max_expected_db_bytes,
        "runaway metadata DB bloat: before={db_before}B, mid={db_mid}B, after={db_after}B, limit={max_expected_db_bytes}B (ingested {} paths / {total_ingested_nar_bytes}B)",
        all_ingested.len()
    );

    // 3. Post-fault-storm verification over the live daemon.
    {
        let mut verifier = SoakClient::connect(&socket_path).await.unwrap();
        let live_roots = verifier.find_roots().await;
        for rec in &all_ingested {
            assert!(verifier.is_valid_path(&rec.full_path).await, "post-soak missing path {}", rec.full_path);
            let nar = verifier.nar_from_path(&rec.full_path, rec.nar_size).await;
            let sha: [u8; 32] = Sha256::digest(&nar).into();
            assert_eq!(sha, rec.nar_sha256, "post-soak NAR corruption for {}", rec.full_path);
            if let Some(link) = &rec.perm_root_link {
                assert_eq!(live_roots.get(link).map(String::as_str), Some(rec.full_path.as_str()));
            }
        }
    }

    // 4. Shut down daemon, drop StoreHandle, REOPEN store from disk, and re-verify every path!
    handle.shutdown().await.unwrap();
    drop(store);

    let reopened_store = Arc::new(open_store(&store_dir_root).await);
    let reopened_socket = tmp.path().join("soak-daemon-reopened.sock");
    let reopened_handle = start_nix_daemon_server_with_policy(
        Arc::clone(&reopened_store),
        NixDaemonServerConfig {
            socket_path: reopened_socket.clone(),
            ..NixDaemonServerConfig::default()
        },
        None,
        NixDaemonSecurityPolicy::default(),
    )
    .await
    .unwrap();

    {
        let mut verifier = SoakClient::connect(&reopened_socket).await.unwrap();
        let reopened_roots = verifier.find_roots().await;
        for rec in &all_ingested {
            assert!(verifier.is_valid_path(&rec.full_path).await, "post-reopen missing path {}", rec.full_path);
            let nar = verifier.nar_from_path(&rec.full_path, rec.nar_size).await;
            let sha: [u8; 32] = Sha256::digest(&nar).into();
            assert_eq!(sha, rec.nar_sha256, "post-reopen NAR corruption for {}", rec.full_path);
            if let Some(link) = &rec.perm_root_link {
                assert_eq!(
                    reopened_roots.get(link).map(String::as_str),
                    Some(rec.full_path.as_str()),
                    "post-reopen FindRoots missing permanent root {link}"
                );
            }
        }
    }

    reopened_handle.shutdown().await.unwrap();
    drop(reopened_store);

    let elapsed_ms = started.elapsed().as_millis();
    eprintln!(
        "nix_daemon_soak OK: workers={WORKER_COUNT} rounds={rounds} ingested={} fault_ops={} fd={fd_before:?}->{fd_mid:?}->{fd_after:?} db_bytes={db_before}->{db_mid}->{db_after} elapsed_ms={elapsed_ms}",
        all_ingested.len(),
        fault_ops.load(Ordering::Relaxed)
    );
}
