#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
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
use crunch_delta::WireChunkBatchSource;
use crunch_delta::WireChunkFrame;
use crunch_delta::index_file_fastcdc_streaming;
use crunch_delta::plan_missing_chunks;
use crunch_delta::sync_file_delta_streaming;

const SIXTEEN_MIB: usize = 16 * 1024 * 1024;
const SIXTY_FOUR_KIB_SHIFT_PATCH: usize = 64 * 1024 + 17;

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

fn unique_test_dir(tag: &str) -> PathBuf {
    let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("mantle-fastcdc-sync-{tag}-{}-{seq}", std::process::id()));
    fs::create_dir_all(&dir).expect("create integration test dir");
    dir
}

fn build_synthetic_elf64(size_bytes: usize, seed: u64) -> Vec<u8> {
    assert!(size_bytes >= 64);
    let mut out = Vec::with_capacity(size_bytes);
    // ELF64 little-endian x86_64 ET_DYN header prefix (64 bytes).
    let mut elf_hdr = [0u8; 64];
    elf_hdr[0..4].copy_from_slice(&[0x7F, b'E', b'L', b'F']);
    elf_hdr[4] = 2; // ELFCLASS64
    elf_hdr[5] = 1; // ELFDATA2LSB
    elf_hdr[6] = 1; // EV_CURRENT
    elf_hdr[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
    elf_hdr[18..20].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
    elf_hdr[20..24].copy_from_slice(&1u32.to_le_bytes()); // EV_CURRENT
    elf_hdr[52..54].copy_from_slice(&64u16.to_le_bytes()); // e_ehsize
    out.extend_from_slice(&elf_hdr);

    // Deterministic high-entropy ELF .text / .rodata / .data body.
    let mut state = seed;
    while out.len() < size_bytes {
        state = state.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
        out.extend_from_slice(&state.to_le_bytes());
    }
    out.truncate(size_bytes);
    out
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

fn assert_no_temp_files(dir: &Path) {
    for entry in fs::read_dir(dir).expect("read test dir") {
        let entry = entry.expect("dir entry");
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        assert!(!name_str.starts_with(".fastcdc-sync-"), "leaked staging temp file detected: {name_str}");
    }
}

struct WireBitFlipSource {
    inner: FileWireChunkSource,
    flipped: bool,
}

impl WireChunkBatchSource for WireBitFlipSource {
    fn fetch_chunk_batch(&mut self, requests: &[MissingChunkSpec]) -> Result<Vec<WireChunkFrame>, StreamingSyncError> {
        let mut frames = self.inner.fetch_chunk_batch(requests)?;
        if !self.flipped
            && let Some(first) = frames.first_mut()
            && let Some(byte) = first.payload.first_mut()
        {
            *byte ^= 0x01;
            self.flipped = true;
        }
        Ok(frames)
    }
}

struct BasisCorruptingWireSource {
    inner: FileWireChunkSource,
    basis_path: PathBuf,
    corrupt_offset: u64,
    corrupted: bool,
}

impl WireChunkBatchSource for BasisCorruptingWireSource {
    fn fetch_chunk_batch(&mut self, requests: &[MissingChunkSpec]) -> Result<Vec<WireChunkFrame>, StreamingSyncError> {
        if !self.corrupted {
            let mut file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&self.basis_path)
                .expect("open basis for fault injection");
            let mut byte = [0u8; 1];
            let _pos = file.seek(SeekFrom::Start(self.corrupt_offset)).expect("seek basis fault offset");
            file.read_exact(&mut byte).expect("read basis byte");
            byte[0] ^= 0x80;
            let _pos = file.seek(SeekFrom::Start(self.corrupt_offset)).expect("seek basis fault offset for write");
            file.write_all(&byte).expect("write corrupted basis byte");
            file.sync_data().expect("sync corrupted basis");
            self.corrupted = true;
        }
        self.inner.fetch_chunk_batch(requests)
    }
}

#[test]
fn elf_16mib_mid_file_64kib_shift_patch_transfers_under_5_percent_and_reconstructs_identically() {
    let dir = unique_test_dir("16mib-elf");
    let basis_path = dir.join("generation-v1.elf");
    let target_path = dir.join("generation-v2.elf");
    let dest_path = dir.join("generation-v2.synced.elf");

    let cfg = FastCdcConfig::DEFAULT_64K;
    let basis_bytes = build_synthetic_elf64(SIXTEEN_MIB, 0xE1F6_4001_0000_0001);
    let patch_bytes = build_synthetic_elf64(SIXTY_FOUR_KIB_SHIFT_PATCH, 0xFA57_CDC0_0000_0002);
    let insert_offset = SIXTEEN_MIB / 2 + 137;

    let mut target_bytes = Vec::with_capacity(basis_bytes.len() + patch_bytes.len());
    target_bytes.extend_from_slice(&basis_bytes[..insert_offset]);
    target_bytes.extend_from_slice(&patch_bytes);
    target_bytes.extend_from_slice(&basis_bytes[insert_offset..]);

    // Prove fixed-block 64 KiB chunking suffers ~50% misses under a mid-file shift insertion.
    let fixed_wire = fixed_block_wire_bytes(&basis_bytes, &target_bytes, cfg.avg_size);
    let fixed_wire_pct = (fixed_wire as f64 * 100.0) / (target_bytes.len() as f64);
    assert!(
        fixed_wire_pct > 45.0,
        "fixed-block 64 KiB chunking should suffer >45% wire bytes on mid-file shift patch, got {fixed_wire_pct:.2}%"
    );

    fs::write(&basis_path, &basis_bytes).expect("write 16 MiB basis ELF");
    fs::write(&target_path, &target_bytes).expect("write 16 MiB+64 KiB target ELF");

    let target_index = index_file_fastcdc_streaming(&target_path, cfg).expect("index target ELF");
    assert_eq!(target_index.recipe.total_bytes, target_bytes.len() as u64);

    let max_wire_budget = (target_bytes.len() as u64) / 20; // strict 5% budget
    let mut wire_source = FileWireChunkSource::open(&target_path).expect("open sender target file");

    let started = Instant::now();
    let outcome = sync_file_delta_streaming(
        &StreamingDeltaSyncRequest {
            basis_path: &basis_path,
            target_recipe: &target_index.recipe,
            destination_path: &dest_path,
            sync_config: StreamingSyncConfig {
                batch_chunks: 16,
                max_wire_bytes: max_wire_budget,
                max_batch_buffer_bytes: 2 * 1024 * 1024,
            },
        },
        &mut wire_source,
    )
    .expect("16 MiB shift-resistant FastCDC streaming sync must succeed within 5% budget");
    let elapsed = started.elapsed();

    let total_bytes = outcome.witness.total_bytes();
    let wire_bytes = outcome.witness.wire_transfer_bytes();
    let wire_pct = (wire_bytes as f64 * 100.0) / (total_bytes as f64);
    let bandwidth_win_x = (total_bytes as f64) / (wire_bytes.max(1) as f64);
    let throughput_mb_s = (total_bytes as f64 / (1024.0 * 1024.0)) / elapsed.as_secs_f64().max(1e-9);

    println!(
        "[l5-fastcdc-sync] 16 MiB ELF + 64 KiB shift patch: wire={wire_bytes}/{total_bytes} bytes ({wire_pct:.3}%, {bandwidth_win_x:.1}x bandwidth win vs fixed-64K {fixed_wire_pct:.2}%), chunks={} (reused={}, wire={}), batches={}, peak_batch_buf={} bytes, elapsed={:.2} ms, throughput={throughput_mb_s:.1} MB/s",
        outcome.witness.chunk_count(),
        outcome.witness.basis_reused_chunks(),
        outcome.witness.wire_chunks_transferred(),
        outcome.batches_executed,
        outcome.peak_batch_buffer_bytes,
        elapsed.as_secs_f64() * 1_000.0,
    );

    // Core Leap 5 assertions: < 5% wire bytes (>= 20x bandwidth win), exact witness & bit-for-bit
    // equality.
    assert!(
        wire_bytes * 20 < total_bytes,
        "expected < 5% wire bytes on 16 MiB + 64 KiB shift patch, got {wire_bytes}/{total_bytes} ({wire_pct:.3}%)"
    );
    assert!(outcome.witness.bandwidth_savings_bps() >= 9_500);
    assert!(outcome.witness.wire_ratio_bps() < 500);
    assert_eq!(wire_source.wire_bytes_served(), wire_bytes);
    assert_eq!(outcome.witness.target_payload_blake3(), *blake3::hash(&target_bytes).as_bytes());
    assert!(
        outcome.peak_batch_buffer_bytes <= 2 * 1024 * 1024 + cfg.max_size,
        "peak batch buffer must stay bounded well below 16 MiB file size, got {}",
        outcome.peak_batch_buffer_bytes
    );

    let reconstructed = fs::read(&dest_path).expect("read reconstructed destination ELF");
    assert_eq!(reconstructed.len(), target_bytes.len());
    assert_eq!(reconstructed, target_bytes, "reconstructed ELF must match target bit-for-bit");
    assert_no_temp_files(&dir);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn wire_chunk_1bit_tamper_fails_closed_without_partial_destination_file() {
    let dir = unique_test_dir("wire-tamper");
    let basis_path = dir.join("basis.elf");
    let target_path = dir.join("target.elf");
    let dest_path = dir.join("dest.elf");

    let cfg = FastCdcConfig::DEFAULT_64K;
    let basis = build_synthetic_elf64(1024 * 1024, 0xAA01_0000_0000_0001);
    let mut target = basis.clone();
    target[512 * 1024] ^= 0x3C;

    fs::write(&basis_path, &basis).expect("write basis");
    fs::write(&target_path, &target).expect("write target");

    let target_index = index_file_fastcdc_streaming(&target_path, cfg).expect("index target");
    let mut tampered_wire = WireBitFlipSource {
        inner: FileWireChunkSource::open(&target_path).expect("open wire source"),
        flipped: false,
    };

    let err = sync_file_delta_streaming(
        &StreamingDeltaSyncRequest {
            basis_path: &basis_path,
            target_recipe: &target_index.recipe,
            destination_path: &dest_path,
            sync_config: StreamingSyncConfig::with_max_wire_bytes(target.len() as u64),
        },
        &mut tampered_wire,
    )
    .expect_err("1-bit wire chunk tamper must fail closed");

    assert!(
        matches!(
            err,
            StreamingSyncError::Verify(FastCdcVerifyError::ChunkDigestMismatch {
                source: FastCdcChunkSource::Wire,
                ..
            })
        ),
        "expected wire ChunkDigestMismatch, got {err:?}"
    );
    assert!(!dest_path.exists(), "destination file must not exist after wire tamper failure");
    assert_no_temp_files(&dir);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn basis_chunk_1bit_tamper_fails_closed_without_partial_destination_file() {
    let dir = unique_test_dir("basis-tamper");
    let basis_path = dir.join("basis.elf");
    let target_path = dir.join("target.elf");
    let dest_path = dir.join("dest.elf");

    let cfg = FastCdcConfig::DEFAULT_64K;
    let basis = build_synthetic_elf64(2 * 1024 * 1024, 0xBB02_0000_0000_0002);
    let mut target = basis.clone();
    // Mutate chunk near the beginning so the first batch triggers a wire fetch,
    // which corrupts a basis chunk near the end of the file before it is read.
    target[128] ^= 0x55;

    fs::write(&basis_path, &basis).expect("write basis");
    fs::write(&target_path, &target).expect("write target");

    let target_index = index_file_fastcdc_streaming(&target_path, cfg).expect("index target");
    let corrupt_offset = (basis.len() - 64) as u64;
    let mut corrupting_source = BasisCorruptingWireSource {
        inner: FileWireChunkSource::open(&target_path).expect("open wire source"),
        basis_path: basis_path.clone(),
        corrupt_offset,
        corrupted: false,
    };

    let err = sync_file_delta_streaming(
        &StreamingDeltaSyncRequest {
            basis_path: &basis_path,
            target_recipe: &target_index.recipe,
            destination_path: &dest_path,
            sync_config: StreamingSyncConfig {
                batch_chunks: 4,
                max_wire_bytes: target.len() as u64,
                max_batch_buffer_bytes: 1024 * 1024,
            },
        },
        &mut corrupting_source,
    )
    .expect_err("1-bit basis chunk tamper must fail closed");

    assert!(
        matches!(
            err,
            StreamingSyncError::Verify(FastCdcVerifyError::ChunkDigestMismatch {
                source: FastCdcChunkSource::Basis,
                ..
            })
        ),
        "expected basis ChunkDigestMismatch, got {err:?}"
    );
    assert!(!dest_path.exists(), "destination file must not exist after basis tamper failure");
    assert_no_temp_files(&dir);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn final_digest_1bit_tamper_fails_closed_without_partial_destination_file() {
    let dir = unique_test_dir("final-digest-tamper");
    let basis_path = dir.join("basis.elf");
    let target_path = dir.join("target.elf");
    let dest_path = dir.join("dest.elf");

    let cfg = FastCdcConfig::DEFAULT_64K;
    let basis = build_synthetic_elf64(1024 * 1024, 0xCC03_0000_0000_0003);
    let mut target = basis.clone();
    target[256 * 1024] ^= 0x0F;

    fs::write(&basis_path, &basis).expect("write basis");
    fs::write(&target_path, &target).expect("write target");

    let mut target_index = index_file_fastcdc_streaming(&target_path, cfg).expect("index target");
    target_index.recipe.payload_blake3[31] ^= 0x01;

    let mut wire_source = FileWireChunkSource::open(&target_path).expect("open wire source");
    let err = sync_file_delta_streaming(
        &StreamingDeltaSyncRequest {
            basis_path: &basis_path,
            target_recipe: &target_index.recipe,
            destination_path: &dest_path,
            sync_config: StreamingSyncConfig::with_max_wire_bytes(target.len() as u64),
        },
        &mut wire_source,
    )
    .expect_err("1-bit final target BLAKE3 tamper must fail closed");

    assert!(
        matches!(err, StreamingSyncError::Verify(FastCdcVerifyError::TargetDigestMismatch { .. })),
        "expected TargetDigestMismatch, got {err:?}"
    );
    assert!(!dest_path.exists(), "destination file must not exist after final digest mismatch");
    assert_no_temp_files(&dir);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn wire_budget_exceeded_fails_closed_and_preserves_existing_destination() {
    let dir = unique_test_dir("wire-budget");
    let basis_path = dir.join("basis.elf");
    let target_path = dir.join("target.elf");
    let dest_path = dir.join("dest.elf");

    let cfg = FastCdcConfig::DEFAULT_64K;
    let basis = build_synthetic_elf64(1024 * 1024, 0xDD04_0000_0000_0004);
    let mut target = basis.clone();
    target[400 * 1024] ^= 0xFF;

    let sentinel = b"existing-generation-must-stay-intact";
    fs::write(&basis_path, &basis).expect("write basis");
    fs::write(&target_path, &target).expect("write target");
    fs::write(&dest_path, sentinel).expect("write destination sentinel");

    let basis_index = index_file_fastcdc_streaming(&basis_path, cfg).expect("index basis");
    let target_index = index_file_fastcdc_streaming(&target_path, cfg).expect("index target");
    let basis_digests: BTreeSet<[u8; 32]> = basis_index.chunk_locations.keys().copied().collect();
    let plan = plan_missing_chunks(&target_index.recipe, &basis_digests);
    assert!(plan.wire_transfer_bytes > 0);

    let mut wire_source = FileWireChunkSource::open(&target_path).expect("open wire source");
    let err = sync_file_delta_streaming(
        &StreamingDeltaSyncRequest {
            basis_path: &basis_path,
            target_recipe: &target_index.recipe,
            destination_path: &dest_path,
            sync_config: StreamingSyncConfig::with_max_wire_bytes(plan.wire_transfer_bytes.saturating_sub(1)),
        },
        &mut wire_source,
    )
    .expect_err("wire budget exceeded must fail closed");

    assert!(matches!(err, StreamingSyncError::WireBudgetExceeded { .. }));
    assert_eq!(wire_source.batches_served(), 0);
    assert_eq!(fs::read(&dest_path).expect("read sentinel"), sentinel);
    assert_no_temp_files(&dir);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn identical_2mib_payload_transfers_zero_wire_bytes() {
    let dir = unique_test_dir("identical-zero-wire");
    let basis_path = dir.join("basis.elf");
    let dest_path = dir.join("dest.elf");

    let cfg = FastCdcConfig::DEFAULT_64K;
    let payload = build_synthetic_elf64(2 * 1024 * 1024, 0xEE05_0000_0000_0005);
    fs::write(&basis_path, &payload).expect("write basis");

    let target_index = index_file_fastcdc_streaming(&basis_path, cfg).expect("index target");
    let mut wire_source = FileWireChunkSource::open(&basis_path).expect("open wire source");

    let outcome = sync_file_delta_streaming(
        &StreamingDeltaSyncRequest {
            basis_path: &basis_path,
            target_recipe: &target_index.recipe,
            destination_path: &dest_path,
            sync_config: StreamingSyncConfig::with_max_wire_bytes(0),
        },
        &mut wire_source,
    )
    .expect("identical payload sync must succeed with 0 wire budget");

    assert_eq!(outcome.witness.wire_transfer_bytes(), 0);
    assert_eq!(outcome.witness.wire_chunks_transferred(), 0);
    assert_eq!(outcome.witness.bandwidth_savings_bps(), 10_000);
    assert_eq!(outcome.witness.wire_ratio_bps(), 0);
    assert_eq!(wire_source.batches_served(), 0);
    assert_eq!(fs::read(&dest_path).expect("read dest"), payload);
    assert_no_temp_files(&dir);

    let _ = fs::remove_dir_all(&dir);
}
