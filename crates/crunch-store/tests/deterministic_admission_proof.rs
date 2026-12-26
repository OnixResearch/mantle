#![forbid(unsafe_code)]

use std::error::Error;
use std::fs;
use std::path::Path;

use crunch_store::MANTLE_STORE_PREFIX;
use crunch_store::MANTLE_STORE_ROOT;
use crunch_store::StoreBackend;
use crunch_store::StoreConfig;
use crunch_store::StoreHandle;
use crunch_store::deterministic_admission::DeterministicAdmissionError;
use crunch_store::deterministic_admission::scrub_and_seal_binary_artifact;
use crunch_store::deterministic_admission::seal_verified_canonical_tree;
use crunch_store::deterministic_admission::seal_verified_pure_artifact;
use crunch_store::is_canonical_store_path;
use mantle_build_contract::binary_purity::BinaryFormat;
use mantle_build_contract::binary_purity::BinaryPurityError;
use mantle_build_contract::binary_purity::scrub_and_verify_binary;
use mantle_platform::canonical_tree::CanonicalTreeError;
use mantle_platform::canonical_tree::CanonicalTreeOptions;
use mantle_platform::canonical_tree::RawEntryContent;
use mantle_platform::canonical_tree::RawTreeEntry;
use mantle_platform::canonical_tree::RawTreeMetadata;
use mantle_platform::canonical_tree::admit_canonical_tree;
use serde::Serialize;

const HOST_LEAK_PAYLOADS: [&str; 5] = [
    "/home/alice/project/src/main.rs",
    "/Users/bob/mantle/src/lib.rs",
    r"C:\Users\carol\build\target\release\app.exe",
    "/Library/Developer/Xcode/DerivedData/Mantle/Build",
    "/var/folders/xx/9k8z_tmp/build.o",
];

#[derive(Debug, Serialize)]
struct SealedFormatTelemetry {
    format: &'static str,
    store_path: String,
    artifact_blake3: String,
    nar_sha256: String,
    nar_size: u64,
    scrub_actions_a: usize,
    scrub_actions_b: usize,
    store_paths_bit_identical: bool,
    digests_bit_identical: bool,
    persisted_bytes_bit_identical: bool,
    dedup_already_present: bool,
    host_leaks_tested: usize,
    host_leaks_rejected: usize,
}

#[derive(Debug, Serialize)]
struct Duel13Telemetry {
    verified_binary_formats: usize,
    total_binary_formats: usize,
    all_formats_store_paths_identical: bool,
    all_formats_digests_identical: bool,
    canonical_tree_store_paths_identical: bool,
    canonical_tree_store_path: String,
    canonical_tree_sha256: String,
    impure_artifacts_tested: usize,
    impure_artifacts_rejected: usize,
    impure_store_pathinfos_after_rejection: usize,
    impure_store_blobs_after_rejection: usize,
    hazardous_trees_tested: usize,
    hazardous_trees_rejected: usize,
    hazardous_tree_store_pathinfos_after_rejection: usize,
    hazardous_tree_store_blobs_after_rejection: usize,
    formats: Vec<SealedFormatTelemetry>,
}

fn push_u16_le(buf: &mut Vec<u8>, value: u16) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn push_u32_le(buf: &mut Vec<u8>, value: u32) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn push_u64_le(buf: &mut Vec<u8>, value: u64) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn push_leb128_u32(buf: &mut Vec<u8>, mut value: u32) {
    loop {
        let mut byte = (value & 0x7F) as u8;
        value >>= 7;
        if value != 0 {
            byte |= 0x80;
        }
        buf.push(byte);
        if value == 0 {
            break;
        }
    }
}

