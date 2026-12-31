use std::collections::BTreeMap;
use std::collections::BTreeSet;

use crunch_delta::ArtifactNode;
use crunch_delta::BaseRelativeBlobEntry;
use crunch_delta::BaseRelativeManifestV2;
use crunch_delta::BlobNode;
use crunch_delta::ClosureFixture;
use crunch_delta::ContentCatalog;
use crunch_delta::DeltaReceiverState;
use crunch_delta::InMemoryDeltaAuthority;
use crunch_delta::OutputFixture;
use crunch_delta::PlannedFallbackReason;
use crunch_delta::PlannedRangeKind;
use crunch_delta::StaticHttpBlobSource;
use crunch_delta::StaticHttpBlobStrategy;
use crunch_delta::StaticHttpFallbackSource;
use crunch_delta::StaticHttpFetchLimits;
use crunch_delta::ZSTD_PATCH_HEADER_BYTES;
use crunch_delta::ZstdPatchConfig;
use crunch_delta::ZstdPatchCoreError;
use crunch_delta::ZstdPatchDeltaHeader;
use crunch_delta::ZstdPatchError;
use crunch_delta::ZstdPatchLimits;
use crunch_delta::apply_static_http_blob_with_fallback;
use crunch_delta::blake3_digest;
use crunch_delta::decode_and_verify_zstd_patch_delta;
use crunch_delta::deserialize_base_relative_manifest_v2_json;
use crunch_delta::encode_standalone_zstd;
use crunch_delta::encode_zstd_patch_delta;
use crunch_delta::plan_static_http_fetch;
use crunch_delta::serialize_base_relative_manifest_v2_json;
use crunch_delta::zstd_patch::DeltaFallbackReason;
use nix_compat::store_path::StorePath;
use snix_castore::B3Digest;
use snix_castore::Node;
use snix_store::path_info::PathInfo;
use zstd::zstd_safe;
use zstd::zstd_safe::CCtx;
use zstd::zstd_safe::CParameter;

struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn fill_bytes(&mut self, buf: &mut [u8]) {
        let mut chunks = buf.chunks_exact_mut(8);
        for chunk in &mut chunks {
            chunk.copy_from_slice(&self.next_u64().to_le_bytes());
        }
        let rem = chunks.into_remainder();
        if !rem.is_empty() {
            let tail = self.next_u64().to_le_bytes();
            rem.copy_from_slice(&tail[..rem.len()]);
        }
    }
}

/// Build a synthetic ~1.5 MiB ELF-like binary with a realistic mix of header,
/// high-entropy `.text` machine code, `.rodata` string tables, and `.symtab`.
fn build_synthetic_elf_binary(size: usize, seed: u64) -> Vec<u8> {
    let mut rng = SplitMix64::new(seed);
    let mut data = vec![0_u8; size];

    // ELF64 magic + header preamble.
    data[0..4].copy_from_slice(b"\x7fELF");
    data[4] = 2; // 64-bit
    data[5] = 1; // little-endian
    data[6] = 1; // ELF version

    // High-entropy .text region (first 75% of file) so standalone zstd cannot
    // trivially crush it, modeling compiled x86_64 instructions.
    let text_end = (size * 3) / 4;
    rng.fill_bytes(&mut data[64..text_end]);

    // Periodic function prologues / call instructions inside .text.
    for offset in (64..text_end.saturating_sub(16)).step_by(256) {
        data[offset..offset + 4].copy_from_slice(&[0x55, 0x48, 0x89, 0xE5]);
        data[offset + 4..offset + 8].copy_from_slice(&[0x48, 0x83, 0xEC, 0x20]);
    }

    // .rodata + symbol-table-like structured records in remaining 25%.
    let mut cursor = text_end;
    let mut sym_idx = 0_u32;
    while cursor + 64 <= size {
        let label = format!("mantle::symbol_{sym_idx:06x}::dispatch_frame\0");
        let label_bytes = label.as_bytes();
        let copy_len = label_bytes.len().min(48);
        data[cursor..cursor + copy_len].copy_from_slice(&label_bytes[..copy_len]);
        let mut hash_tail = [0_u8; 16];
        rng.fill_bytes(&mut hash_tail);
        data[cursor + 48..cursor + 64].copy_from_slice(&hash_tail);
        cursor += 64;
        sym_idx += 1;
    }

    data
}

/// Produce a mutated rebuild of `base` with scattered in-place patches and a
/// small mid-binary insertion (simulating a patched function shifting offsets).
fn mutate_elf_rebuild(base: &[u8], seed: u64) -> Vec<u8> {
    let mut rng = SplitMix64::new(seed);
    let mut target = Vec::with_capacity(base.len() + 256);
    let insert_point = base.len() / 2;

    target.extend_from_slice(&base[..insert_point]);
    let mut inserted_fn = [0_u8; 192];
    rng.fill_bytes(&mut inserted_fn);
    target.extend_from_slice(&inserted_fn);
    target.extend_from_slice(&base[insert_point..]);

    // Apply 32 scattered 32-byte patches (relocations, build-id, bumped constants).
    for patch_idx in 0..32_usize {
        let pos = 128 + patch_idx * (target.len() / 36);
        if pos + 32 <= target.len() {
            rng.fill_bytes(&mut target[pos..pos + 32]);
        }
    }

    target
}

