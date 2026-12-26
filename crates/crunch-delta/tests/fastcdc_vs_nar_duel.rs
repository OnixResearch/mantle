#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::fs;
use std::io::BufReader;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Instant;

use crunch_delta::FastCdcChunkSource;
use crunch_delta::FastCdcConfig;
use crunch_delta::FastCdcVerifyError;
use crunch_delta::FileWireChunkSource;
use crunch_delta::MissingChunkSpec;
use crunch_delta::StreamingDeltaSyncRequest;
use crunch_delta::StreamingSyncConfig;
use crunch_delta::StreamingSyncError;
use crunch_delta::VerifiedFastCdcDelta;
use crunch_delta::WireChunkBatchSource;
use crunch_delta::WireChunkFrame;
use crunch_delta::index_file_fastcdc_streaming;
use crunch_delta::plan_missing_chunks;
use crunch_delta::sync_file_delta_streaming;
use serde::Serialize;

const THIRTY_TWO_MIB: usize = 32 * 1024 * 1024;
const SIXTY_FOUR_KIB_SHIFT_PATCH: usize = 64 * 1024 + 17;
const FOUR_KIB_SHIFT_PATCH: usize = 4 * 1024 + 13;
const ZSTD_CACHE_LEVEL: i32 = 3;

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Serialize)]
struct PayloadDuelMetrics {
    label: String,
    source_binary: String,
    fastcdc_preset: String,
    fastcdc_min_bytes: usize,
    fastcdc_avg_bytes: usize,
    fastcdc_max_bytes: usize,
    basis_bytes: u64,
    patch_bytes: u64,
    patch_insert_offset: u64,
    target_bytes: u64,
    nix_nar_bytes: u64,
    nix_nar_zstd_bytes: u64,
    nix_nar_zstd_level: i32,
    nix_nar_serialize_ms: f64,
    nix_nar_zstd_ms: f64,
    fixed_block_wire_bytes: u64,
    fixed_block_wire_pct: f64,
    mantle_wire_bytes: u64,
    mantle_basis_reused_bytes: u64,
    mantle_total_chunks: u64,
    mantle_reused_chunks: u64,
    mantle_wire_chunks: u64,
    mantle_bandwidth_savings_bps: u16,
    mantle_wire_ratio_bps: u16,
    mantle_batches_executed: u64,
    mantle_peak_batch_buffer_bytes: usize,
    mantle_index_ms: f64,
    mantle_sync_ms: f64,
    mantle_throughput_mb_s: f64,
    reduction_vs_nix_nar_x: f64,
    reduction_vs_nix_nar_zstd_x: f64,
    reduction_vs_fixed_block_x: f64,
    verified_target_blake3_hex: String,
    bit_for_bit_equal: bool,
}

#[derive(Debug, Serialize)]
struct Duel3SummaryReport {
    duel_id: &'static str,
    passed: bool,
    headline_nix_nar_bytes: u64,
    headline_nix_nar_zstd_bytes: u64,
    headline_mantle_wire_bytes: u64,
    headline_reduction_vs_nix_nar_x: f64,
    headline_reduction_vs_nix_nar_zstd_x: f64,
    tamper_rejection_verified: bool,
    elf32m_shift_patch: PayloadDuelMetrics,
    real_compiled_elf_patch: PayloadDuelMetrics,
}