fn build_elf64_fixture(build_id: &[u8; 20], rodata: &[u8]) -> Vec<u8> {
    let ehdr_size = 64usize;
    let phdr_size = 56usize;
    let shdr_size = 64usize;
    let note_offset = ehdr_size + phdr_size;
    let note_size = 36usize;
    let rodata_offset = note_offset + note_size;
    let rodata_padded_len = (rodata.len() + 7) & !7usize;
    let shoff = rodata_offset + rodata_padded_len;

    let mut out = Vec::with_capacity(shoff + 2 * shdr_size);
    out.extend_from_slice(b"\x7fELF");
    out.push(2);
    out.push(1);
    out.push(1);
    out.push(0);
    out.extend_from_slice(&[0u8; 8]);

    push_u16_le(&mut out, 3);
    push_u16_le(&mut out, 62);
    push_u32_le(&mut out, 1);
    push_u64_le(&mut out, 0x1000);
    push_u64_le(&mut out, ehdr_size as u64);
    push_u64_le(&mut out, shoff as u64);
    push_u32_le(&mut out, 0);
    push_u16_le(&mut out, ehdr_size as u16);
    push_u16_le(&mut out, phdr_size as u16);
    push_u16_le(&mut out, 1);
    push_u16_le(&mut out, shdr_size as u16);
    push_u16_le(&mut out, 2);
    push_u16_le(&mut out, 0);

    // PT_NOTE Program Header
    push_u32_le(&mut out, 4);
    push_u32_le(&mut out, 4);
    push_u64_le(&mut out, note_offset as u64);
    push_u64_le(&mut out, 0x40_0000 + note_offset as u64);
    push_u64_le(&mut out, 0x40_0000 + note_offset as u64);
    push_u64_le(&mut out, note_size as u64);
    push_u64_le(&mut out, note_size as u64);
    push_u64_le(&mut out, 4);

    // NT_GNU_BUILD_ID Note
    push_u32_le(&mut out, 4);
    push_u32_le(&mut out, 20);
    push_u32_le(&mut out, 3);
    out.extend_from_slice(b"GNU\0");
    out.extend_from_slice(build_id);

    out.extend_from_slice(rodata);
    while out.len() < shoff {
        out.push(0);
    }

    // SHT_NULL
    out.extend_from_slice(&[0u8; 64]);

    // SHT_NOTE
    push_u32_le(&mut out, 0);
    push_u32_le(&mut out, 7);
    push_u64_le(&mut out, 2);
    push_u64_le(&mut out, 0x40_0000 + note_offset as u64);
    push_u64_le(&mut out, note_offset as u64);
    push_u64_le(&mut out, note_size as u64);
    push_u32_le(&mut out, 0);
    push_u32_le(&mut out, 0);
    push_u64_le(&mut out, 4);
    push_u64_le(&mut out, 0);

    out
}

fn build_macho64_fixture(uuid: &[u8; 16], payload: &[u8]) -> Vec<u8> {
    let lc_segment_64_size = 72u32;
    let lc_uuid_size = 24u32;
    let sizeofcmds = lc_segment_64_size + lc_uuid_size;

    let mut out = Vec::with_capacity(32 + sizeofcmds as usize + payload.len());
    out.extend_from_slice(&0xFEED_FACFu32.to_le_bytes());
    push_u32_le(&mut out, 0x0100_000C);
    push_u32_le(&mut out, 0);
    push_u32_le(&mut out, 2);
    push_u32_le(&mut out, 2);
    push_u32_le(&mut out, sizeofcmds);
    push_u32_le(&mut out, 0x0020_0085);
    push_u32_le(&mut out, 0);

    push_u32_le(&mut out, 0x19);
    push_u32_le(&mut out, lc_segment_64_size);
    let mut segname = [0u8; 16];
    if let Some(dst) = segname.get_mut(0..6) {
        dst.copy_from_slice(b"__TEXT");
    }
    out.extend_from_slice(&segname);
    push_u64_le(&mut out, 0x1_0000_0000);
    push_u64_le(&mut out, 0x4000);
    push_u64_le(&mut out, 0);
    push_u64_le(&mut out, (32 + sizeofcmds as usize + payload.len()) as u64);
    push_u32_le(&mut out, 5);
    push_u32_le(&mut out, 5);
    push_u32_le(&mut out, 0);
    push_u32_le(&mut out, 0);

    push_u32_le(&mut out, 0x1B);
    push_u32_le(&mut out, lc_uuid_size);
    out.extend_from_slice(uuid);

    out.extend_from_slice(payload);
    out
}