/// Build a ~1 MiB realistic text corpus (structured source + lockfile-like
/// manifests with varied tokens and hex hashes).
fn build_synthetic_text_corpus(target_bytes: usize, seed: u64) -> Vec<u8> {
    let mut rng = SplitMix64::new(seed);
    let mut out = String::with_capacity(target_bytes + 512);
    let mut idx = 0_u64;
    while out.len() < target_bytes {
        let h1 = rng.next_u64();
        let h2 = rng.next_u64();
        let h3 = rng.next_u64();
        out.push_str(&format!(
            "package \"onix-crate-{idx:05}\" version=\"1.{}.{}\" digest=\"{h1:016x}{h2:016x}{h3:016x}\" deps=[\"core-{}\",\"util-{}\"]\n",
            idx % 17,
            idx % 97,
            idx.saturating_sub(1) % 512,
            (idx + 7) % 512,
        ));
        idx += 1;
    }
    out.into_bytes()
}

/// Mutate a small number of lines scattered across the text corpus.
fn mutate_text_corpus(base: &[u8]) -> Vec<u8> {
    let text = String::from_utf8(base.to_vec()).expect("utf8 corpus");
    let mut lines: Vec<String> = text.lines().map(ToString::to_string).collect();
    let total_lines = lines.len();
    for step in (0..total_lines).step_by(total_lines / 20) {
        lines[step] = format!("{} # patched-revision-2", lines[step]);
    }
    lines.insert(
        total_lines / 3,
        "package \"onix-new-dep\" version=\"2.0.0\" digest=\"deadbeefcafebabe0123456789abcdef0123456789abcdef\""
            .to_string(),
    );
    let mut rebuilt = lines.join("\n");
    rebuilt.push('\n');
    rebuilt.into_bytes()
}

#[test]
fn round_trip_synthetic_elf_binary_achieves_strong_delta_compression() {
    let base = build_synthetic_elf_binary(1_536 * 1024, 0xE1F0_0001);
    let target = mutate_elf_rebuild(&base, 0xE1F0_0002);

    let config = ZstdPatchConfig::strict();
    let delta = encode_zstd_patch_delta(&base, &target, &config).expect("encode ELF patch delta");
    let standalone = encode_standalone_zstd(&target, config.compression_level).expect("encode standalone zstd");

    eprintln!(
        "[bench:elf] base={} target={} standalone_zstd={} patch_delta_wire={} (ratio_vs_target={:.3}%, ratio_vs_zstd={:.3}%)",
        base.len(),
        target.len(),
        standalone.len(),
        delta.wire_len(),
        (delta.wire_len() as f64 * 100.0) / target.len() as f64,
        (delta.wire_len() as f64 * 100.0) / standalone.len() as f64,
    );

    assert!(
        delta.wire_len() * 5 < target.len(),
        "expected delta ({}) * 5 < target ({})",
        delta.wire_len(),
        target.len()
    );
    assert!(
        delta.wire_len() < standalone.len(),
        "expected delta ({}) < standalone zstd ({})",
        delta.wire_len(),
        standalone.len()
    );
    assert_eq!(delta.standalone_zstd_bytes, Some(standalone.len()));

    let reconstructed = decode_and_verify_zstd_patch_delta(&base, &delta.wire_bytes, &ZstdPatchLimits::default())
        .expect("decode and verify ELF patch delta");
    assert_eq!(reconstructed, target);
}

#[test]
fn round_trip_large_text_corpus_achieves_strong_delta_compression() {
    let base = build_synthetic_text_corpus(1_024 * 1024, 0x7E47_0001);
    let target = mutate_text_corpus(&base);

    let config = ZstdPatchConfig::strict();
    let delta = encode_zstd_patch_delta(&base, &target, &config).expect("encode text patch delta");
    let standalone = encode_standalone_zstd(&target, config.compression_level).expect("encode standalone zstd");

    eprintln!(
        "[bench:text] base={} target={} standalone_zstd={} patch_delta_wire={} (ratio_vs_target={:.3}%, ratio_vs_zstd={:.3}%)",
        base.len(),
        target.len(),
        standalone.len(),
        delta.wire_len(),
        (delta.wire_len() as f64 * 100.0) / target.len() as f64,
        (delta.wire_len() as f64 * 100.0) / standalone.len() as f64,
    );

    assert!(
        delta.wire_len() * 5 < target.len(),
        "expected delta ({}) * 5 < target ({})",
        delta.wire_len(),
        target.len()
    );
    assert!(
        delta.wire_len() < standalone.len(),
        "expected delta ({}) < standalone zstd ({})",
        delta.wire_len(),
        standalone.len()
    );

    let reconstructed = decode_and_verify_zstd_patch_delta(&base, &delta.wire_bytes, &ZstdPatchLimits::default())
        .expect("decode and verify text patch delta");
    assert_eq!(reconstructed, target);
}

#[test]
fn round_trip_edge_sizes_empty_and_identical_blobs() {
    let cfg = ZstdPatchConfig::default();
    let limits = ZstdPatchLimits::default();

    // Identical 512 KiB blob.
    let base = build_synthetic_elf_binary(512 * 1024, 0xABCD);
    let identical_delta = encode_zstd_patch_delta(&base, &base, &cfg).expect("identical delta");
    eprintln!("[bench:identical-512k] base={} patch_delta_wire={}", base.len(), identical_delta.wire_len());
    assert!(
        identical_delta.wire_len() < 1_024,
        "expected identical 512 KiB delta wire_len ({}) < 1024",
        identical_delta.wire_len()
    );
    let decoded = decode_and_verify_zstd_patch_delta(&base, &identical_delta.wire_bytes, &limits).expect("decode");
    assert_eq!(decoded, base);

    // Non-empty base -> empty target.
    let to_empty = encode_zstd_patch_delta(&base[..4096], b"", &cfg).expect("to empty delta");
    let decoded_empty =
        decode_and_verify_zstd_patch_delta(&base[..4096], &to_empty.wire_bytes, &limits).expect("decode");
    assert!(decoded_empty.is_empty());

    // Empty base -> non-empty target.
    let from_empty = encode_zstd_patch_delta(b"", b"mantle-static-http-blob", &cfg).expect("from empty delta");
    let decoded_non_empty = decode_and_verify_zstd_patch_delta(b"", &from_empty.wire_bytes, &limits).expect("decode");
    assert_eq!(decoded_non_empty, b"mantle-static-http-blob");
}

