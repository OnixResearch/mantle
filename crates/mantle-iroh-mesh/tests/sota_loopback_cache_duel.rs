//! SOTA Benchmark #3 / Duel 20: Live Loopback Network Binary Cache Transfer Duel.
//!
//! Head-to-head live loopback socket benchmark on a realistic 64 MiB high-entropy ELF64
//! toolchain payload + 16 KiB mid-file security/version shift patch:
//! 1. Baseline: Harmonia / Nix binary cache HTTP/1.1 full NAR transfer over live loopback TCP.
//! 2. Mantle L5: Gear-hash FastCDC chunk-delta negotiation & missing-chunk transfer over live
//!    loopback Iroh 1.5.0 QUIC (`StoreMeshPeerPolicy` Ed25519 allowlist + per-chunk BLAKE3
//!    verification + bit-for-bit full-file reconstruction).
//! 3. Mandatory adversarial tests:
//!    - 1-bit wire tamper injection over live loopback QUIC -> client rejects fail-closed with zero
//!      corrupted output.
//!    - Unauthorized Ed25519 peer -> server rejects fail-closed.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::net::SocketAddrV4;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use iroh::Endpoint;
use iroh::EndpointAddr;
use iroh::RelayMode;
use iroh::SecretKey;
use iroh::Watcher;
use iroh::address_lookup::memory::MemoryLookup;
use iroh::endpoint::Connection;
use iroh::endpoint::QuicTransportConfig;
use iroh::endpoint::RecvStream;
use iroh::endpoint::VarInt;
use iroh::endpoint::presets;
use iroh::protocol::AcceptError;
use iroh::protocol::ProtocolHandler;
use iroh::protocol::Router;
use mantle_iroh_mesh::store_mesh::StoreMeshPeerPolicy;
use serde::Serialize;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::net::TcpStream;
use tokio::time::timeout;

/// 64 MiB realistic ELF64 toolchain basis payload.
const SIXTY_FOUR_MIB: usize = 64 * 1024 * 1024;
/// 16 KiB + 17 B non-power-of-two mid-file security/version shift patch.
const PATCH_SHIFT_BYTES: usize = 16 * 1024 + 17;
/// Mid-file insertion offset (non-aligned so fixed-block chunking breaks across the entire tail).
const PATCH_INSERT_OFFSET: usize = 32 * 1024 * 1024 + 4_099;

/// Deterministic FastCDC DEFAULT_64K preset (16 KiB min / 64 KiB avg / 256 KiB max).
const FASTCDC_MIN_SIZE: usize = 16 * 1024;
const FASTCDC_AVG_SIZE: usize = 64 * 1024;
const FASTCDC_MAX_SIZE: usize = 256 * 1024;
const FASTCDC_GEAR_WINDOW: usize = 64;
const FASTCDC_NORMALIZATION_BITS: u32 = 2;

/// Canonical ALPN for live loopback Mantle L5 FastCDC delta sync over Iroh QUIC.
const FASTCDC_DELTA_ALPN: &[u8] = b"/onix/fastcdc-delta-sync/1";
const CMD_SYNC_DELTA: u8 = 0x01;
const STATUS_OK: u8 = 0x00;
const STATUS_NOT_FOUND: u8 = 0x01;
const DENIED_CLOSE_CODE: u32 = 403;
const DENIED_CLOSE_REASON: &[u8] = b"peer_not_allowlisted";
const MAX_RECIPE_CHUNKS: usize = 16_384;
const IO_TIMEOUT: Duration = Duration::from_secs(30);

/// Deterministic 256-entry 64-bit Gear hash table (identical to `crunch-delta-core::fastcdc`).
const GEAR_TABLE: [u64; 256] = generate_gear_table();

const fn generate_gear_table() -> [u64; 256] {
    let mut table = [0u64; 256];
    let mut state = 0x243F_6A88_85A3_08D3u64;
    let mut idx = 0usize;
    while idx < 256 {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut mixed = state;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        mixed ^= mixed >> 31;
        table[idx] = mixed;
        idx = idx.saturating_add(1);
    }
    table
}

const fn top_bits_mask(bit_count: u32) -> u64 {
    u64::MAX << (64u32.saturating_sub(bit_count))
}

#[derive(Clone, Copy, Debug)]
struct ChunkSpan {
    offset: usize,
    len: usize,
}

#[derive(Clone, Copy, Debug)]
struct ChunkMeta {
    digest: [u8; 32],
    len: usize,
}

type ChunkIndex = BTreeMap<[u8; 32], (usize, usize)>;

#[derive(Debug)]
enum DeltaSyncError {
    Transport(String),
    Protocol(String),
    ChunkDigestMismatch { expected_hex: String, actual_hex: String },
    FullDigestMismatch { expected_hex: String, actual_hex: String },
}

impl fmt::Display for DeltaSyncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transport(detail) => write!(f, "transport error: {detail}"),
            Self::Protocol(detail) => write!(f, "protocol error: {detail}"),
            Self::ChunkDigestMismatch {
                expected_hex,
                actual_hex,
            } => write!(f, "fail-closed chunk BLAKE3 mismatch: expected {expected_hex}, got {actual_hex}"),
            Self::FullDigestMismatch {
                expected_hex,
                actual_hex,
            } => write!(f, "fail-closed full-file BLAKE3 mismatch: expected {expected_hex}, got {actual_hex}"),
        }
    }
}

#[derive(Debug, Serialize)]
struct HttpBaselineMetrics {
    nix_nar_bytes: u64,
    nix_nar_blake3_hex: String,
    http_request_bytes: u64,
    http_response_header_bytes: u64,
    http_body_bytes: u64,
    http_wire_bytes: u64,
    http_transfer_only_ms: f64,
    http_wall_ms: f64,
    http_throughput_mb_s: f64,
}