fn build_pe64_fixture(timestamp: u32, checksum: u32, payload: &[u8]) -> Vec<u8> {
    let e_lfanew: usize = 0x80;
    let opt_size: u16 = 240;

    let mut out = vec![0u8; e_lfanew];
    if let Some(mz) = out.get_mut(0..2) {
        mz.copy_from_slice(b"MZ");
    }
    if let Some(lfa) = out.get_mut(0x3C..0x40) {
        lfa.copy_from_slice(&(e_lfanew as u32).to_le_bytes());
    }

    out.extend_from_slice(b"PE\0\0");
    push_u16_le(&mut out, 0x8664);
    push_u16_le(&mut out, 1);
    push_u32_le(&mut out, timestamp);
    push_u32_le(&mut out, 0);
    push_u32_le(&mut out, 0);
    push_u16_le(&mut out, opt_size);
    push_u16_le(&mut out, 0x0022);

    let opt_start = out.len();
    out.resize(opt_start + usize::from(opt_size), 0u8);
    if let Some(magic_slot) = out.get_mut(opt_start..opt_start + 2) {
        magic_slot.copy_from_slice(&0x020Bu16.to_le_bytes());
    }
    if let Some(cs_slot) = out.get_mut(opt_start + 64..opt_start + 68) {
        cs_slot.copy_from_slice(&checksum.to_le_bytes());
    }

    let mut sec = [0u8; 40];
    if let Some(name) = sec.get_mut(0..5) {
        name.copy_from_slice(b".text");
    }
    if let Some(vsize) = sec.get_mut(8..12) {
        vsize.copy_from_slice(&(payload.len() as u32).to_le_bytes());
    }
    if let Some(raw_size) = sec.get_mut(16..20) {
        raw_size.copy_from_slice(&(payload.len() as u32).to_le_bytes());
    }
    let raw_ptr = (out.len() + 40) as u32;
    if let Some(ptr) = sec.get_mut(20..24) {
        ptr.copy_from_slice(&raw_ptr.to_le_bytes());
    }
    out.extend_from_slice(&sec);
    out.extend_from_slice(payload);
    out
}

fn push_ar_padded(buf: &mut Vec<u8>, text: &str, width: usize) {
    let bytes = text.as_bytes();
    let take = bytes.len().min(width);
    if let Some(slice) = bytes.get(0..take) {
        buf.extend_from_slice(slice);
    }
    for _ in take..width {
        buf.push(b' ');
    }
}

fn build_ar_rlib_fixture(mtime: u64, uid: u32, gid: u32, mode: &str, extra_payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"!<arch>\n");

    let members: [(&str, &[u8]); 2] = [("lib.rmeta/", b"MANTLE_RMETA_V1_ODD"), ("crate_unit.o/", extra_payload)];

    for (name, data) in members {
        push_ar_padded(&mut out, name, 16);
        push_ar_padded(&mut out, &mtime.to_string(), 12);
        push_ar_padded(&mut out, &uid.to_string(), 6);
        push_ar_padded(&mut out, &gid.to_string(), 6);
        push_ar_padded(&mut out, mode, 8);
        push_ar_padded(&mut out, &data.len().to_string(), 10);
        out.extend_from_slice(b"`\n");
        out.extend_from_slice(data);
        if data.len() % 2 == 1 {
            out.push(b'\n');
        }
    }
    out
}

fn build_wasm_fixture(build_id: &[u8; 16], producers_payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"\0asm\x01\x00\x00\x00");

    out.push(1);
    let type_sec = [0x01u8, 0x60, 0x00, 0x00];
    push_leb128_u32(&mut out, type_sec.len() as u32);
    out.extend_from_slice(&type_sec);

    out.push(3);
    let func_sec = [0x01u8, 0x00];
    push_leb128_u32(&mut out, func_sec.len() as u32);
    out.extend_from_slice(&func_sec);

    out.push(10);
    let code_sec = [0x01u8, 0x03, 0x00, 0x01, 0x0B];
    push_leb128_u32(&mut out, code_sec.len() as u32);
    out.extend_from_slice(&code_sec);

    let mut build_id_sec = Vec::new();
    let bid_name = b"build_id";
    push_leb128_u32(&mut build_id_sec, bid_name.len() as u32);
    build_id_sec.extend_from_slice(bid_name);
    build_id_sec.extend_from_slice(build_id);
    out.push(0);
    push_leb128_u32(&mut out, build_id_sec.len() as u32);
    out.extend_from_slice(&build_id_sec);

    let mut prod_sec = Vec::new();
    let prod_name = b"producers";
    push_leb128_u32(&mut prod_sec, prod_name.len() as u32);
    prod_sec.extend_from_slice(prod_name);
    prod_sec.extend_from_slice(producers_payload);
    out.push(0);
    push_leb128_u32(&mut out, prod_sec.len() as u32);
    out.extend_from_slice(&prod_sec);

    out
}