#[test]
fn negative_security_invariants_fail_closed() {
    let base = build_synthetic_elf_binary(512 * 1024, 0x5EC0_0001);
    let target = mutate_elf_rebuild(&base, 0x5EC0_0002);
    let limits = ZstdPatchLimits::default();

    let delta = encode_zstd_patch_delta(&base, &target, &ZstdPatchConfig::default()).expect("encode delta");

    // 1. Wrong base digest (same length, single flipped byte).
    let mut wrong_base = base.clone();
    wrong_base[1024] ^= 0xFF;
    assert!(matches!(
        decode_and_verify_zstd_patch_delta(&wrong_base, &delta.wire_bytes, &limits),
        Err(ZstdPatchError::BaseDigestMismatch { .. })
    ));

    // 2. Wrong base length.
    assert!(matches!(
        decode_and_verify_zstd_patch_delta(&base[..base.len() - 1], &delta.wire_bytes, &limits),
        Err(ZstdPatchError::BaseSizeMismatch { .. })
    ));

    // 3. Flipped payload bit caught by mandatory BLAKE3 payload check.
    let mut flipped = delta.wire_bytes.clone();
    let mid_payload = ZSTD_PATCH_HEADER_BYTES + (delta.payload().len() / 2);
    flipped[mid_payload] ^= 0x01;
    assert!(matches!(
        decode_and_verify_zstd_patch_delta(&base, &flipped, &limits),
        Err(ZstdPatchError::Core(ZstdPatchCoreError::PayloadDigestMismatch { .. }))
    ));

    // 4. Truncated wire frame caught before touching zstd.
    let truncated_wire = &delta.wire_bytes[..delta.wire_bytes.len() - 7];
    assert!(matches!(
        decode_and_verify_zstd_patch_delta(&base, truncated_wire, &limits),
        Err(ZstdPatchError::Core(ZstdPatchCoreError::TruncatedDeltaBlob { .. }))
    ));

    // 5. Truncated zstd frame even with forged matching header payload_len & payload_blake3.
    let truncated_payload = &delta.payload()[..delta.payload().len() - 5];
    let mut forged_trunc_header = delta.header.clone();
    forged_trunc_header.payload_len = truncated_payload.len() as u64;
    forged_trunc_header.payload_blake3 = blake3_digest(truncated_payload);
    let mut forged_trunc_wire = forged_trunc_header.to_bytes().to_vec();
    forged_trunc_wire.extend_from_slice(truncated_payload);
    assert!(matches!(
        decode_and_verify_zstd_patch_delta(&base, &forged_trunc_wire, &limits),
        Err(ZstdPatchError::TruncatedZstdFrame | ZstdPatchError::ZstdDecompressFailed { .. })
    ));

    // 6. Trailing bytes appended after delta blob.
    let mut trailing = delta.wire_bytes.clone();
    trailing.extend_from_slice(b"extra");
    assert!(matches!(
        decode_and_verify_zstd_patch_delta(&base, &trailing, &limits),
        Err(ZstdPatchError::Core(ZstdPatchCoreError::TrailingDeltaBytes { .. }))
    ));

    // 7. Forged huge target_size decompression bomb (exceeds max_target_blob_bytes)
    // rejected immediately with zero output allocation.
    let mut bomb_header = delta.header.clone();
    bomb_header.target_size = 10 * 1024 * 1024 * 1024; // 10 GiB
    let mut bomb_wire = bomb_header.to_bytes().to_vec();
    bomb_wire.extend_from_slice(delta.payload());
    assert!(matches!(
        decode_and_verify_zstd_patch_delta(&base, &bomb_wire, &limits),
        Err(ZstdPatchError::Core(ZstdPatchCoreError::TargetSizeExceedsLimit { .. }))
    ));

    // 8. Forged target_size within limit but mismatched against actual zstd frame content size.
    let mut mismatched_size_header = delta.header.clone();
    mismatched_size_header.target_size = delta.header.target_size + 4096;
    let mut mismatched_size_wire = mismatched_size_header.to_bytes().to_vec();
    mismatched_size_wire.extend_from_slice(delta.payload());
    assert!(matches!(
        decode_and_verify_zstd_patch_delta(&base, &mismatched_size_wire, &limits),
        Err(ZstdPatchError::FrameSizeMismatch { .. })
    ));

    // 9. High-ratio real zstd decompression bomb (4 MiB zeros compressed to tiny payload)
    // rejected when decoded under tight max_target_blob_bytes = 64 KiB.
    let zero_bomb_target = vec![0_u8; 4 * 1024 * 1024];
    let zero_bomb_delta = encode_zstd_patch_delta(b"tiny-base", &zero_bomb_target, &ZstdPatchConfig::default())
        .expect("encode zero bomb");
    assert!(zero_bomb_delta.payload().len() < 1_024);
    let tight_limits = ZstdPatchLimits {
        max_target_blob_bytes: 64 * 1024,
        ..ZstdPatchLimits::default()
    };
    assert!(matches!(
        decode_and_verify_zstd_patch_delta(b"tiny-base", &zero_bomb_delta.wire_bytes, &tight_limits),
        Err(ZstdPatchError::Core(ZstdPatchCoreError::TargetSizeExceedsLimit { .. }))
    ));

    // 10. Zstd frame missing content size header rejected fail-closed.
    let mut cctx = CCtx::try_create().expect("cctx");
    cctx.set_parameter(CParameter::ContentSizeFlag(false)).expect("disable content size flag");
    cctx.ref_prefix(&base).expect("ref prefix");
    let mut no_size_payload = Vec::with_capacity(zstd_safe::compress_bound(target.len()));
    cctx.compress2(&mut no_size_payload, &target).expect("compress without content size");
    let no_size_header = ZstdPatchDeltaHeader::new(
        3,
        blake3_digest(&base),
        blake3_digest(&target),
        base.len() as u64,
        target.len() as u64,
        no_size_payload.len() as u64,
        blake3_digest(&no_size_payload),
    )
    .expect("header");
    let mut no_size_wire = no_size_header.to_bytes().to_vec();
    no_size_wire.extend_from_slice(&no_size_payload);
    assert!(matches!(
        decode_and_verify_zstd_patch_delta(&base, &no_size_wire, &limits),
        Err(ZstdPatchError::MissingFrameContentSize)
    ));

    // 11. Exceeding max_target_blob_bytes on encode fails closed.
    let tiny_encode_cfg = ZstdPatchConfig {
        limits: ZstdPatchLimits {
            max_target_blob_bytes: 1_024,
            ..ZstdPatchLimits::default()
        },
        ..ZstdPatchConfig::default()
    };
    assert!(matches!(
        encode_zstd_patch_delta(&base, &target, &tiny_encode_cfg),
        Err(ZstdPatchError::Core(ZstdPatchCoreError::TargetSizeExceedsLimit { .. }))
    ));

    // 12. Non-beneficial delta rejected when reject_non_beneficial is enabled.
    let mut rng = SplitMix64::new(0xBAD0_D1FF);
    let mut random_base = vec![0_u8; 64 * 1024];
    let mut random_target = vec![0_u8; 64 * 1024];
    rng.fill_bytes(&mut random_base);
    rng.fill_bytes(&mut random_target);
    assert!(matches!(
        encode_zstd_patch_delta(&random_base, &random_target, &ZstdPatchConfig::strict()),
        Err(ZstdPatchError::NonBeneficialDelta { .. })
    ));
}