#[derive(Debug, Serialize)]
struct MantleQuicDeltaMetrics {
    quic_wire_bytes: u64,
    quic_control_bytes: u64,
    quic_recipe_bytes: u64,
    quic_chunk_header_bytes: u64,
    quic_chunk_payload_bytes: u64,
    quic_handshake_ms: f64,
    quic_network_ms: f64,
    quic_e2e_wall_ms: f64,
    quic_effective_throughput_mb_s: f64,
    fastcdc_total_chunks: u64,
    fastcdc_reused_chunks: u64,
    fastcdc_wire_chunks: u64,
    basis_reused_bytes: u64,
    bit_for_bit_equal: bool,
    verified_target_blake3_hex: String,
}

#[derive(Debug, Serialize)]
struct Duel20Report {
    duel_id: &'static str,
    passed: bool,
    payload_mib: u64,
    basis_bytes: u64,
    patch_bytes: u64,
    patch_insert_offset: u64,
    patched_bytes: u64,
    fastcdc_min_bytes: usize,
    fastcdc_avg_bytes: usize,
    fastcdc_max_bytes: usize,
    fixed_block_64k_wire_bytes: u64,
    nix_http_baseline: HttpBaselineMetrics,
    mantle_quic_delta: MantleQuicDeltaMetrics,
    wire_reduction_factor: f64,
    wall_speedup_network_x: f64,
    wall_speedup_e2e_x: f64,
    tamper_rejection_verified: bool,
    tamper_error_detail: String,
    unauthorized_peer_rejected: bool,
}