fn count_files_recursive(dir: &Path) -> Result<usize, std::io::Error> {
    if !dir.exists() {
        return Ok(0);
    }
    let mut total = 0usize;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let meta = fs::symlink_metadata(entry.path())?;
        if meta.is_dir() {
            total += count_files_recursive(&entry.path())?;
        } else {
            total += 1;
        }
    }
    Ok(total)
}

async fn open_mantle_store(root: &Path) -> Result<StoreHandle, Box<dyn Error + Send + Sync>> {
    let state_dir = root.join("state");
    let output_dir = root.join("store");
    fs::create_dir_all(&state_dir)?;
    fs::create_dir_all(&output_dir)?;
    let config = StoreConfig::new(StoreBackend::Snix, state_dir, output_dir, MANTLE_STORE_ROOT.to_string());
    Ok(StoreHandle::open(config).await?)
}

fn build_poisoned_artifact(format: BinaryFormat, leak_payload: &str) -> Vec<u8> {
    match format {
        BinaryFormat::Elf64 => build_elf64_fixture(&[0x11; 20], leak_payload.as_bytes()),
        BinaryFormat::MachO64 => build_macho64_fixture(&[0xAA; 16], leak_payload.as_bytes()),
        BinaryFormat::PeCoff => build_pe64_fixture(0x6710_1111, 0xDEAD_0001, leak_payload.as_bytes()),
        BinaryFormat::ArArchive => build_ar_rlib_fixture(1_730_000_111, 1000, 1000, "100755", leak_payload.as_bytes()),
        BinaryFormat::Wasm => build_wasm_fixture(&[0x22; 16], leak_payload.as_bytes()),
    }
}

struct FormatPair {
    label: &'static str,
    store_name: &'static str,
    expected_format: BinaryFormat,
    raw_a: Vec<u8>,
    raw_b: Vec<u8>,
}