#[test]
fn apply_static_http_blob_with_fallback_handles_tampering_and_missing_base() {
    let base = build_synthetic_elf_binary(512 * 1024, 0xFA11_0001);
    let target = mutate_elf_rebuild(&base, 0xFA11_0002);
    let base_digest = blake3_digest(&base);
    let target_digest = blake3_digest(&target);
    let limits = ZstdPatchLimits::default();

    let delta = encode_zstd_patch_delta(&base, &target, &ZstdPatchConfig::strict()).expect("encode delta");

    let entry = BaseRelativeBlobEntry {
        path: "bin/mantle-daemon".to_string(),
        base_digest: Some(base_digest),
        target_digest,
        target_size: target.len() as u64,
        strategy: StaticHttpBlobStrategy::ZstdPatchRange {
            pack_rel_path: "packs/delta-00.pack".to_string(),
            byte_offset: 4096,
            byte_len: delta.wire_len() as u64,
            delta_header: delta.header.clone(),
        },
        fallback: Some(StaticHttpFallbackSource::FullNar {
            nar_rel_path: "nar/mantle-daemon.nar".to_string(),
            nar_size: target.len() as u64,
        }),
    };

    // Happy path: local base present + valid delta -> ZstdPatch, zero fallback.
    let ok_outcome = apply_static_http_blob_with_fallback(
        &entry,
        &limits,
        |d| (d == base_digest).then(|| base.clone()),
        |_pack, _off, _len| Ok(delta.wire_bytes.clone()),
        |_entry, _reason| panic!("fallback must not be called on valid delta"),
    )
    .expect("patch apply should succeed");
    assert_eq!(ok_outcome.source, StaticHttpBlobSource::ZstdPatch);
    assert_eq!(ok_outcome.fallback_reason, None);
    assert_eq!(ok_outcome.bytes, target);

    // Tampered delta payload bit -> deterministic fallback with PayloadDigestMismatch.
    let mut tampered = delta.wire_bytes.clone();
    tampered[ZSTD_PATCH_HEADER_BYTES + 10] ^= 0x80;
    let tampered_outcome = apply_static_http_blob_with_fallback(
        &entry,
        &limits,
        |d| (d == base_digest).then(|| base.clone()),
        |_pack, _off, _len| Ok(tampered.clone()),
        |_entry, _reason| Ok((target.clone(), StaticHttpBlobSource::ChunkPackFallback)),
    )
    .expect("tampered delta should fall back cleanly");
    assert_eq!(tampered_outcome.source, StaticHttpBlobSource::ChunkPackFallback);
    assert_eq!(tampered_outcome.fallback_reason, Some(DeltaFallbackReason::PayloadDigestMismatch));
    assert_eq!(tampered_outcome.bytes, target);

    // Truncated HTTP range response -> deterministic fallback with TruncatedHttpRange.
    let truncated_outcome = apply_static_http_blob_with_fallback(
        &entry,
        &limits,
        |d| (d == base_digest).then(|| base.clone()),
        |_pack, _off, _len| Ok(delta.wire_bytes[..delta.wire_len() - 12].to_vec()),
        |_entry, _reason| Ok((target.clone(), StaticHttpBlobSource::FullNarFallback)),
    )
    .expect("truncated HTTP range should fall back cleanly");
    assert_eq!(truncated_outcome.source, StaticHttpBlobSource::FullNarFallback);
    assert_eq!(
        truncated_outcome.fallback_reason,
        Some(DeltaFallbackReason::TruncatedHttpRange {
            expected_bytes: delta.wire_len() as u64,
            actual_bytes: delta.wire_len() - 12,
        })
    );
    assert_eq!(truncated_outcome.bytes, target);

    // Missing local base -> deterministic fallback with MissingLocalBase without
    // even fetching the patch range.
    let missing_base_outcome = apply_static_http_blob_with_fallback(
        &entry,
        &limits,
        |_d| None,
        |_pack, _off, _len| panic!("patch range should not be fetched when base is missing"),
        |_entry, _reason| Ok((target.clone(), StaticHttpBlobSource::FullNarFallback)),
    )
    .expect("missing base should fall back cleanly");
    assert_eq!(missing_base_outcome.source, StaticHttpBlobSource::FullNarFallback);
    assert_eq!(
        missing_base_outcome.fallback_reason,
        Some(DeltaFallbackReason::MissingLocalBase {
            required_base_digest: base_digest,
        })
    );
    assert_eq!(missing_base_outcome.bytes, target);

    // Tampered fallback bytes themselves MUST fail closed (never return unverified bytes).
    let mut bad_fallback = target.clone();
    bad_fallback[0] ^= 0xFF;
    assert!(matches!(
        apply_static_http_blob_with_fallback(
            &entry,
            &limits,
            |_d| None,
            |_pack, _off, _len| unreachable!(),
            |_entry, _reason| Ok((bad_fallback.clone(), StaticHttpBlobSource::FullNarFallback)),
        ),
        Err(ZstdPatchError::FallbackTargetDigestMismatch { .. })
    ));
}