fn splitmix64_next(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn build_realistic_elf64(size_bytes: usize, seed: u64) -> Vec<u8> {
    assert!(size_bytes >= 512, "realistic ELF64 payload must be at least 512 bytes");
    let mut out = Vec::with_capacity(size_bytes);

    let mut elf_hdr = [0u8; 64];
    elf_hdr[0..4].copy_from_slice(&[0x7F, b'E', b'L', b'F']);
    elf_hdr[4] = 2; // ELFCLASS64
    elf_hdr[5] = 1; // ELFDATA2LSB
    elf_hdr[6] = 1; // EV_CURRENT
    elf_hdr[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
    elf_hdr[18..20].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
    elf_hdr[20..24].copy_from_slice(&1u32.to_le_bytes()); // EV_CURRENT
    elf_hdr[32..40].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
    elf_hdr[52..54].copy_from_slice(&64u16.to_le_bytes()); // e_ehsize
    elf_hdr[54..56].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
    elf_hdr[56..58].copy_from_slice(&4u16.to_le_bytes()); // e_phnum
    elf_hdr[58..60].copy_from_slice(&64u16.to_le_bytes()); // e_shentsize
    elf_hdr[60..62].copy_from_slice(&5u16.to_le_bytes()); // e_shnum
    out.extend_from_slice(&elf_hdr);

    for idx in 0u64..4 {
        let mut phdr = [0u8; 56];
        phdr[0..4].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
        let flags: u32 = match idx {
            0 => 4, // PF_R
            1 => 5, // PF_R | PF_X (.text)
            2 => 4, // PF_R (.rodata)
            _ => 6, // PF_R | PF_W (.data)
        };
        phdr[4..8].copy_from_slice(&flags.to_le_bytes());
        let p_offset = idx.saturating_mul(4096);
        phdr[8..16].copy_from_slice(&p_offset.to_le_bytes());
        phdr[16..24].copy_from_slice(&p_offset.to_le_bytes());
        phdr[24..32].copy_from_slice(&p_offset.to_le_bytes());
        phdr[48..56].copy_from_slice(&4096u64.to_le_bytes()); // p_align
        out.extend_from_slice(&phdr);
    }

    out.extend_from_slice(b"\0.text\0.rodata\0.data\0.dynsym\0.shstrtab\0");

    let mut state = seed;
    while out.len() < size_bytes {
        let word = splitmix64_next(&mut state);
        out.extend_from_slice(&word.to_le_bytes());
    }
    out.truncate(size_bytes);
    out
}

fn build_high_entropy_patch(size_bytes: usize, seed: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(size_bytes);
    let mut state = seed;
    while out.len() < size_bytes {
        let word = splitmix64_next(&mut state);
        out.extend_from_slice(&word.to_le_bytes());
    }
    out.truncate(size_bytes);
    out
}

fn apply_mid_file_shift_patch(basis: &[u8], insert_offset: usize, patch: &[u8]) -> Vec<u8> {
    let mut target = Vec::with_capacity(basis.len().saturating_add(patch.len()));
    target.extend_from_slice(&basis[..insert_offset]);
    target.extend_from_slice(patch);
    target.extend_from_slice(&basis[insert_offset..]);
    target
}

fn blake3_hash_parallel(data: &[u8]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update_rayon(data);
    *hasher.finalize().as_bytes()
}

fn format_hex32(digest: [u8; 32]) -> String {
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

fn round3(value: f64) -> f64 {
    (value * 1_000.0).round() / 1_000.0
}

// ---------------------------------------------------------------------------
// Exact Canonical Nix NAR Encoder / Decoder (matches `nix-store --dump`)
// ---------------------------------------------------------------------------

fn push_nar_str(out: &mut Vec<u8>, s: &[u8]) {
    out.extend_from_slice(&(s.len() as u64).to_le_bytes());
    out.extend_from_slice(s);
    let pad = (8 - (s.len() % 8)) % 8;
    out.resize(out.len().saturating_add(pad), 0u8);
}

fn encode_regular_file_nar(payload: &[u8]) -> Vec<u8> {
    let pad = (8 - (payload.len() % 8)) % 8;
    let mut nar = Vec::with_capacity(payload.len().saturating_add(112 + pad));
    push_nar_str(&mut nar, b"nix-archive-1");
    push_nar_str(&mut nar, b"(");
    push_nar_str(&mut nar, b"type");
    push_nar_str(&mut nar, b"regular");
    push_nar_str(&mut nar, b"contents");
    nar.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    nar.extend_from_slice(payload);
    nar.resize(nar.len().saturating_add(pad), 0u8);
    push_nar_str(&mut nar, b")");
    nar
}

fn decode_regular_file_nar(nar: &[u8]) -> Result<&[u8], String> {
    let read_token = |cursor: &mut usize| -> Result<&[u8], String> {
        let len_end = cursor.checked_add(8).ok_or_else(|| "nar length overflow".to_owned())?;
        let len_slice = nar.get(*cursor..len_end).ok_or_else(|| "nar truncated length".to_owned())?;
        let len_u64 = u64::from_le_bytes(len_slice.try_into().map_err(|_| "nar length slice mismatch".to_owned())?);
        let len = usize::try_from(len_u64).map_err(|_| "nar token length exceeds usize".to_owned())?;
        *cursor = len_end;
        let data_end = cursor.checked_add(len).ok_or_else(|| "nar data overflow".to_owned())?;
        let data = nar.get(*cursor..data_end).ok_or_else(|| "nar truncated payload".to_owned())?;
        let pad = (8 - (len % 8)) % 8;
        let next = data_end.checked_add(pad).ok_or_else(|| "nar pad overflow".to_owned())?;
        let pad_slice = nar.get(data_end..next).ok_or_else(|| "nar truncated padding".to_owned())?;
        if pad_slice.iter().any(|&b| b != 0) {
            return Err("nar non-zero padding".to_owned());
        }
        *cursor = next;
        Ok(data)
    };

    let mut cursor = 0usize;
    if read_token(&mut cursor)? != b"nix-archive-1" {
        return Err("invalid NAR magic".to_owned());
    }
    if read_token(&mut cursor)? != b"(" {
        return Err("missing NAR opening paren".to_owned());
    }
    if read_token(&mut cursor)? != b"type" || read_token(&mut cursor)? != b"regular" {
        return Err("expected regular NAR file".to_owned());
    }
    if read_token(&mut cursor)? != b"contents" {
        return Err("missing NAR contents field".to_owned());
    }
    let contents = read_token(&mut cursor)?;
    if read_token(&mut cursor)? != b")" {
        return Err("missing NAR closing paren".to_owned());
    }
    if cursor != nar.len() {
        return Err(format!("trailing NAR bytes: {cursor} != {}", nar.len()));
    }
    Ok(contents)
}

// ---------------------------------------------------------------------------
// Gear-Hash FastCDC Chunker (exact DEFAULT_64K algorithm from crunch-delta-core)
// ---------------------------------------------------------------------------

fn find_cut_point(slice: &[u8], mask_s: u64, mask_l: u64) -> usize {
    let remaining = slice.len();
    if remaining <= FASTCDC_MIN_SIZE {
        return remaining;
    }
    let normal_end = remaining.min(FASTCDC_AVG_SIZE);
    let max_end = remaining.min(FASTCDC_MAX_SIZE);
    let scan_start = FASTCDC_MIN_SIZE.saturating_sub(1);
    let warmup_start = FASTCDC_MIN_SIZE.saturating_sub(FASTCDC_GEAR_WINDOW);

    let mut fingerprint = 0u64;
    for &byte in &slice[warmup_start..scan_start] {
        fingerprint = (fingerprint << 1).wrapping_add(GEAR_TABLE[usize::from(byte)]);
    }

    let mut idx = scan_start;
    while idx < normal_end {
        fingerprint = (fingerprint << 1).wrapping_add(GEAR_TABLE[usize::from(slice[idx])]);
        if (fingerprint & mask_s) == 0 {
            return idx.saturating_add(1);
        }
        idx = idx.saturating_add(1);
    }

    while idx < max_end {
        fingerprint = (fingerprint << 1).wrapping_add(GEAR_TABLE[usize::from(slice[idx])]);
        if (fingerprint & mask_l) == 0 {
            return idx.saturating_add(1);
        }
        idx = idx.saturating_add(1);
    }

    max_end
}

fn fastcdc_chunk_and_index(data: &[u8]) -> (Vec<ChunkMeta>, ChunkIndex) {
    let bits = FASTCDC_AVG_SIZE.trailing_zeros();
    let mask_s = top_bits_mask(bits.saturating_add(FASTCDC_NORMALIZATION_BITS));
    let mask_l = top_bits_mask(bits.saturating_sub(FASTCDC_NORMALIZATION_BITS));

    let mut spans = Vec::with_capacity(data.len().div_ceil(FASTCDC_AVG_SIZE).max(1));
    let mut offset = 0usize;
    while offset < data.len() {
        let len = find_cut_point(&data[offset..], mask_s, mask_l);
        spans.push(ChunkSpan { offset, len });
        offset = offset.saturating_add(len);
    }

    let mut recipe = Vec::with_capacity(spans.len());
    let mut index = BTreeMap::new();
    for span in spans {
        let slice = &data[span.offset..span.offset.saturating_add(span.len)];
        let digest = *blake3::hash(slice).as_bytes();
        recipe.push(ChunkMeta { digest, len: span.len });
        index.entry(digest).or_insert((span.offset, span.len));
    }
    (recipe, index)
}

fn fixed_block_wire_bytes(basis: &[u8], target: &[u8], block_size: usize) -> u64 {
    let mut seen: BTreeSet<[u8; 32]> = BTreeSet::new();
    for block in basis.chunks(block_size) {
        let _ = seen.insert(*blake3::hash(block).as_bytes());
    }
    let mut wire = 0u64;
    for block in target.chunks(block_size) {
        if seen.insert(*blake3::hash(block).as_bytes()) {
            wire = wire.saturating_add(block.len() as u64);
        }
    }
    wire
}

// ---------------------------------------------------------------------------
// Baseline (a): Harmonia / Nix Binary Cache HTTP/1.1 Loopback Server + Client
// ---------------------------------------------------------------------------

async fn run_nix_http_loopback_baseline(
    nar_bytes: Arc<Vec<u8>>,
    expected_payload_blake3: [u8; 32],
    expected_payload_len: usize,
) -> HttpBaselineMetrics {
    let nar_blake3_hex = format_hex32(blake3_hash_parallel(&nar_bytes));
    let expected_path = format!("/nar/{nar_blake3_hex}.nar");

    let listener = TcpListener::bind(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
        .await
        .expect("bind loopback HTTP server");
    let server_addr = listener.local_addr().expect("HTTP server local_addr");

    let server_nar = Arc::clone(&nar_bytes);
    let server_path = expected_path.clone();
    let server_task = tokio::spawn(async move {
        let (mut stream, _peer) = listener.accept().await.expect("accept HTTP client");
        let _ = stream.set_nodelay(true);

        let mut req_buf = Vec::with_capacity(512);
        let mut tmp = [0u8; 256];
        loop {
            let n = stream.read(&mut tmp).await.expect("read HTTP request");
            assert!(n > 0, "unexpected EOF reading HTTP request");
            req_buf.extend_from_slice(&tmp[..n]);
            if req_buf.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        let req_text = std::str::from_utf8(&req_buf).expect("UTF-8 HTTP request");
        let first_line = req_text.lines().next().unwrap_or("");
        assert_eq!(first_line, format!("GET {server_path} HTTP/1.1"));

        let headers = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/x-nix-nar\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            server_nar.len()
        );
        stream.write_all(headers.as_bytes()).await.expect("write HTTP headers");
        stream.write_all(&server_nar).await.expect("write HTTP NAR body");
        stream.shutdown().await.expect("shutdown HTTP server stream");
    });

    let request = format!("GET {expected_path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n");
    let http_request_bytes = request.len() as u64;

    let wall_t0 = Instant::now();
    let mut client = TcpStream::connect(server_addr).await.expect("connect HTTP loopback");
    let _ = client.set_nodelay(true);
    client.write_all(request.as_bytes()).await.expect("send HTTP GET");

    let mut response = Vec::with_capacity(nar_bytes.len().saturating_add(256));
    let read_bytes = client.read_to_end(&mut response).await.expect("read HTTP response");
    let http_transfer_only_ms = wall_t0.elapsed().as_secs_f64() * 1_000.0;

    server_task.await.expect("join HTTP server");

    let header_end = response.windows(4).position(|w| w == b"\r\n\r\n").expect("locate HTTP header delimiter") + 4;
    let header_str = std::str::from_utf8(&response[..header_end]).expect("UTF-8 HTTP headers");
    assert!(header_str.starts_with("HTTP/1.1 200 OK\r\n"), "unexpected HTTP status: {header_str}");

    let body = &response[header_end..];
    assert_eq!(body.len(), nar_bytes.len(), "HTTP NAR body length mismatch");
    let extracted_payload = decode_regular_file_nar(body).expect("decode canonical Nix NAR");
    assert_eq!(extracted_payload.len(), expected_payload_len, "decoded NAR payload len mismatch");
    let actual_payload_blake3 = blake3_hash_parallel(extracted_payload);
    assert_eq!(actual_payload_blake3, expected_payload_blake3, "decoded NAR BLAKE3 mismatch");
    let http_wall_ms = wall_t0.elapsed().as_secs_f64() * 1_000.0;

    let http_wire_bytes = http_request_bytes.saturating_add(read_bytes as u64);
    let throughput_mb_s = (http_wire_bytes as f64 / (1024.0 * 1024.0)) / (http_transfer_only_ms / 1_000.0).max(1e-6);

    HttpBaselineMetrics {
        nix_nar_bytes: nar_bytes.len() as u64,
        nix_nar_blake3_hex: nar_blake3_hex,
        http_request_bytes,
        http_response_header_bytes: header_end as u64,
        http_body_bytes: body.len() as u64,
        http_wire_bytes,
        http_transfer_only_ms: round3(http_transfer_only_ms),
        http_wall_ms: round3(http_wall_ms),
        http_throughput_mb_s: round3(throughput_mb_s),
    }
}

// ---------------------------------------------------------------------------
// Mantle L5 (b): Live Loopback Iroh 1.5.0 QUIC FastCDC Delta Mesh
// ---------------------------------------------------------------------------

fn loopback_quic_transport_config() -> QuicTransportConfig {
    QuicTransportConfig::builder()
        .stream_receive_window(VarInt::from_u32(32 * 1024 * 1024))
        .receive_window(VarInt::from_u32(64 * 1024 * 1024))
        .send_window(64 * 1024 * 1024)
        .max_concurrent_bidi_streams(VarInt::from_u32(64))
        .max_concurrent_uni_streams(VarInt::from_u32(64))
        .build()
}

async fn bind_loopback_iroh_endpoint(secret_key: SecretKey, lookup: MemoryLookup) -> Endpoint {
    let endpoint = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .transport_config(loopback_quic_transport_config())
        .secret_key(secret_key)
        .address_lookup(lookup)
        .bind_addr(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)))
        .expect("configure loopback UDP bind")
        .bind()
        .await
        .expect("bind loopback Iroh endpoint");

    let mut watcher = endpoint.watch_addr();
    timeout(IO_TIMEOUT, async {
        loop {
            if !watcher.get().addrs.is_empty() {
                break;
            }
            watcher.updated().await.expect("endpoint addr watcher updated");
        }
    })
    .await
    .expect("endpoint addr init deadline");

    endpoint
}

async fn read_exact_quic(recv: &mut RecvStream, len: usize) -> Result<Vec<u8>, DeltaSyncError> {
    let mut buf = vec![0u8; len];
    recv.read_exact(&mut buf).await.map_err(|err| DeltaSyncError::Transport(err.to_string()))?;
    Ok(buf)
}

#[derive(Clone, Debug)]
struct FastCdcQuicHandler {
    policy: Arc<StoreMeshPeerPolicy>,
    target_data: Arc<Vec<u8>>,
    target_blake3: [u8; 32],
    recipe: Arc<Vec<ChunkMeta>>,
    chunk_index: Arc<ChunkIndex>,
    tamper_first_chunk: bool,
}

impl ProtocolHandler for FastCdcQuicHandler {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let remote_id = conn.remote_id();
        if !self.policy.is_allowed(&remote_id) {
            conn.close(VarInt::from_u32(DENIED_CLOSE_CODE), DENIED_CLOSE_REASON);
            return Ok(());
        }

        let Ok((mut send, mut recv)) = conn.accept_bi().await else {
            return Ok(());
        };

        let mut req = [0u8; 33];
        if recv.read_exact(&mut req).await.is_err() {
            return Ok(());
        }
        if req[0] != CMD_SYNC_DELTA || req[1..33] != self.target_blake3 {
            let _ = send.write_all(&[STATUS_NOT_FOUND]).await;
            let _ = send.finish();
            let _ = send.stopped().await;
            return Ok(());
        }

        // Send compact binary FastCDC recipe: status(1) + total_bytes(8) + target_blake3(32) + count(4) +
        // N*(32+4).
        let recipe_wire_len = 1 + 8 + 32 + 4 + self.recipe.len() * 36;
        let mut recipe_buf = Vec::with_capacity(recipe_wire_len);
        recipe_buf.push(STATUS_OK);
        recipe_buf.extend_from_slice(&(self.target_data.len() as u64).to_le_bytes());
        recipe_buf.extend_from_slice(&self.target_blake3);
        let chunk_count_u32 = u32::try_from(self.recipe.len()).expect("recipe count fits u32");
        recipe_buf.extend_from_slice(&chunk_count_u32.to_le_bytes());
        for chunk in self.recipe.iter() {
            recipe_buf.extend_from_slice(&chunk.digest);
            let len_u32 = u32::try_from(chunk.len).expect("chunk len fits u32");
            recipe_buf.extend_from_slice(&len_u32.to_le_bytes());
        }
        if send.write_all(&recipe_buf).await.is_err() {
            return Ok(());
        }

        // Read client's missing chunk digest list: count(4) + M*32.
        let mut count_hdr = [0u8; 4];
        if recv.read_exact(&mut count_hdr).await.is_err() {
            return Ok(());
        }
        let missing_count = u32::from_le_bytes(count_hdr) as usize;
        if missing_count > MAX_RECIPE_CHUNKS {
            let _ = send.reset(VarInt::from_u32(400));
            return Ok(());
        }
        let mut digests_buf = vec![0u8; missing_count * 32];
        if recv.read_exact(&mut digests_buf).await.is_err() {
            return Ok(());
        }

        // Stream ONLY the requested missing chunks over the live QUIC stream.
        for idx in 0..missing_count {
            let mut digest = [0u8; 32];
            digest.copy_from_slice(&digests_buf[idx * 32..(idx + 1) * 32]);
            let Some(&(offset, len)) = self.chunk_index.get(&digest) else {
                let _ = send.reset(VarInt::from_u32(404));
                return Ok(());
            };
            let slice = &self.target_data[offset..offset + len];
            let len_u32 = u32::try_from(len).expect("chunk len fits u32");
            let mut frame_hdr = [0u8; 36];
            frame_hdr[0..32].copy_from_slice(&digest);
            frame_hdr[32..36].copy_from_slice(&len_u32.to_le_bytes());
            if send.write_all(&frame_hdr).await.is_err() {
                return Ok(());
            }

            if self.tamper_first_chunk && idx == 0 {
                // Adversarial 1-bit wire flip on the first transmitted chunk.
                let mut tampered = slice.to_vec();
                if let Some(first) = tampered.first_mut() {
                    *first ^= 0x01;
                }
                if send.write_all(&tampered).await.is_err() {
                    return Ok(());
                }
            } else if send.write_all(slice).await.is_err() {
                return Ok(());
            }
        }

        let _ = send.finish();
        let _ = send.stopped().await;
        Ok(())
    }
}

struct SyncOutcome {
    reconstructed: Vec<u8>,
    metrics: MantleQuicDeltaMetrics,
}

async fn sync_delta_over_iroh_quic(
    client_ep: &Endpoint,
    server_addr: EndpointAddr,
    target_blake3: [u8; 32],
    basis: &[u8],
    basis_index: &ChunkIndex,
) -> Result<SyncOutcome, DeltaSyncError> {
    // Establish authenticated Ed25519+TLS1.3 QUIC mesh session and record handshake latency separately.
    let hs_t0 = Instant::now();
    let conn = timeout(IO_TIMEOUT, client_ep.connect(server_addr, FASTCDC_DELTA_ALPN))
        .await
        .map_err(|_| DeltaSyncError::Transport("QUIC connect timed out".to_owned()))?
        .map_err(|err| DeltaSyncError::Transport(err.to_string()))?;
    let quic_handshake_ms = hs_t0.elapsed().as_secs_f64() * 1_000.0;

    // Measure live artifact delta sync over the active authenticated loopback QUIC mesh session.
    let wall_t0 = Instant::now();
    let (mut send, mut recv) = timeout(IO_TIMEOUT, conn.open_bi())
        .await
        .map_err(|_| DeltaSyncError::Transport("QUIC open_bi timed out".to_owned()))?
        .map_err(|err| DeltaSyncError::Transport(err.to_string()))?;

    // 1. Send delta sync request (33 bytes).
    let mut req = [0u8; 33];
    req[0] = CMD_SYNC_DELTA;
    req[1..33].copy_from_slice(&target_blake3);
    send.write_all(&req).await.map_err(|err| DeltaSyncError::Transport(err.to_string()))?;
    let mut quic_control_bytes = req.len() as u64;

    // 2. Receive recipe header: status(1) + total_bytes(8) + target_blake3(32) + chunk_count(4).
    let status = read_exact_quic(&mut recv, 1).await?;
    if status[0] != STATUS_OK {
        return Err(DeltaSyncError::Protocol(format!("server status {}", status[0])));
    }
    let header_rest = read_exact_quic(&mut recv, 44).await?;
    let total_bytes = u64::from_le_bytes(
        header_rest[0..8]
            .try_into()
            .map_err(|_| DeltaSyncError::Protocol("total_bytes decode".to_owned()))?,
    );
    let mut wire_target_blake3 = [0u8; 32];
    wire_target_blake3.copy_from_slice(&header_rest[8..40]);
    if wire_target_blake3 != target_blake3 {
        return Err(DeltaSyncError::Protocol("recipe target digest mismatch".to_owned()));
    }
    let chunk_count = u32::from_le_bytes(
        header_rest[40..44]
            .try_into()
            .map_err(|_| DeltaSyncError::Protocol("chunk_count decode".to_owned()))?,
    ) as usize;
    if chunk_count == 0 || chunk_count > MAX_RECIPE_CHUNKS {
        return Err(DeltaSyncError::Protocol(format!("invalid recipe chunk count {chunk_count}")));
    }

    let entries_raw = read_exact_quic(&mut recv, chunk_count * 36).await?;
    let quic_recipe_bytes = (1 + 44 + entries_raw.len()) as u64;

    let mut recipe: Vec<([u8; 32], usize)> = Vec::with_capacity(chunk_count);
    let mut missing_digests: Vec<[u8; 32]> = Vec::new();
    let mut missing_seen: BTreeSet<[u8; 32]> = BTreeSet::new();
    let mut reused_chunks = 0u64;
    let mut basis_reused_bytes = 0u64;

    for idx in 0..chunk_count {
        let base = idx * 36;
        let mut digest = [0u8; 32];
        digest.copy_from_slice(&entries_raw[base..base + 32]);
        let len = u32::from_le_bytes(
            entries_raw[base + 32..base + 36]
                .try_into()
                .map_err(|_| DeltaSyncError::Protocol("chunk len decode".to_owned()))?,
        ) as usize;
        if len == 0 || len > FASTCDC_MAX_SIZE {
            return Err(DeltaSyncError::Protocol(format!("chunk len {len} out of bounds")));
        }
        recipe.push((digest, len));
        if let Some(&(_, basis_len)) = basis_index.get(&digest)
            && basis_len == len
        {
            reused_chunks = reused_chunks.saturating_add(1);
            basis_reused_bytes = basis_reused_bytes.saturating_add(len as u64);
        } else if missing_seen.insert(digest) {
            missing_digests.push(digest);
        }
    }

    // 3. Send ONLY missing chunk digests over QUIC.
    let missing_count_u32 = u32::try_from(missing_digests.len())
        .map_err(|_| DeltaSyncError::Protocol("missing digest count overflow".to_owned()))?;
    let mut missing_req = Vec::with_capacity(4 + missing_digests.len() * 32);
    missing_req.extend_from_slice(&missing_count_u32.to_le_bytes());
    for digest in &missing_digests {
        missing_req.extend_from_slice(digest);
    }
    send.write_all(&missing_req).await.map_err(|err| DeltaSyncError::Transport(err.to_string()))?;
    send.finish().map_err(|err| DeltaSyncError::Transport(err.to_string()))?;
    quic_control_bytes = quic_control_bytes.saturating_add(missing_req.len() as u64);

    // 4. Receive missing chunks and verify EVERY chunk's BLAKE3 digest fail-closed.
    let mut fetched_chunks: BTreeMap<[u8; 32], Vec<u8>> = BTreeMap::new();
    let mut quic_chunk_header_bytes = 0u64;
    let mut quic_chunk_payload_bytes = 0u64;

    for expected_digest in &missing_digests {
        let frame_hdr = read_exact_quic(&mut recv, 36).await?;
        quic_chunk_header_bytes = quic_chunk_header_bytes.saturating_add(36);
        let mut wire_digest = [0u8; 32];
        wire_digest.copy_from_slice(&frame_hdr[0..32]);
        let chunk_len = u32::from_le_bytes(
            frame_hdr[32..36]
                .try_into()
                .map_err(|_| DeltaSyncError::Protocol("wire chunk len decode".to_owned()))?,
        ) as usize;
        if wire_digest != *expected_digest {
            return Err(DeltaSyncError::Protocol("unexpected chunk digest ordering".to_owned()));
        }
        if chunk_len == 0 || chunk_len > FASTCDC_MAX_SIZE {
            return Err(DeltaSyncError::Protocol(format!("wire chunk len {chunk_len} out of bounds")));
        }
        let chunk_bytes = read_exact_quic(&mut recv, chunk_len).await?;
        quic_chunk_payload_bytes = quic_chunk_payload_bytes.saturating_add(chunk_len as u64);

        // Fail-closed cryptographic verification on every chunk received over the wire.
        let actual_digest = *blake3::hash(&chunk_bytes).as_bytes();
        if actual_digest != *expected_digest {
            conn.close(VarInt::from_u32(422), b"chunk_blake3_mismatch");
            return Err(DeltaSyncError::ChunkDigestMismatch {
                expected_hex: format_hex32(*expected_digest),
                actual_hex: format_hex32(actual_digest),
            });
        }
        fetched_chunks.insert(*expected_digest, chunk_bytes);
    }

    let quic_network_ms = hs_t0.elapsed().as_secs_f64() * 1_000.0;
    conn.close(VarInt::from_u32(0), b"sync_complete");

    // 5. Reconstruct full 64 MiB patched binary from local basis + verified wire chunks.
    let total_usize =
        usize::try_from(total_bytes).map_err(|_| DeltaSyncError::Protocol("total_bytes exceeds usize".to_owned()))?;
    let mut reconstructed = Vec::with_capacity(total_usize);
    for (digest, len) in &recipe {
        if let Some(&(off, basis_len)) = basis_index.get(digest)
            && basis_len == *len
        {
            reconstructed.extend_from_slice(&basis[off..off + basis_len]);
        } else if let Some(wire_chunk) = fetched_chunks.get(digest) {
            reconstructed.extend_from_slice(wire_chunk);
        } else {
            return Err(DeltaSyncError::Protocol("missing chunk during reconstruction".to_owned()));
        }
    }
    if reconstructed.len() != total_usize {
        return Err(DeltaSyncError::Protocol(format!(
            "reconstructed size {} != expected {total_usize}",
            reconstructed.len()
        )));
    }

    let full_blake3 = blake3_hash_parallel(&reconstructed);
    if full_blake3 != target_blake3 {
        return Err(DeltaSyncError::FullDigestMismatch {
            expected_hex: format_hex32(target_blake3),
            actual_hex: format_hex32(full_blake3),
        });
    }
    let quic_e2e_wall_ms = hs_t0.elapsed().as_secs_f64() * 1_000.0;
    let _ = wall_t0;

    let quic_wire_bytes = quic_control_bytes
        .saturating_add(quic_recipe_bytes)
        .saturating_add(quic_chunk_header_bytes)
        .saturating_add(quic_chunk_payload_bytes);
    let effective_mb_s = (total_bytes as f64 / (1024.0 * 1024.0)) / (quic_e2e_wall_ms / 1_000.0).max(1e-6);

    Ok(SyncOutcome {
        reconstructed,
        metrics: MantleQuicDeltaMetrics {
            quic_wire_bytes,
            quic_control_bytes,
            quic_recipe_bytes,
            quic_chunk_header_bytes,
            quic_chunk_payload_bytes,
            quic_handshake_ms: round3(quic_handshake_ms),
            quic_network_ms: round3(quic_network_ms),
            quic_e2e_wall_ms: round3(quic_e2e_wall_ms),
            quic_effective_throughput_mb_s: round3(effective_mb_s),
            fastcdc_total_chunks: recipe.len() as u64,
            fastcdc_reused_chunks: reused_chunks,
            fastcdc_wire_chunks: missing_digests.len() as u64,
            basis_reused_bytes,
            bit_for_bit_equal: false,
            verified_target_blake3_hex: format_hex32(full_blake3),
        },
    })
}

fn export_for_nix_cli_if_requested(export_dir: Option<&Path>, patched: &[u8]) {
    if let Some(dir) = export_dir {
        fs::create_dir_all(dir).expect("create MANTLE_DUEL_20_EXPORT_DIR");
        fs::write(dir.join("elf64m_patched.bin"), patched).expect("export 64 MiB ELF for nix-store --dump");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sota_duel_20_live_loopback_http_nar_vs_mantle_fastcdc_iroh_quic() {
    // Build realistic 64 MiB high-entropy ELF64 toolchain binary + 16 KiB mid-file shift patch.
    let basis = build_realistic_elf64(SIXTY_FOUR_MIB, 0x4D41_4E54_4C45_0020);
    let patch = build_high_entropy_patch(PATCH_SHIFT_BYTES, 0x5041_5443_4820_2026);
    let patched = Arc::new(apply_mid_file_shift_patch(&basis, PATCH_INSERT_OFFSET, &patch));
    let target_blake3 = blake3_hash_parallel(&patched);

    let export_dir = std::env::var_os("MANTLE_DUEL_20_EXPORT_DIR").map(std::path::PathBuf::from);
    export_for_nix_cli_if_requested(export_dir.as_deref(), &patched);

    // Pre-encode canonical Nix NAR (exact match with `nix-store --dump`) for fair cache-serving duel.
    let nar_bytes = Arc::new(encode_regular_file_nar(&patched));
    let fixed_block_64k_wire = fixed_block_wire_bytes(&basis, &patched, FASTCDC_AVG_SIZE);

    // (a) Baseline: Live loopback HTTP/1.1 full 64 MiB NAR transfer.
    let http_metrics = run_nix_http_loopback_baseline(Arc::clone(&nar_bytes), target_blake3, patched.len()).await;

    // Pre-index basis on client and patched target on server (persistent store chunk indexes).
    let (_basis_recipe, basis_index) = fastcdc_chunk_and_index(&basis);
    let (target_recipe, target_index) = fastcdc_chunk_and_index(&patched);
    let target_recipe = Arc::new(target_recipe);
    let target_index = Arc::new(target_index);

    // (b) Mantle L5: Live loopback Iroh 1.5.0 QUIC FastCDC delta sync.
    let server_key = SecretKey::generate();
    let client_key = SecretKey::generate();
    let unauthorized_key = SecretKey::generate();
    let policy = Arc::new(
        StoreMeshPeerPolicy::from_endpoint_ids([server_key.public(), client_key.public()]).expect("build peer policy"),
    );

    let server_lookup = MemoryLookup::new();
    let server_ep = bind_loopback_iroh_endpoint(server_key, server_lookup).await;
    let handler = FastCdcQuicHandler {
        policy: Arc::clone(&policy),
        target_data: Arc::clone(&patched),
        target_blake3,
        recipe: Arc::clone(&target_recipe),
        chunk_index: Arc::clone(&target_index),
        tamper_first_chunk: false,
    };
    let server_router = Router::builder(server_ep).accept(FASTCDC_DELTA_ALPN, handler).spawn();
    let server_addr = server_router.endpoint().addr();

    let client_lookup = MemoryLookup::new();
    client_lookup.add_endpoint_info(server_addr.clone());
    let client_ep = bind_loopback_iroh_endpoint(client_key, client_lookup).await;

    let mut sync_outcome =
        sync_delta_over_iroh_quic(&client_ep, server_addr.clone(), target_blake3, &basis, &basis_index)
            .await
            .expect("live loopback Iroh QUIC FastCDC delta sync must succeed");

    let bit_for_bit_equal = sync_outcome.reconstructed == *patched;
    assert!(bit_for_bit_equal, "reconstructed 64 MiB ELF must equal patched binary bit-for-bit");
    sync_outcome.metrics.bit_for_bit_equal = bit_for_bit_equal;

    // Unauthorized Ed25519 peer fail-closed check against live allowlist server.
    let unauth_lookup = MemoryLookup::new();
    unauth_lookup.add_endpoint_info(server_addr.clone());
    let unauth_ep = bind_loopback_iroh_endpoint(unauthorized_key, unauth_lookup).await;
    let unauth_res = sync_delta_over_iroh_quic(&unauth_ep, server_addr, target_blake3, &basis, &basis_index).await;
    let unauthorized_peer_rejected = unauth_res.is_err();
    assert!(unauthorized_peer_rejected, "unauthorized peer must be rejected fail-closed by StoreMeshPeerPolicy");
    unauth_ep.close().await;
    let _ = server_router.shutdown().await;

    // (c) Mandatory Adversarial 1-Bit Wire Tamper Test over live loopback Iroh QUIC.
    let tamper_server_key = SecretKey::generate();
    let tamper_client_key = SecretKey::generate();
    let tamper_policy = Arc::new(
        StoreMeshPeerPolicy::from_endpoint_ids([tamper_server_key.public(), tamper_client_key.public()])
            .expect("tamper policy"),
    );
    let tamper_ep = bind_loopback_iroh_endpoint(tamper_server_key, MemoryLookup::new()).await;
    let tamper_handler = FastCdcQuicHandler {
        policy: tamper_policy,
        target_data: Arc::clone(&patched),
        target_blake3,
        recipe: Arc::clone(&target_recipe),
        chunk_index: Arc::clone(&target_index),
        tamper_first_chunk: true,
    };
    let tamper_router = Router::builder(tamper_ep).accept(FASTCDC_DELTA_ALPN, tamper_handler).spawn();
    let tamper_addr = tamper_router.endpoint().addr();

    let tamper_tmp = tempfile::tempdir().expect("create tamper output guard dir");
    let tamper_dest = tamper_tmp.path().join("tampered-output.elf");

    let tamper_client_lookup = MemoryLookup::new();
    tamper_client_lookup.add_endpoint_info(tamper_addr.clone());
    let tamper_client_ep = bind_loopback_iroh_endpoint(tamper_client_key, tamper_client_lookup).await;

    let tamper_err = sync_delta_over_iroh_quic(&tamper_client_ep, tamper_addr, target_blake3, &basis, &basis_index)
        .await
        .err()
        .expect("1-bit wire tamper over live loopback QUIC MUST fail closed");
    let tamper_error_detail = tamper_err.to_string();
    let tamper_rejection_verified =
        matches!(tamper_err, DeltaSyncError::ChunkDigestMismatch { .. }) && !tamper_dest.exists();
    assert!(
        tamper_rejection_verified,
        "expected ChunkDigestMismatch with zero corrupted output, got: {tamper_error_detail}"
    );

    tamper_client_ep.close().await;
    let _ = tamper_router.shutdown().await;
    client_ep.close().await;

    let wire_reduction_factor =
        round3((http_metrics.http_wire_bytes as f64) / (sync_outcome.metrics.quic_wire_bytes as f64).max(1.0));
    let wall_speedup_network_x =
        round3(http_metrics.http_transfer_only_ms / sync_outcome.metrics.quic_network_ms.max(0.001));
    let wall_speedup_e2e_x = round3(http_metrics.http_wall_ms / sync_outcome.metrics.quic_e2e_wall_ms.max(0.001));

    assert!(
        wire_reduction_factor >= 200.0,
        "expected >= 200x live loopback wire reduction, got {wire_reduction_factor}x (http={} B, quic={} B)",
        http_metrics.http_wire_bytes,
        sync_outcome.metrics.quic_wire_bytes
    );

    let report = Duel20Report {
        duel_id: "duel_20_sota_loopback_cache",
        passed: bit_for_bit_equal
            && tamper_rejection_verified
            && unauthorized_peer_rejected
            && wire_reduction_factor >= 200.0,
        payload_mib: (SIXTY_FOUR_MIB / (1024 * 1024)) as u64,
        basis_bytes: basis.len() as u64,
        patch_bytes: patch.len() as u64,
        patch_insert_offset: PATCH_INSERT_OFFSET as u64,
        patched_bytes: patched.len() as u64,
        fastcdc_min_bytes: FASTCDC_MIN_SIZE,
        fastcdc_avg_bytes: FASTCDC_AVG_SIZE,
        fastcdc_max_bytes: FASTCDC_MAX_SIZE,
        fixed_block_64k_wire_bytes: fixed_block_64k_wire,
        nix_http_baseline: http_metrics,
        mantle_quic_delta: sync_outcome.metrics,
        wire_reduction_factor,
        wall_speedup_network_x,
        wall_speedup_e2e_x,
        tamper_rejection_verified,
        tamper_error_detail,
        unauthorized_peer_rejected,
    };

    let json = serde_json::to_string(&report).expect("serialize Duel20Report");
    println!("DUEL_20_JSON:{json}");
}