#[tokio::test]
async fn undeniable_deterministic_admission_waist_proof() -> Result<(), Box<dyn Error + Send + Sync>> {
    let clean_code = b"mantle-admission-waist-payload-v1\0\x90\x90\xC3\0";

    let pairs: [FormatPair; 5] = [
        FormatPair {
            label: "elf64",
            store_name: "demo-elf64-bin",
            expected_format: BinaryFormat::Elf64,
            raw_a: build_elf64_fixture(&[0x11; 20], clean_code),
            raw_b: build_elf64_fixture(&[0xEE; 20], clean_code),
        },
        FormatPair {
            label: "mach_o_64",
            store_name: "demo-macho64-bin",
            expected_format: BinaryFormat::MachO64,
            raw_a: build_macho64_fixture(&[0xAA; 16], clean_code),
            raw_b: build_macho64_fixture(&[0x55; 16], clean_code),
        },
        FormatPair {
            label: "pe_coff",
            store_name: "demo-pecoff-exe",
            expected_format: BinaryFormat::PeCoff,
            raw_a: build_pe64_fixture(0x6710_1111, 0xDEAD_0001, clean_code),
            raw_b: build_pe64_fixture(0x6720_9999, 0xBEEF_0002, clean_code),
        },
        FormatPair {
            label: "ar_archive",
            store_name: "demo-crate-rlib",
            expected_format: BinaryFormat::ArArchive,
            raw_a: build_ar_rlib_fixture(1_730_000_111, 1000, 1000, "100755", clean_code),
            raw_b: build_ar_rlib_fixture(1_739_999_888, 501, 20, "100600", clean_code),
        },
        FormatPair {
            label: "wasm",
            store_name: "demo-module-wasm",
            expected_format: BinaryFormat::Wasm,
            raw_a: build_wasm_fixture(&[0x22; 16], b"mantle-rustc-1.90"),
            raw_b: build_wasm_fixture(&[0xCC; 16], b"mantle-rustc-1.90"),
        },
    ];

    let tmp_a = tempfile::tempdir()?;
    let tmp_b = tempfile::tempdir()?;
    let store_a = open_mantle_store(tmp_a.path()).await?;
    let store_b = open_mantle_store(tmp_b.path()).await?;

    let tmp_impure = tempfile::tempdir()?;
    let impure_store = open_mantle_store(tmp_impure.path()).await?;
    assert_eq!(impure_store.store_list_pathinfos_bounded(1024).await?.len(), 0);
    assert_eq!(count_files_recursive(&impure_store.state_dir().join("blobs"))?, 0);

    let mut telemetry_formats = Vec::with_capacity(5);
    let mut verified_binary_formats = 0usize;
    let mut all_formats_store_paths_identical = true;
    let mut all_formats_digests_identical = true;
    let mut impure_artifacts_tested = 0usize;
    let mut impure_artifacts_rejected = 0usize;

    for pair in pairs {
        assert_ne!(pair.raw_a, pair.raw_b, "{} inputs must start dirty/divergent", pair.label);

        // Seal dirty build A into store_a via the end-to-end reference monitor.
        let sealed_a = scrub_and_seal_binary_artifact(&store_a, pair.store_name, &pair.raw_a).await?;
        // Seal dirty build B into store_b by explicitly minting & consuming linear VerifiedPureArtifact.
        let witness_b = scrub_and_verify_binary(&pair.raw_b)?;
        let sealed_b = seal_verified_pure_artifact(&store_b, pair.store_name, witness_b).await?;

        assert_eq!(sealed_a.format(), pair.expected_format);
        assert_eq!(sealed_b.format(), pair.expected_format);
        assert!(sealed_a.scrub_actions_applied() > 0);
        assert!(sealed_b.scrub_actions_applied() > 0);
        assert!(sealed_a.logical_store_path().starts_with(MANTLE_STORE_PREFIX));
        assert!(sealed_b.logical_store_path().starts_with(MANTLE_STORE_PREFIX));
        assert!(is_canonical_store_path(sealed_a.logical_store_path()));
        assert!(is_canonical_store_path(sealed_b.logical_store_path()));
        assert!(!sealed_a.already_present());
        assert!(!sealed_b.already_present());

        // Bit-for-bit identical /mantle/store path & digests across independent builds/stores.
        let store_paths_match = sealed_a.logical_store_path() == sealed_b.logical_store_path();
        let digests_match = sealed_a.artifact_blake3() == sealed_b.artifact_blake3()
            && sealed_a.nar_sha256() == sealed_b.nar_sha256()
            && sealed_a.nar_blake3() == sealed_b.nar_blake3()
            && sealed_a.nar_size() == sealed_b.nar_size();
        assert!(store_paths_match, "{} store paths must be bit-for-bit identical", pair.label);
        assert!(digests_match, "{} store digests must be bit-for-bit identical", pair.label);

        // Verify persisted castore blobs read back bit-for-bit identically from both live stores.
        let pi_a = store_a
            .pathinfo_service()
            .get(*sealed_a.store_path().digest())
            .await?
            .ok_or("missing persisted PathInfo in store_a")?;
        let pi_b = store_b
            .pathinfo_service()
            .get(*sealed_b.store_path().digest())
            .await?
            .ok_or("missing persisted PathInfo in store_b")?;
        let persisted_a = store_a.read_blob(&pi_a.node).await?;
        let persisted_b = store_b.read_blob(&pi_b.node).await?;
        let persisted_match =
            persisted_a == persisted_b && *blake3::hash(&persisted_a).as_bytes() == *sealed_a.artifact_blake3();
        assert!(persisted_match, "{} persisted blobs must match bit-for-bit", pair.label);

        // Idempotent re-admission of dirty build B into store_a converges onto the same PathInfo.
        let resealed_in_a = scrub_and_seal_binary_artifact(&store_a, pair.store_name, &pair.raw_b).await?;
        assert!(resealed_in_a.already_present());
        assert_eq!(resealed_in_a.logical_store_path(), sealed_a.logical_store_path());
        assert_eq!(resealed_in_a.nar_sha256(), sealed_a.nar_sha256());

        // Adversarial host-path leak rejection on this format against clean impure_store.
        let mut format_leaks_tested = 0usize;
        let mut format_leaks_rejected = 0usize;
        for leak in HOST_LEAK_PAYLOADS {
            let poisoned = build_poisoned_artifact(pair.expected_format, leak);
            format_leaks_tested += 1;
            impure_artifacts_tested += 1;
            let err = scrub_and_seal_binary_artifact(&impure_store, pair.store_name, &poisoned)
                .await
                .err()
                .ok_or("poisoned artifact must be rejected before sealing")?;
            assert!(
                matches!(
                    err,
                    DeterministicAdmissionError::BinaryPurity(BinaryPurityError::HostPathLeakDetected { format, .. })
                        if format == pair.expected_format
                ),
                "expected HostPathLeakDetected for {} with leak {:?}, got {err:?}",
                pair.label,
                leak
            );
            format_leaks_rejected += 1;
            impure_artifacts_rejected += 1;
        }

        if store_paths_match && digests_match && persisted_match {
            verified_binary_formats += 1;
        } else {
            all_formats_store_paths_identical &= store_paths_match;
            all_formats_digests_identical &= digests_match;
        }

        telemetry_formats.push(SealedFormatTelemetry {
            format: pair.label,
            store_path: sealed_a.logical_store_path().to_string(),
            artifact_blake3: sealed_a.artifact_blake3_hex().to_string(),
            nar_sha256: sealed_a.nar_sha256_hex().to_string(),
            nar_size: sealed_a.nar_size(),
            scrub_actions_a: sealed_a.scrub_actions_applied(),
            scrub_actions_b: sealed_b.scrub_actions_applied(),
            store_paths_bit_identical: store_paths_match,
            digests_bit_identical: digests_match,
            persisted_bytes_bit_identical: persisted_match,
            dedup_already_present: resealed_in_a.already_present(),
            host_leaks_tested: format_leaks_tested,
            host_leaks_rejected: format_leaks_rejected,
        });
    }

    // Additional malformed / invalid-name rejections against impure_store must also persist 0 bytes.
    let malformed_cases: [(&str, &[u8]); 4] = [
        ("empty-bin", b""),
        ("raw-text", b"not-a-valid-binary-format"),
        ("truncated-elf", b"\x7fELF\x02\x01\x01\x00"),
        ("../escape", &build_elf64_fixture(&[0x11; 20], clean_code)),
    ];
    for (bad_name, bad_bytes) in malformed_cases {
        impure_artifacts_tested += 1;
        let res = scrub_and_seal_binary_artifact(&impure_store, bad_name, bad_bytes).await;
        assert!(res.is_err(), "expected rejection for malformed/invalid case '{bad_name}'");
        impure_artifacts_rejected += 1;
    }

    // Zero bytes persisted on impure_store after every single rejection!
    let impure_pathinfos_after = impure_store.store_list_pathinfos_bounded(1024).await?.len();
    let impure_blobs_after = count_files_recursive(&impure_store.state_dir().join("blobs"))?;
    assert_eq!(impure_pathinfos_after, 0, "rejected artifacts must leave 0 PathInfos in StoreHandle");
    assert_eq!(impure_blobs_after, 0, "rejected artifacts must leave 0 blobs on disk");

    // Canonical tree sealing proof: Linux/macOS/Windows metadata noise converges to identical
    // /mantle/store path.
    let linux_tree = admit_canonical_tree(
        &[
            RawTreeEntry {
                path: "Cargo.toml".to_string(),
                content: RawEntryContent::File {
                    bytes: b"[package]\nname = \"mantle-demo\"\nversion = \"1.0.0\"\n".to_vec(),
                    executable: false,
                    normalize_crlf: false,
                },
                metadata: RawTreeMetadata {
                    mtime_secs: 1_700_000_001,
                    mtime_nanos: 123,
                    ctime_secs: 1_700_000_002,
                    ctime_nanos: 456,
                    uid: 1000,
                    gid: 1000,
                    raw_mode: 0o100_644,
                    xattrs: Vec::new(),
                },
            },
            RawTreeEntry {
                path: "src/main.rs".to_string(),
                content: RawEntryContent::File {
                    bytes: b"fn main() {}\n".to_vec(),
                    executable: false,
                    normalize_crlf: false,
                },
                metadata: RawTreeMetadata {
                    mtime_secs: 1_700_000_003,
                    uid: 1000,
                    gid: 1000,
                    raw_mode: 0o100_644,
                    ..RawTreeMetadata::default()
                },
            },
        ],
        CanonicalTreeOptions::with_text_manifest_crlf_normalization(),
    )?;

    let windows_macos_noisy_tree = admit_canonical_tree(
        &[
            RawTreeEntry {
                path: "src/main.rs".to_string(),
                content: RawEntryContent::File {
                    bytes: b"fn main() {}\n".to_vec(),
                    executable: false,
                    normalize_crlf: false,
                },
                metadata: RawTreeMetadata {
                    mtime_secs: 1_799_999_999,
                    uid: 501,
                    gid: 20,
                    raw_mode: 0o100_600,
                    xattrs: vec![("com.apple.quarantine".to_string(), b"0083;deadbeef".to_vec())],
                    ..RawTreeMetadata::default()
                },
            },
            RawTreeEntry {
                path: "Cargo.toml".to_string(),
                content: RawEntryContent::File {
                    bytes: b"[package]\r\nname = \"mantle-demo\"\r\nversion = \"1.0.0\"\r\n".to_vec(),
                    executable: false,
                    normalize_crlf: false,
                },
                metadata: RawTreeMetadata {
                    mtime_secs: 1_788_888_888,
                    uid: 0,
                    gid: 0,
                    raw_mode: 0o100_666,
                    xattrs: vec![("user.dosattrib".to_string(), b"0x20".to_vec())],
                    ..RawTreeMetadata::default()
                },
            },
        ],
        CanonicalTreeOptions::with_text_manifest_crlf_normalization(),
    )?;

    let sealed_tree_a = seal_verified_canonical_tree(&store_a, "demo-canonical-src", &linux_tree).await?;
    let sealed_tree_b = seal_verified_canonical_tree(&store_b, "demo-canonical-src", &windows_macos_noisy_tree).await?;
    assert!(sealed_tree_a.logical_store_path().starts_with(MANTLE_STORE_PREFIX));
    assert!(is_canonical_store_path(sealed_tree_a.logical_store_path()));
    let canonical_tree_identical = sealed_tree_a.logical_store_path() == sealed_tree_b.logical_store_path()
        && sealed_tree_a.canonical_tree_sha256() == sealed_tree_b.canonical_tree_sha256()
        && sealed_tree_a.blob_blake3() == sealed_tree_b.blob_blake3()
        && sealed_tree_a.nar_sha256() == sealed_tree_b.nar_sha256()
        && sealed_tree_a.nar_size() == sealed_tree_b.nar_size();
    assert!(
        canonical_tree_identical,
        "canonical trees from noisy OSes must seal to identical /mantle/store paths"
    );

    // Cross-OS hazardous trees must be 100% rejected BEFORE a single byte is persisted to StoreHandle.
    let tmp_tree_reject = tempfile::tempdir()?;
    let tree_reject_store = open_mantle_store(tmp_tree_reject.path()).await?;
    assert_eq!(tree_reject_store.store_list_pathinfos_bounded(1024).await?.len(), 0);
    assert_eq!(count_files_recursive(&tree_reject_store.state_dir().join("blobs"))?, 0);

    let hazardous_cases: [(&str, Vec<RawTreeEntry>); 5] = [
        ("apfs_case_collision", vec![
            RawTreeEntry {
                path: "src/Lib.rs".to_string(),
                content: RawEntryContent::File {
                    bytes: b"pub fn a() {}\n".to_vec(),
                    executable: false,
                    normalize_crlf: false,
                },
                metadata: RawTreeMetadata::default(),
            },
            RawTreeEntry {
                path: "src/lib.rs".to_string(),
                content: RawEntryContent::File {
                    bytes: b"pub fn b() {}\n".to_vec(),
                    executable: false,
                    normalize_crlf: false,
                },
                metadata: RawTreeMetadata::default(),
            },
        ]),
        ("windows_reserved_nul", vec![RawTreeEntry {
            path: "src/NUL.txt".to_string(),
            content: RawEntryContent::File {
                bytes: b"hazard\n".to_vec(),
                executable: false,
                normalize_crlf: false,
            },
            metadata: RawTreeMetadata::default(),
        }]),
        ("macos_nfd_unicode", vec![RawTreeEntry {
            path: "docs/cafe\u{0301}.md".to_string(),
            content: RawEntryContent::File {
                bytes: b"nfd\n".to_vec(),
                executable: false,
                normalize_crlf: false,
            },
            metadata: RawTreeMetadata::default(),
        }]),
        ("symlink_root_escape", vec![RawTreeEntry {
            path: "bin/escape".to_string(),
            content: RawEntryContent::Symlink {
                target: "../../etc/passwd".to_string(),
            },
            metadata: RawTreeMetadata::default(),
        }]),
        ("path_traversal", vec![RawTreeEntry {
            path: "../outside.txt".to_string(),
            content: RawEntryContent::File {
                bytes: b"escape\n".to_vec(),
                executable: false,
                normalize_crlf: false,
            },
            metadata: RawTreeMetadata::default(),
        }]),
    ];

    let mut hazardous_trees_tested = 0usize;
    let mut hazardous_trees_rejected = 0usize;
    for (label, entries) in hazardous_cases {
        hazardous_trees_tested += 1;
        let res = admit_canonical_tree(&entries, CanonicalTreeOptions::strict());
        let err = res.err().ok_or("hazardous tree must fail canonical admission")?;
        match label {
            "apfs_case_collision" => assert!(matches!(err, CanonicalTreeError::CaseCollision { .. })),
            "windows_reserved_nul" => assert!(matches!(err, CanonicalTreeError::WindowsReservedDeviceName { .. })),
            "macos_nfd_unicode" => assert!(matches!(err, CanonicalTreeError::DecomposedUnicode { .. })),
            "symlink_root_escape" => assert!(matches!(err, CanonicalTreeError::SymlinkEscape { .. })),
            "path_traversal" => assert!(matches!(err, CanonicalTreeError::PathTraversal { .. })),
            _ => unreachable!("unexpected hazard label {label}"),
        }
        hazardous_trees_rejected += 1;
    }

    // Even with a valid VerifiedCanonicalTree, an invalid store name fails preflight with 0 bytes
    // persisted.
    let bad_name_res = seal_verified_canonical_tree(&tree_reject_store, "../bad-name", &linux_tree).await;
    assert!(matches!(bad_name_res, Err(DeterministicAdmissionError::InvalidStoreName { .. })));

    let hazardous_pathinfos_after = tree_reject_store.store_list_pathinfos_bounded(1024).await?.len();
    let hazardous_blobs_after = count_files_recursive(&tree_reject_store.state_dir().join("blobs"))?;
    assert_eq!(hazardous_pathinfos_after, 0, "hazardous trees must leave 0 PathInfos in StoreHandle");
    assert_eq!(hazardous_blobs_after, 0, "hazardous trees must leave 0 blobs on disk");

    let telemetry = Duel13Telemetry {
        verified_binary_formats,
        total_binary_formats: 5,
        all_formats_store_paths_identical,
        all_formats_digests_identical,
        canonical_tree_store_paths_identical: canonical_tree_identical,
        canonical_tree_store_path: sealed_tree_a.logical_store_path().to_string(),
        canonical_tree_sha256: sealed_tree_a.canonical_tree_sha256_hex().to_string(),
        impure_artifacts_tested,
        impure_artifacts_rejected,
        impure_store_pathinfos_after_rejection: impure_pathinfos_after,
        impure_store_blobs_after_rejection: impure_blobs_after,
        hazardous_trees_tested,
        hazardous_trees_rejected,
        hazardous_tree_store_pathinfos_after_rejection: hazardous_pathinfos_after,
        hazardous_tree_store_blobs_after_rejection: hazardous_blobs_after,
        formats: telemetry_formats,
    };

    println!("DUEL_13_JSON:{}", serde_json::to_string(&telemetry)?);
    Ok(())
}