#[test]
fn base_relative_manifest_v2_range_coalescing_elision_json_and_e2e_pack_apply() {
    let base_a = build_synthetic_elf_binary(512 * 1024, 0x1001);
    let target_a = mutate_elf_rebuild(&base_a, 0x1002);
    let delta_a = encode_zstd_patch_delta(&base_a, &target_a, &ZstdPatchConfig::strict()).expect("delta A");

    let base_b = build_synthetic_text_corpus(512 * 1024, 0x2001);
    let target_b = mutate_text_corpus(&base_b);
    let delta_b = encode_zstd_patch_delta(&base_b, &target_b, &ZstdPatchConfig::strict()).expect("delta B");

    let base_c = build_synthetic_elf_binary(512 * 1024, 0x3001);
    let target_c = mutate_elf_rebuild(&base_c, 0x3002);
    let delta_c = encode_zstd_patch_delta(&base_c, &target_c, &ZstdPatchConfig::strict()).expect("delta C");

    let base_d = build_synthetic_text_corpus(256 * 1024, 0x4001);
    let target_d = mutate_text_corpus(&base_d);
    let delta_d = encode_zstd_patch_delta(&base_d, &target_d, &ZstdPatchConfig::strict()).expect("delta D");

    // Pack A and B close together (2 KiB gap -> should coalesce), and C far
    // away (128 KiB gap -> must split into a second HTTP Range request).
    let mut pack_bytes = Vec::new();
    let off_a = 0_u64;
    pack_bytes.extend_from_slice(&delta_a.wire_bytes);

    let gap_ab = 2_048_usize;
    pack_bytes.extend(std::iter::repeat_n(0xAA_u8, gap_ab));
    let off_b = pack_bytes.len() as u64;
    pack_bytes.extend_from_slice(&delta_b.wire_bytes);

    let gap_bc = 128 * 1024_usize;
    pack_bytes.extend(std::iter::repeat_n(0xBB_u8, gap_bc));
    let off_c = pack_bytes.len() as u64;
    pack_bytes.extend_from_slice(&delta_c.wire_bytes);

    let off_d = pack_bytes.len() as u64;
    pack_bytes.extend_from_slice(&delta_d.wire_bytes);

    let mut elided = BTreeSet::new();
    elided.insert("lib/libc.so.6".to_string());
    elided.insert("share/zoneinfo".to_string());
    elided.insert("include/stdlib.h".to_string());

    let already_local_blob = b"already-present-in-local-store".to_vec();
    let already_local_digest = blake3_digest(&already_local_blob);

    let manifest = BaseRelativeManifestV2::new(
        blake3_digest(b"base-manifest-v1"),
        blake3_digest(b"target-manifest-v2"),
        elided,
        vec![
            BaseRelativeBlobEntry {
                path: "bin/a".to_string(),
                base_digest: Some(delta_a.header.base_digest),
                target_digest: delta_a.header.target_digest,
                target_size: target_a.len() as u64,
                strategy: StaticHttpBlobStrategy::ZstdPatchRange {
                    pack_rel_path: "packs/closure-00.pack".to_string(),
                    byte_offset: off_a,
                    byte_len: delta_a.wire_len() as u64,
                    delta_header: delta_a.header.clone(),
                },
                fallback: Some(StaticHttpFallbackSource::FullNar {
                    nar_rel_path: "nar/a.nar".to_string(),
                    nar_size: target_a.len() as u64,
                }),
            },
            BaseRelativeBlobEntry {
                path: "etc/b.lock".to_string(),
                base_digest: Some(delta_b.header.base_digest),
                target_digest: delta_b.header.target_digest,
                target_size: target_b.len() as u64,
                strategy: StaticHttpBlobStrategy::ZstdPatchRange {
                    pack_rel_path: "packs/closure-00.pack".to_string(),
                    byte_offset: off_b,
                    byte_len: delta_b.wire_len() as u64,
                    delta_header: delta_b.header.clone(),
                },
                fallback: None,
            },
            BaseRelativeBlobEntry {
                path: "bin/c".to_string(),
                base_digest: Some(delta_c.header.base_digest),
                target_digest: delta_c.header.target_digest,
                target_size: target_c.len() as u64,
                strategy: StaticHttpBlobStrategy::ZstdPatchRange {
                    pack_rel_path: "packs/closure-00.pack".to_string(),
                    byte_offset: off_c,
                    byte_len: delta_c.wire_len() as u64,
                    delta_header: delta_c.header.clone(),
                },
                fallback: Some(StaticHttpFallbackSource::FullNar {
                    nar_rel_path: "nar/c.nar".to_string(),
                    nar_size: target_c.len() as u64,
                }),
            },
            BaseRelativeBlobEntry {
                path: "etc/d-missing-base.lock".to_string(),
                base_digest: Some(delta_d.header.base_digest),
                target_digest: delta_d.header.target_digest,
                target_size: target_d.len() as u64,
                strategy: StaticHttpBlobStrategy::ZstdPatchRange {
                    pack_rel_path: "packs/closure-00.pack".to_string(),
                    byte_offset: off_d,
                    byte_len: delta_d.wire_len() as u64,
                    delta_header: delta_d.header.clone(),
                },
                fallback: Some(StaticHttpFallbackSource::FullNar {
                    nar_rel_path: "nar/d.nar".to_string(),
                    nar_size: target_d.len() as u64,
                }),
            },
            BaseRelativeBlobEntry {
                path: "share/already-local".to_string(),
                base_digest: None,
                target_digest: already_local_digest,
                target_size: already_local_blob.len() as u64,
                strategy: StaticHttpBlobStrategy::FullNarFallback {
                    nar_rel_path: "nar/already-local.nar".to_string(),
                    nar_size: already_local_blob.len() as u64,
                },
                fallback: None,
            },
        ],
    );

    let limits = StaticHttpFetchLimits {
        max_coalesced_gap_bytes: 16 * 1024, // 16 KiB: bridges 2 KiB (A+B), splits 128 KiB (C)
        ..StaticHttpFetchLimits::default()
    };

    // JSON round-trip preserves exact manifest structure.
    let json = serialize_base_relative_manifest_v2_json(&manifest, &limits).expect("serialize manifest v2");
    let decoded_manifest = deserialize_base_relative_manifest_v2_json(&json, &limits).expect("deserialize manifest v2");
    assert_eq!(decoded_manifest, manifest);

    // Local store has base A, B, C, and target for already_local, but lacks base D.
    let mut local_have = BTreeSet::new();
    local_have.insert(delta_a.header.base_digest);
    local_have.insert(delta_b.header.base_digest);
    local_have.insert(delta_c.header.base_digest);
    local_have.insert(already_local_digest);

    let plan = plan_static_http_fetch(&decoded_manifest, &local_have, &limits).expect("plan static http fetch");

    // Expect 2 HTTP Range requests: [A + gap + B] coalesced, and [C] separate.
    assert_eq!(plan.http_ranges.len(), 2);
    assert_eq!(plan.http_ranges[0].slices.len(), 2);
    assert_eq!(plan.http_ranges[0].gap_overhead_bytes, gap_ab as u64);
    assert_eq!(plan.http_ranges[0].slices[0].kind, PlannedRangeKind::ZstdPatch);
    assert_eq!(plan.http_ranges[0].slices[1].kind, PlannedRangeKind::ZstdPatch);
    assert_eq!(plan.http_ranges[1].slices.len(), 1);
    assert_eq!(plan.http_ranges[1].byte_offset, off_c);
    assert_eq!(plan.http_ranges[1].byte_len, delta_c.wire_len() as u64);
    assert_eq!(
        plan.http_ranges[1].http_range_header_value(),
        format!("bytes={}-{}", off_c, off_c + delta_c.wire_len() as u64 - 1)
    );

    // Entry D lacks local base -> scheduled in full_nar_requests and expected_fallbacks.
    assert_eq!(plan.full_nar_requests.len(), 1);
    assert_eq!(plan.full_nar_requests[0].nar_rel_path, "nar/d.nar");
    assert!(plan.expected_fallbacks.iter().any(|fb| {
        fb.blob_path == "etc/d-missing-base.lock"
            && fb.reason
                == PlannedFallbackReason::MissingLocalBase {
                    required_base_digest: delta_d.header.base_digest,
                }
    }));

    // Accounting assertions.
    assert_eq!(plan.accounting.elided_blob_count, 3);
    assert_eq!(plan.accounting.local_target_hit_count, 1);
    assert_eq!(plan.accounting.patch_blob_count, 3);
    assert_eq!(plan.accounting.fallback_blob_count, 1);
    assert!(plan.accounting.saved_bytes() > 1_000_000);
    assert!(plan.accounting.wire_ratio_bps() < 2_500);

    // Execute every coalesced HTTP Range request against the in-memory pack and
    // reconstruct all patched blobs end-to-end.
    let mut local_bases: BTreeMap<[u8; 32], Vec<u8>> = BTreeMap::new();
    local_bases.insert(delta_a.header.base_digest, base_a);
    local_bases.insert(delta_b.header.base_digest, base_b);
    local_bases.insert(delta_c.header.base_digest, base_c);

    let mut fetched_slices: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    for req in &plan.http_ranges {
        let start = req.byte_offset as usize;
        let end = start + req.byte_len as usize;
        let http_body = &pack_bytes[start..end];
        for slice in &req.slices {
            let s_start = slice.relative_offset_in_range as usize;
            let s_end = s_start + slice.byte_len as usize;
            fetched_slices.insert(slice.blob_path.clone(), http_body[s_start..s_end].to_vec());
        }
    }

    let expected_targets: BTreeMap<&str, &[u8]> = BTreeMap::from([
        ("bin/a", target_a.as_slice()),
        ("etc/b.lock", target_b.as_slice()),
        ("bin/c", target_c.as_slice()),
    ]);

    for entry in &decoded_manifest.changed_blobs {
        if let Some(expected) = expected_targets.get(entry.path.as_str()) {
            let outcome = apply_static_http_blob_with_fallback(
                entry,
                &limits.patch_limits,
                |d| local_bases.get(&d).cloned(),
                |_pack, _off, _len| Ok(fetched_slices.get(&entry.path).expect("fetched slice").clone()),
                |_entry, _reason| panic!("unexpected fallback for {}", entry.path),
            )
            .expect("apply patched blob");
            assert_eq!(outcome.source, StaticHttpBlobSource::ZstdPatch);
            assert_eq!(outcome.bytes.as_slice(), *expected);
        }
    }

    // Verify max_coalesced_range_bytes forces splitting even when gap is small.
    let split_by_range_cap = StaticHttpFetchLimits {
        max_coalesced_gap_bytes: 16 * 1024,
        max_coalesced_range_bytes: delta_a.wire_len() as u64,
        ..StaticHttpFetchLimits::default()
    };
    let split_plan = plan_static_http_fetch(&decoded_manifest, &local_have, &split_by_range_cap).expect("split plan");
    assert_eq!(split_plan.http_ranges.len(), 3);
}