fn unique_test_dir(tag: &str) -> PathBuf {
    let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mantle-duel3-fastcdc-{tag}-{}-{seq}", std::process::id()));
    fs::create_dir_all(&dir).expect("create duel 3 temp dir");
    dir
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

    // Realistic ELF64 little-endian x86_64 ET_DYN header (64 bytes).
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

    // Four PT_LOAD program headers (4 * 56 = 224 bytes) mimicking .interp/.text/.rodata/.data.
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

    // Minimal .shstrtab section names before dense machine-code body.
    out.extend_from_slice(b"\0.text\0.rodata\0.data\0.dynsym\0.shstrtab\0");

    // Deterministic high-entropy SplitMix64 machine-code body so zstd cannot trivially collapse zeros.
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

fn serialize_nix_nar_and_zstd(payload: &[u8]) -> (u64, u64, f64, f64) {
    let nar_t0 = Instant::now();
    let mut nar_buf = Vec::with_capacity(payload.len().saturating_add(256));
    let nar = nix_compat::nar::writer::open(&mut nar_buf).expect("open Nix NAR writer");
    let mut reader = BufReader::new(payload);
    nar.file(false, payload.len() as u64, &mut reader)
        .expect("serialize payload into canonical Nix NAR");
    let nar_serialize_ms = nar_t0.elapsed().as_secs_f64() * 1_000.0;

    let zstd_t0 = Instant::now();
    let compressed =
        zstd::stream::encode_all(nar_buf.as_slice(), ZSTD_CACHE_LEVEL).expect("compress Nix NAR with zstd");
    let nar_zstd_ms = zstd_t0.elapsed().as_secs_f64() * 1_000.0;

    (nar_buf.len() as u64, compressed.len() as u64, nar_serialize_ms, nar_zstd_ms)
}

fn fixed_block_wire_bytes(basis: &[u8], target: &[u8], block_size: usize) -> u64 {
    let mut basis_blocks: BTreeSet<[u8; 32]> = BTreeSet::new();
    for block in basis.chunks(block_size) {
        let _inserted = basis_blocks.insert(*blake3::hash(block).as_bytes());
    }
    let mut seen = basis_blocks;
    let mut wire = 0u64;
    for block in target.chunks(block_size) {
        let digest = *blake3::hash(block).as_bytes();
        if seen.insert(digest) {
            wire = wire.saturating_add(block.len() as u64);
        }
    }
    wire
}

fn format_blake3_hex(digest: [u8; 32]) -> String {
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

fn assert_no_temp_files(dir: &Path) {
    for entry in fs::read_dir(dir).expect("read test dir") {
        let entry = entry.expect("dir entry");
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        assert!(!name_str.starts_with(".fastcdc-sync-"), "leaked staging temp file detected: {name_str}");
    }
}

struct DuelPayloadSpec<'a> {
    label: &'a str,
    source_binary: &'a str,
    fastcdc_preset: &'a str,
    config: FastCdcConfig,
    basis_bytes: &'a [u8],
    patch_bytes: &'a [u8],
    insert_offset: usize,
    max_wire_budget: u64,
    export_file_name: &'a str,
}

fn assert_verified_witness_invariants(
    witness: &VerifiedFastCdcDelta,
    expected_config: FastCdcConfig,
    expected_target: &[u8],
    wire_served: u64,
) {
    assert_eq!(witness.config(), expected_config);
    assert_eq!(witness.total_bytes(), expected_target.len() as u64);
    assert_eq!(witness.target_payload_blake3(), *blake3::hash(expected_target).as_bytes());
    assert_eq!(witness.wire_transfer_bytes(), wire_served);
    assert_eq!(witness.basis_reused_bytes().saturating_add(witness.wire_transfer_bytes()), witness.total_bytes());
    assert_eq!(
        witness.basis_reused_chunks().saturating_add(witness.wire_chunks_transferred()),
        witness.chunk_count()
    );
    assert_eq!(witness.bandwidth_savings_bps().saturating_add(witness.wire_ratio_bps()), 10_000);
}

fn run_payload_duel(spec: &DuelPayloadSpec<'_>, work_dir: &Path, export_dir: Option<&Path>) -> PayloadDuelMetrics {
    let target_bytes = apply_mid_file_shift_patch(spec.basis_bytes, spec.insert_offset, spec.patch_bytes);
    let basis_path = work_dir.join(format!("{}-basis.elf", spec.label));
    let target_path = work_dir.join(format!("{}-target.elf", spec.label));
    let dest_path = work_dir.join(format!("{}-synced.elf", spec.label));

    fs::write(&basis_path, spec.basis_bytes).expect("write basis ELF");
    fs::write(&target_path, &target_bytes).expect("write target ELF");

    if let Some(dir) = export_dir {
        fs::create_dir_all(dir).expect("create duel export dir");
        fs::write(dir.join(spec.export_file_name), &target_bytes).expect("export target ELF for nix-store --dump");
    }

    // 1. Nix NAR + zstd baseline.
    let (nix_nar_bytes, nix_nar_zstd_bytes, nix_nar_serialize_ms, nix_nar_zstd_ms) =
        serialize_nix_nar_and_zstd(&target_bytes);

    // 2. Fixed-block baseline at identical average chunk size.
    let fixed_block_wire = fixed_block_wire_bytes(spec.basis_bytes, &target_bytes, spec.config.avg_size);
    let fixed_block_wire_pct = (fixed_block_wire as f64 * 100.0) / (target_bytes.len() as f64);

    // 3. Mantle L5 Gear-Hash FastCDC streaming indexing & pipelined delta sync.
    let idx_t0 = Instant::now();
    let target_index = index_file_fastcdc_streaming(&target_path, spec.config).expect("stream-index target ELF");
    let mantle_index_ms = idx_t0.elapsed().as_secs_f64() * 1_000.0;
    assert_eq!(target_index.recipe.total_bytes, target_bytes.len() as u64);

    let mut wire_source = FileWireChunkSource::open(&target_path).expect("open FileWireChunkSource");
    let sync_t0 = Instant::now();
    let outcome = sync_file_delta_streaming(
        &StreamingDeltaSyncRequest {
            basis_path: &basis_path,
            target_recipe: &target_index.recipe,
            destination_path: &dest_path,
            sync_config: StreamingSyncConfig {
                batch_chunks: 16,
                max_wire_bytes: spec.max_wire_budget,
                max_batch_buffer_bytes: 2 * 1024 * 1024,
            },
        },
        &mut wire_source,
    )
    .expect("Mantle L5 FastCDC streaming delta sync must succeed within budget");
    let sync_elapsed = sync_t0.elapsed();
    let mantle_sync_ms = sync_elapsed.as_secs_f64() * 1_000.0;

    assert_verified_witness_invariants(&outcome.witness, spec.config, &target_bytes, wire_source.wire_bytes_served());

    let reconstructed = fs::read(&dest_path).expect("read reconstructed target ELF");
    let bit_for_bit_equal = reconstructed == target_bytes;
    assert!(bit_for_bit_equal, "reconstructed ELF must match target bit-for-bit");
    assert_no_temp_files(work_dir);

    let wire_bytes = outcome.witness.wire_transfer_bytes();
    let denom = wire_bytes.max(1) as f64;
    let reduction_vs_nix_nar_x = (nix_nar_bytes as f64) / denom;
    let reduction_vs_nix_nar_zstd_x = (nix_nar_zstd_bytes as f64) / denom;
    let reduction_vs_fixed_block_x = (fixed_block_wire as f64) / denom;
    let throughput_mb_s =
        (outcome.witness.total_bytes() as f64 / (1024.0 * 1024.0)) / sync_elapsed.as_secs_f64().max(1e-9);

    PayloadDuelMetrics {
        label: spec.label.to_string(),
        source_binary: spec.source_binary.to_string(),
        fastcdc_preset: spec.fastcdc_preset.to_string(),
        fastcdc_min_bytes: spec.config.min_size,
        fastcdc_avg_bytes: spec.config.avg_size,
        fastcdc_max_bytes: spec.config.max_size,
        basis_bytes: spec.basis_bytes.len() as u64,
        patch_bytes: spec.patch_bytes.len() as u64,
        patch_insert_offset: spec.insert_offset as u64,
        target_bytes: outcome.witness.total_bytes(),
        nix_nar_bytes,
        nix_nar_zstd_bytes,
        nix_nar_zstd_level: ZSTD_CACHE_LEVEL,
        nix_nar_serialize_ms: round3(nix_nar_serialize_ms),
        nix_nar_zstd_ms: round3(nix_nar_zstd_ms),
        fixed_block_wire_bytes: fixed_block_wire,
        fixed_block_wire_pct: round3(fixed_block_wire_pct),
        mantle_wire_bytes: wire_bytes,
        mantle_basis_reused_bytes: outcome.witness.basis_reused_bytes(),
        mantle_total_chunks: outcome.witness.chunk_count(),
        mantle_reused_chunks: outcome.witness.basis_reused_chunks(),
        mantle_wire_chunks: outcome.witness.wire_chunks_transferred(),
        mantle_bandwidth_savings_bps: outcome.witness.bandwidth_savings_bps(),
        mantle_wire_ratio_bps: outcome.witness.wire_ratio_bps(),
        mantle_batches_executed: outcome.batches_executed,
        mantle_peak_batch_buffer_bytes: outcome.peak_batch_buffer_bytes,
        mantle_index_ms: round3(mantle_index_ms),
        mantle_sync_ms: round3(mantle_sync_ms),
        mantle_throughput_mb_s: round3(throughput_mb_s),
        reduction_vs_nix_nar_x: round3(reduction_vs_nix_nar_x),
        reduction_vs_nix_nar_zstd_x: round3(reduction_vs_nix_nar_zstd_x),
        reduction_vs_fixed_block_x: round3(reduction_vs_fixed_block_x),
        verified_target_blake3_hex: format_blake3_hex(outcome.witness.target_payload_blake3()),
        bit_for_bit_equal,
    }
}

struct OneBitWireTamperSource {
    inner: FileWireChunkSource,
    tampered: bool,
}

impl WireChunkBatchSource for OneBitWireTamperSource {
    fn fetch_chunk_batch(&mut self, requests: &[MissingChunkSpec]) -> Result<Vec<WireChunkFrame>, StreamingSyncError> {
        let mut frames = self.inner.fetch_chunk_batch(requests)?;
        if !self.tampered
            && let Some(first) = frames.first_mut()
            && let Some(byte) = first.payload.first_mut()
        {
            *byte ^= 0x01;
            self.tampered = true;
        }
        Ok(frames)
    }
}

fn verify_tamper_rejection_suite() {
    let dir = unique_test_dir("tamper");
    let basis_path = dir.join("basis.elf");
    let target_path = dir.join("target.elf");
    let dest_path = dir.join("dest.elf");

    let cfg = FastCdcConfig::DEFAULT_64K;
    let basis = build_realistic_elf64(512 * 1024, 0xBAD0_C0DE_0000_0001);
    let mut target = basis.clone();
    target[256 * 1024] ^= 0x5A;

    fs::write(&basis_path, &basis).expect("write tamper basis");
    fs::write(&target_path, &target).expect("write tamper target");

    let basis_index = index_file_fastcdc_streaming(&basis_path, cfg).expect("index tamper basis");
    let target_index = index_file_fastcdc_streaming(&target_path, cfg).expect("index tamper target");
    let basis_digests: BTreeSet<[u8; 32]> = basis_index.chunk_locations.keys().copied().collect();
    let plan = plan_missing_chunks(&target_index.recipe, &basis_digests);
    assert!(plan.wire_transfer_bytes > 0);

    // 1. 1-bit wire chunk tamper fails closed without creating destination or leaking temp files.
    let mut tampered_wire = OneBitWireTamperSource {
        inner: FileWireChunkSource::open(&target_path).expect("open wire source"),
        tampered: false,
    };
    let wire_err = sync_file_delta_streaming(
        &StreamingDeltaSyncRequest {
            basis_path: &basis_path,
            target_recipe: &target_index.recipe,
            destination_path: &dest_path,
            sync_config: StreamingSyncConfig::with_max_wire_bytes(target.len() as u64),
        },
        &mut tampered_wire,
    )
    .expect_err("1-bit wire chunk tamper must fail closed");
    assert!(matches!(
        wire_err,
        StreamingSyncError::Verify(FastCdcVerifyError::ChunkDigestMismatch {
            source: FastCdcChunkSource::Wire,
            ..
        })
    ));
    assert!(!dest_path.exists());
    assert_no_temp_files(&dir);

    // 2. 1-bit final whole-file BLAKE3 tamper fails closed.
    let mut bad_recipe = target_index.recipe.clone();
    bad_recipe.payload_blake3[0] ^= 0x01;
    let mut clean_wire = FileWireChunkSource::open(&target_path).expect("open clean wire source");
    let digest_err = sync_file_delta_streaming(
        &StreamingDeltaSyncRequest {
            basis_path: &basis_path,
            target_recipe: &bad_recipe,
            destination_path: &dest_path,
            sync_config: StreamingSyncConfig::with_max_wire_bytes(target.len() as u64),
        },
        &mut clean_wire,
    )
    .expect_err("1-bit final payload BLAKE3 tamper must fail closed");
    assert!(matches!(digest_err, StreamingSyncError::Verify(FastCdcVerifyError::TargetDigestMismatch { .. })));
    assert!(!dest_path.exists());
    assert_no_temp_files(&dir);

    // 3. Strict wire budget enforcement rejects over-budget plans before fetching any wire chunks.
    let sentinel = b"existing-good-generation";
    fs::write(&dest_path, sentinel).expect("write destination sentinel");
    let mut budget_wire = FileWireChunkSource::open(&target_path).expect("open budget wire source");
    let budget_err = sync_file_delta_streaming(
        &StreamingDeltaSyncRequest {
            basis_path: &basis_path,
            target_recipe: &target_index.recipe,
            destination_path: &dest_path,
            sync_config: StreamingSyncConfig::with_max_wire_bytes(plan.wire_transfer_bytes.saturating_sub(1)),
        },
        &mut budget_wire,
    )
    .expect_err("over-budget wire transfer must fail closed");
    assert!(matches!(budget_err, StreamingSyncError::WireBudgetExceeded { .. }));
    assert_eq!(budget_wire.batches_served(), 0);
    assert_eq!(fs::read(&dest_path).expect("read destination sentinel"), sentinel);
    assert_no_temp_files(&dir);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn duel_3_fastcdc_vs_nar_bandwidth_benchmark() {
    let dir = unique_test_dir("duel");
    let export_dir = std::env::var_os("MANTLE_DUEL_3_EXPORT_DIR").filter(|v| !v.is_empty()).map(PathBuf::from);

    // Payload A: 32 MiB realistic high-entropy ELF64 binary + 64 KiB mid-file shift patch.
    let elf32m_basis = build_realistic_elf64(THIRTY_TWO_MIB, 0xE1F6_4032_0000_0001);
    let elf32m_patch = build_high_entropy_patch(SIXTY_FOUR_KIB_SHIFT_PATCH, 0xFA57_CDC3_2000_0002);
    let elf32m_insert = THIRTY_TWO_MIB / 2 + 137;
    let elf32m_metrics = run_payload_duel(
        &DuelPayloadSpec {
            label: "elf32m_64kib_shift",
            source_binary: "synthetic-elf64-32mib",
            fastcdc_preset: "DEFAULT_64K",
            config: FastCdcConfig::DEFAULT_64K,
            basis_bytes: &elf32m_basis,
            patch_bytes: &elf32m_patch,
            insert_offset: elf32m_insert,
            max_wire_budget: (THIRTY_TWO_MIB as u64) / 50,
            export_file_name: "elf32m_target.bin",
        },
        &dir,
        export_dir.as_deref(),
    );

    // Assert strong >= 50x bandwidth win on 32 MiB + 64 KiB mid-file shift patch
    // (against both raw Nix NAR and zstd-compressed Nix NAR) while fixed-block suffers > 45% misses.
    assert!(
        elf32m_metrics.reduction_vs_nix_nar_x >= 50.0,
        "expected >= 50x bandwidth reduction vs Nix NAR on 32 MiB ELF64 shift patch, got {:.2}x (wire={} / nar={})",
        elf32m_metrics.reduction_vs_nix_nar_x,
        elf32m_metrics.mantle_wire_bytes,
        elf32m_metrics.nix_nar_bytes,
    );
    assert!(
        elf32m_metrics.reduction_vs_nix_nar_zstd_x >= 50.0,
        "expected >= 50x bandwidth reduction vs Nix NAR+zstd on 32 MiB ELF64 shift patch, got {:.2}x (wire={} / nar_zstd={})",
        elf32m_metrics.reduction_vs_nix_nar_zstd_x,
        elf32m_metrics.mantle_wire_bytes,
        elf32m_metrics.nix_nar_zstd_bytes,
    );
    assert!(
        elf32m_metrics.fixed_block_wire_pct > 45.0,
        "fixed-block 64 KiB chunking should suffer > 45% wire bytes on mid-file shift, got {:.2}%",
        elf32m_metrics.fixed_block_wire_pct,
    );
    assert!(
        elf32m_metrics.mantle_peak_batch_buffer_bytes <= 2 * 1024 * 1024 + FastCdcConfig::DEFAULT_64K.max_size,
        "peak batch buffer must remain strictly bounded well below 32 MiB, got {}",
        elf32m_metrics.mantle_peak_batch_buffer_bytes,
    );

    // Payload B: Real compiled ELF executable binary + 4 KiB mid-file shift patch.
    let real_elf_path = std::env::var_os("MANTLE_DUEL_3_REAL_ELF_PATH")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_exe().expect("resolve current_exe real compiled ELF binary"));
    let real_elf_basis = fs::read(&real_elf_path).expect("read real compiled ELF binary");
    assert!(
        real_elf_basis.len() >= 64 * 1024 && real_elf_basis.starts_with(&[0x7F, b'E', b'L', b'F']),
        "expected real ELF executable binary (>= 64 KiB) at {}",
        real_elf_path.display(),
    );
    let real_elf_patch = build_high_entropy_patch(FOUR_KIB_SHIFT_PATCH, 0x5EC0_F1C0_0000_0004);
    let real_elf_insert = real_elf_basis.len() / 2 + 73;
    let real_elf_source_label = real_elf_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "current_exe".to_string());
    let real_elf_metrics = run_payload_duel(
        &DuelPayloadSpec {
            label: "real_elf_4kib_shift",
            source_binary: &real_elf_source_label,
            fastcdc_preset: "DEFAULT_16K",
            config: FastCdcConfig::DEFAULT_16K,
            basis_bytes: &real_elf_basis,
            patch_bytes: &real_elf_patch,
            insert_offset: real_elf_insert,
            max_wire_budget: (real_elf_basis.len() as u64) / 10,
            export_file_name: "real_elf_target.bin",
        },
        &dir,
        export_dir.as_deref(),
    );

    assert!(
        real_elf_metrics.reduction_vs_nix_nar_x >= 10.0,
        "expected >= 10x bandwidth reduction vs Nix NAR on real compiled ELF binary, got {:.2}x",
        real_elf_metrics.reduction_vs_nix_nar_x,
    );
    assert!(
        real_elf_metrics.reduction_vs_nix_nar_zstd_x >= 5.0,
        "expected >= 5x bandwidth reduction vs Nix NAR+zstd on real compiled ELF binary, got {:.2}x",
        real_elf_metrics.reduction_vs_nix_nar_zstd_x,
    );

    verify_tamper_rejection_suite();

    let report = Duel3SummaryReport {
        duel_id: "duel_3_fastcdc_bandwidth",
        passed: true,
        headline_nix_nar_bytes: elf32m_metrics.nix_nar_bytes,
        headline_nix_nar_zstd_bytes: elf32m_metrics.nix_nar_zstd_bytes,
        headline_mantle_wire_bytes: elf32m_metrics.mantle_wire_bytes,
        headline_reduction_vs_nix_nar_x: elf32m_metrics.reduction_vs_nix_nar_x,
        headline_reduction_vs_nix_nar_zstd_x: elf32m_metrics.reduction_vs_nix_nar_zstd_x,
        tamper_rejection_verified: true,
        elf32m_shift_patch: elf32m_metrics,
        real_compiled_elf_patch: real_elf_metrics,
    };

    println!(
        "[duel-3] 32 MiB ELF64 + 64 KiB shift: Nix NAR={} B (zstd={} B) vs Mantle L5 FastCDC={} B ({:.2}x vs NAR, {:.2}x vs NAR+zstd, {:.1} MB/s)",
        report.elf32m_shift_patch.nix_nar_bytes,
        report.elf32m_shift_patch.nix_nar_zstd_bytes,
        report.elf32m_shift_patch.mantle_wire_bytes,
        report.elf32m_shift_patch.reduction_vs_nix_nar_x,
        report.elf32m_shift_patch.reduction_vs_nix_nar_zstd_x,
        report.elf32m_shift_patch.mantle_throughput_mb_s,
    );
    println!(
        "[duel-3] Real ELF ({}) + 4 KiB shift: Nix NAR={} B (zstd={} B) vs Mantle L5 FastCDC={} B ({:.2}x vs NAR, {:.2}x vs NAR+zstd, {:.1} MB/s)",
        report.real_compiled_elf_patch.source_binary,
        report.real_compiled_elf_patch.nix_nar_bytes,
        report.real_compiled_elf_patch.nix_nar_zstd_bytes,
        report.real_compiled_elf_patch.mantle_wire_bytes,
        report.real_compiled_elf_patch.reduction_vs_nix_nar_x,
        report.real_compiled_elf_patch.reduction_vs_nix_nar_zstd_x,
        report.real_compiled_elf_patch.mantle_throughput_mb_s,
    );
    let json_line = serde_json::to_string(&report).expect("serialize DUEL_3_JSON report");
    println!("DUEL_3_JSON:{json_line}");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn duel_3_fastcdc_verified_witness_rejects_tampering_fail_closed() {
    verify_tamper_rejection_suite();
}