#[test]
fn end_to_end_substitution_wires_zstd_patch_hit_and_corrupt_delta_fallback() {
    let base_elf = build_synthetic_elf_binary(1_024 * 1024, 0x50B1_0001);
    let target_elf = mutate_elf_rebuild(&base_elf, 0x50B1_0002);
    let delta_elf = encode_zstd_patch_delta(&base_elf, &target_elf, &ZstdPatchConfig::strict()).expect("elf delta");

    let base_text = build_synthetic_text_corpus(512 * 1024, 0x50B2_0001);
    let target_text = mutate_text_corpus(&base_text);
    let delta_text = encode_zstd_patch_delta(&base_text, &target_text, &ZstdPatchConfig::strict()).expect("text delta");

    let mut pack_bytes = Vec::new();
    let off_elf = 0_u64;
    pack_bytes.extend_from_slice(&delta_elf.wire_bytes);
    let off_text = pack_bytes.len() as u64;
    pack_bytes.extend_from_slice(&delta_text.wire_bytes);

    let mut elided = BTreeSet::new();
    elided.insert("lib/libc.so.6".to_string());
    elided.insert("share/terminfo".to_string());

    let manifest = BaseRelativeManifestV2::new(
        blake3_digest(b"sub-base-manifest"),
        blake3_digest(b"sub-target-manifest"),
        elided,
        vec![
            BaseRelativeBlobEntry {
                path: "bin/mantle-elf".to_string(),
                base_digest: Some(delta_elf.header.base_digest),
                target_digest: delta_elf.header.target_digest,
                target_size: target_elf.len() as u64,
                strategy: StaticHttpBlobStrategy::ZstdPatchRange {
                    pack_rel_path: "packs/sub-00.pack".to_string(),
                    byte_offset: off_elf,
                    byte_len: delta_elf.wire_len() as u64,
                    delta_header: delta_elf.header.clone(),
                },
                fallback: Some(StaticHttpFallbackSource::FullNar {
                    nar_rel_path: "nar/mantle-elf.nar".to_string(),
                    nar_size: target_elf.len() as u64,
                }),
            },
            BaseRelativeBlobEntry {
                path: "etc/mantle.lock".to_string(),
                base_digest: Some(delta_text.header.base_digest),
                target_digest: delta_text.header.target_digest,
                target_size: target_text.len() as u64,
                strategy: StaticHttpBlobStrategy::ZstdPatchRange {
                    pack_rel_path: "packs/sub-00.pack".to_string(),
                    byte_offset: off_text,
                    byte_len: delta_text.wire_len() as u64,
                    delta_header: delta_text.header.clone(),
                },
                fallback: Some(StaticHttpFallbackSource::ChunkPackRange {
                    pack_rel_path: "packs/chunks-00.pack".to_string(),
                    byte_offset: 0,
                    byte_len: target_text.len() as u64,
                }),
            },
        ],
    );

    let mut catalog = ContentCatalog::default();
    catalog.insert_blob_by_raw_digest(delta_elf.header.target_digest, target_elf.clone());
    let mid = target_text.len() / 2;
    catalog.insert_chunks_by_raw_digest(delta_text.header.target_digest, vec![
        target_text[..mid].to_vec(),
        target_text[mid..].to_vec(),
    ]);

    let root_node = ArtifactNode::Blob(BlobNode {
        digest: B3Digest::from(&delta_elf.header.target_digest),
        size_bytes: target_elf.len() as u64,
        chunks: Vec::new(),
    });
    let store_path = StorePath::from_name_and_digest_fixed("mantle-sub", [0x11u8; 20]).expect("store path");
    let path_info = PathInfo {
        store_path,
        node: Node::File {
            digest: B3Digest::from(&delta_elf.header.target_digest),
            size: target_elf.len() as u64,
            executable: true,
        },
        references: Vec::new(),
        nar_size: target_elf.len() as u64,
        nar_sha256: [0x22u8; 32],
        signatures: Vec::new(),
        deriver: None,
        ca: None,
    };

    let authority = InMemoryDeltaAuthority {
        authority_prefix: "/cache.mantle.test".to_string(),
        support_delta: true,
        sender: ClosureFixture {
            store_prefix: "/nix/store".to_string(),
            outputs: vec![OutputFixture {
                output_id: "out".to_string(),
                root: root_node,
            }],
        },
        catalog,
        output_name: "out".to_string(),
        delta_path_info: path_info.clone(),
        full_artifact_path_info: path_info,
    };

    let caps = authority.capabilities().expect("delta capabilities advertised");
    assert!(caps.zstd_patch_v1());
    assert_eq!(caps.endpoints.zstd_patch_manifest_path(), "/cache.mantle.test/delta/manifest.v2");

    // 1) Clean zstd_patch hit: wire_bytes << raw_bytes, zero fallbacks.
    let mut clean_receiver = DeltaReceiverState::default();
    clean_receiver.retained.retain_blob_by_raw_digest(delta_elf.header.base_digest, base_elf.clone());
    clean_receiver.retained.retain_blob_by_raw_digest(delta_text.header.base_digest, base_text.clone());

    let limits = StaticHttpFetchLimits::default();
    let clean_outcome = authority
        .substitute_zstd_patch_manifest(&manifest, &mut clean_receiver, &limits, |_pack, off, len| {
            Ok(pack_bytes[off as usize..(off + len) as usize].to_vec())
        })
        .expect("clean zstd_patch substitution should succeed");

    assert_eq!(clean_outcome.patch_hits, 2);
    assert_eq!(clean_outcome.elided_count, 2);
    assert_eq!(clean_outcome.fallback_count, 0);
    assert!(clean_outcome.fallback_reasons.is_empty());
    assert_eq!(clean_outcome.raw_bytes, (target_elf.len() + target_text.len()) as u64);
    assert!(
        clean_outcome.wire_bytes * 5 < clean_outcome.raw_bytes,
        "expected wire_bytes ({}) * 5 < raw_bytes ({})",
        clean_outcome.wire_bytes,
        clean_outcome.raw_bytes
    );
    assert!(clean_outcome.saved_bytes() > 1_000_000);
    assert_eq!(clean_outcome.reconstructed_blobs.get("bin/mantle-elf"), Some(&target_elf));
    assert_eq!(clean_outcome.reconstructed_blobs.get("etc/mantle.lock"), Some(&target_text));
    assert_eq!(
        clean_receiver.retained.load_blob_by_raw_digest(delta_elf.header.target_digest),
        Some(target_elf.clone())
    );
    assert_eq!(
        clean_receiver.retained.load_blob_by_raw_digest(delta_text.header.target_digest),
        Some(target_text.clone())
    );

    // 2) Corrupt delta injected into the HTTP pack -> deterministic fail-closed fallback to NAR (for
    //    bin/mantle-elf) and chunk-pack (for etc/mantle.lock).
    let mut corrupt_pack = pack_bytes.clone();
    corrupt_pack[off_elf as usize + ZSTD_PATCH_HEADER_BYTES + 16] ^= 0xFF;
    corrupt_pack[off_text as usize + ZSTD_PATCH_HEADER_BYTES + 8] ^= 0xFF;

    let mut fallback_receiver = DeltaReceiverState::default();
    fallback_receiver.retained.retain_blob_by_raw_digest(delta_elf.header.base_digest, base_elf);
    fallback_receiver.retained.retain_blob_by_raw_digest(delta_text.header.base_digest, base_text);

    let fallback_outcome = authority
        .substitute_zstd_patch_manifest(&manifest, &mut fallback_receiver, &limits, |_pack, off, len| {
            Ok(corrupt_pack[off as usize..(off + len) as usize].to_vec())
        })
        .expect("corrupt deltas must fall back cleanly to NAR/chunk substitution");

    assert_eq!(fallback_outcome.patch_hits, 0);
    assert_eq!(fallback_outcome.elided_count, 2);
    assert_eq!(fallback_outcome.fallback_count, 2);
    assert_eq!(fallback_outcome.fallback_reasons.len(), 2);
    assert_eq!(
        fallback_outcome.fallback_reasons[0],
        ("bin/mantle-elf".to_string(), DeltaFallbackReason::PayloadDigestMismatch)
    );
    assert_eq!(
        fallback_outcome.fallback_reasons[1],
        ("etc/mantle.lock".to_string(), DeltaFallbackReason::PayloadDigestMismatch)
    );
    assert_eq!(fallback_outcome.reconstructed_blobs.get("bin/mantle-elf"), Some(&target_elf));
    assert_eq!(fallback_outcome.reconstructed_blobs.get("etc/mantle.lock"), Some(&target_text));
    assert_eq!(fallback_receiver.retained.load_blob_by_raw_digest(delta_elf.header.target_digest), Some(target_elf));
    assert_eq!(
        fallback_receiver.retained.load_blob_by_raw_digest(delta_text.header.target_digest),
        Some(target_text)
    );
}
