//! Explicit preparation of inert source programs. This path never executes a
//! provider, imports build outputs, publishes a proof receipt, or updates aliases.
use mantle_application_contract::bootstrap_effects::BootstrapEffect::ReadClock;
use mantle_application_contract::bootstrap_effects::BootstrapEffect::ReadInput;
use mantle_application_contract::bootstrap_effects::BootstrapEffect::VerifyOutput;
use mantle_application_contract::bootstrap_effects::BootstrapEffect::WriteOutput;

use super::*;
use crate::bootstrap_effect_port::BootstrapPort;
use crate::source_built_program_authoring::AuthoredPrograms;
use crate::source_built_program_authoring::AuthoringRequest;
use crate::source_built_recipe::ArtifactRef;
use crate::source_built_recipe::{self as recipe};
use crate::source_bundle::SourceBundleManifest;
use crate::source_bundle::SourceFileEntry;
use crate::source_bundle::SourceFileType;
use crate::source_bundle::SourceRecordKind;

const PROFILE_FILE: &str = "source-profile.json";
const REPORT_FILE: &str = "source-program-preparation.json";
const PROGRAMS_DIR: &str = "program-sources";
const NON_CLAIM: &str = "inert source preparation only; no provider execution, fixed-point proof, compiler correctness, reproducibility, or release eligibility";

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct PreparationReport {
    schema: String,
    input_profile_blake3: String,
    input_plan_blake3: String,
    output_profile_blake3: String,
    source_profile: PathBuf,
    program_records: BTreeMap<String, String>,
    estimated_bytes: u64,
    bytes_written_by_stage: BTreeMap<String, u64>,
    bytes_shared_by_stage: BTreeMap<String, u64>,
    non_claim: String,
}

pub(crate) fn cmd_prepare_source_programs(options: SourceBuiltFixedPointOptions<'_>) -> Result<(), RunError> {
    if is_development_run(&options) {
        return Err(proof_error("source-program preparation rejects development caches and resume modes".into()));
    }
    let mut port = BootstrapPort::new(&[(ReadInput, 2), (ReadClock, 1), (WriteOutput, 3), (VerifyOutput, 2)])?;
    let result = (|| {
        port.call(ReadInput, || validate_options(&options))?;
        let started_at = port.call(ReadClock, || Ok::<_, RunError>(crate::host_environment::monotonic_now()))?;
        let profile = port.call(ReadInput, || crate::source_bundle::read_source_bundle(options.source_profile))?;
        let prepared = port.call(WriteOutput, || prepare_profile_attempt(&options, started_at, &profile, true))?;
        let roots = port.call(VerifyOutput, || cold::cold_source_roots(&prepared.staging_dir, &prepared.plan))?;
        let report = port.call(WriteOutput, || prepare_source_profile(&options, &prepared, &roots, profile))?;
        port.call(WriteOutput, || publish_preparation(&prepared))?;
        port.call(VerifyOutput, || verify_preparation(&prepared.final_dir, &report))?;
        Ok(report)
    })();
    let report = port.finish(result)?;
    if options.json {
        println!("{}", serde_json::to_string_pretty(&report).map_err(|error| proof_error(error.to_string()))?);
    } else {
        println!("source_profile={}", report.source_profile.display());
        println!("source_profile_blake3={}", report.output_profile_blake3);
        println!("non_claim={}", report.non_claim);
    }
    assert_eq!(report.input_profile_blake3, options.expected_source_profile_blake3);
    assert_eq!(report.non_claim, NON_CLAIM);
    Ok(())
}

fn prepare_source_profile(
    options: &SourceBuiltFixedPointOptions<'_>,
    prepared: &PreparedAttempt,
    roots: &BTreeMap<SourceAuthorityRole, PathBuf>,
    mut profile: SourceBundleManifest,
) -> Result<PreparationReport, RunError> {
    let selected = source_built_fixed_point_profile_records(&profile)?;
    let native_identity = selected.native_source_manifest.identity.clone();
    let rust_identity = selected.rust_source_archive_set.identity.clone();
    let programs = author_programs(prepared, roots, options.disk_bytes_max)?;
    verify_original_mantle_source(&prepared.source_root, &prepared.plan)?;
    let program_records =
        programs.iter().map(|record| (record.identity.clone(), record.content_blake3.clone())).collect();
    let shared_records_dir = super::shared_source_records_dir(&prepared.final_dir);
    let mut storage_metrics = prepared.storage_metrics.clone();
    let native_path = &roots[&SourceAuthorityRole::NativeSourceBundle];
    write_authored_native_bundle(
        (native_path, &shared_records_dir),
        &programs,
        options.source_records_max,
        &profile.store_prefix,
        &mut storage_metrics,
    )?;
    // The Rust actions read the authored program from the Rust source-archive
    // root; its record is captured below so the proof's role digest stays exact.
    // The StageX closure keeps its canonical manifest identity: it is pinned by
    // the lineage, so authored programs never rewrite it.
    let rust_root = &roots[&SourceAuthorityRole::RustSourceArchiveSet];
    stage_authored_rust_program(rust_root, &programs, &mut storage_metrics)?;
    for record in &mut profile.records {
        if record.identity == native_identity {
            crate::source_bundle::recapture_source_record_payload(record, native_path)?;
        } else if record.identity == rust_identity {
            crate::source_bundle::recapture_source_record_payload(record, rust_root)?;
        }
    }
    append_program_records(&mut profile.records, &programs, options.source_records_max)?;
    let profile = assemble_source_bundle(profile.records, &profile.store_prefix)?;
    source_built_fixed_point_profile_records(&profile)?;
    let profile_stats = crate::source_bundle::write_referenced_source_bundle(
        &prepared.staging_dir.join(PROFILE_FILE),
        &shared_records_dir,
        &profile,
        false,
    )?;
    storage_metrics.record_stage("source-program-authoring", profile_stats);
    let report = PreparationReport {
        schema: "mantle-source-built-source-programs-v1".into(),
        input_profile_blake3: options.expected_source_profile_blake3.into(),
        input_plan_blake3: prepared.plan.plan_digest_blake3.clone(),
        output_profile_blake3: profile.manifest_blake3,
        source_profile: prepared.final_dir.join(PROFILE_FILE),
        program_records,
        estimated_bytes: storage_metrics.estimated_bytes,
        bytes_written_by_stage: storage_metrics.bytes_written_by_stage,
        bytes_shared_by_stage: storage_metrics.bytes_shared_by_stage,
        non_claim: NON_CLAIM.into(),
    };
    write_json_create_new(&prepared.staging_dir.join(REPORT_FILE), &report)?;
    assert!(!report.program_records.is_empty());
    assert_ne!(report.input_profile_blake3, report.output_profile_blake3);
    Ok(report)
}

fn write_authored_native_bundle(
    paths: (&Path, &Path),
    programs: &[SourceRecord],
    source_records_max: u32,
    store_prefix: &str,
    storage_metrics: &mut AttemptStorageMetrics,
) -> Result<(), RunError> {
    let (native_path, shared_records_dir) = paths;
    let native = crate::source_bundle::read_source_bundle(native_path)?;
    let mut native_records = native.records;
    append_program_records(&mut native_records, programs, source_records_max)?;
    let native = assemble_source_bundle(native_records, store_prefix)?;
    let native_stats =
        crate::source_bundle::write_referenced_source_bundle(native_path, shared_records_dir, &native, true)?;
    storage_metrics.record_stage("source-program-authoring", native_stats);
    Ok(())
}

fn stage_authored_rust_program(
    rust_root: &Path,
    programs: &[SourceRecord],
    storage_metrics: &mut AttemptStorageMetrics,
) -> Result<(), RunError> {
    let rust_program = programs
        .iter()
        .find(|record| record.identity == crate::source_built_rust_programs::RECORD_IDENTITY)
        .ok_or_else(|| proof_error("authored Rust program record is missing".into()))?;
    // The archive-set root already holds the Rust source archives, so the
    // authored program is materialized beside them rather than over them.
    let rust_program_staging = tempfile::tempdir().map_err(|error| proof_error(error.to_string()))?;
    crate::source_bundle::materialize_source_record_payload(rust_program, rust_program_staging.path())?;
    let mut rust_copied_bytes = 0u64;
    for file in &rust_program.files {
        let source = rust_program_staging.path().join(&file.path);
        let destination = rust_root.join(&file.path);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|error| proof_error(error.to_string()))?;
        }
        if destination.exists() {
            fs::remove_file(&destination).map_err(|error| proof_error(error.to_string()))?;
        }
        let copied = fs::copy(&source, &destination).map_err(|error| proof_error(error.to_string()))?;
        rust_copied_bytes = rust_copied_bytes.saturating_add(copied);
    }
    storage_metrics.record_stage("source-program-authoring", crate::source_bundle::SharedStoreWriteStats {
        bytes_written: rust_copied_bytes,
        bytes_shared: 0,
    });
    Ok(())
}

fn verify_original_mantle_source(source_root: &Path, proof: &SourceBuiltFixedPointPlan) -> Result<(), RunError> {
    let original = proof
        .source_inputs
        .iter()
        .find(|source| source.role == SourceAuthorityRole::MantleSource)
        .ok_or_else(|| proof_error("missing original Mantle source authority".into()))?;
    let (size_bytes, digest_blake3) = recipe::digest(source_root)?;
    if size_bytes != original.size_bytes {
        return Err(proof_error("source-program authoring changed the original Mantle source size".into()));
    }
    if digest_blake3 != original.digest_blake3 {
        return Err(proof_error("source-program authoring changed the original Mantle source identity".into()));
    }
    assert_eq!(size_bytes, original.size_bytes);
    assert_eq!(digest_blake3, original.digest_blake3);
    Ok(())
}

fn author_programs(
    prepared: &PreparedAttempt,
    roots: &BTreeMap<SourceAuthorityRole, PathBuf>,
    bytes_max: u64,
) -> Result<Vec<SourceRecord>, RunError> {
    match fs::symlink_metadata(prepared.source_root.join(crate::source_built_mantle_programs::COLD_ROUTE_MEMBER)) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(proof_error(format!("checking original source selector: {error}"))),
        Ok(_) => {
            return Err(proof_error(
                "source profile already has a cold selector; prepare from original unexpanded source".into(),
            ));
        }
    }
    let mut exports = BTreeMap::new();
    let targets = [TARGET_TRIPLE.to_string()];
    let mut records = Vec::with_capacity(4);
    let stagex = crate::source_built_stagex_programs::author(&authoring_request(prepared, roots, &exports, &targets))?;
    retain_authored(
        prepared,
        crate::source_built_stagex_programs::PROGRAM_RECORD,
        stagex,
        (&mut records, &mut exports),
        bytes_max,
    )?;
    let native = crate::source_built_native_programs::author(&authoring_request(prepared, roots, &exports, &targets))?;
    retain_authored(
        prepared,
        crate::source_built_native_programs::RECORD_IDENTITY,
        native,
        (&mut records, &mut exports),
        bytes_max,
    )?;
    let reservations = crate::source_built_program_authoring::read_continuation_policy(&prepared.source_root)?;
    let rust = crate::source_built_rust_programs::author(
        &authoring_request(prepared, roots, &exports, &targets),
        &reservations,
    )?;
    retain_authored(
        prepared,
        crate::source_built_rust_programs::RECORD_IDENTITY,
        rust,
        (&mut records, &mut exports),
        bytes_max,
    )?;
    let mantle = crate::source_built_mantle_programs::author(&authoring_request(prepared, roots, &exports, &targets))?;
    let mut files = crate::source_built_mantle_programs::source_files();
    for (path, content) in mantle.files {
        if files.insert(path, content).is_some() {
            return Err(proof_error("authored Mantle program member collides with helper source".into()));
        }
    }
    write_selector(&mut files)?;
    records.push(package_programs(
        &prepared.staging_dir,
        &prepared.final_dir,
        crate::source_built_mantle_programs::PROGRAM_RECORD,
        files,
        bytes_max,
    )?);
    assert_eq!(records.len(), 4);
    assert!(!records[3].files.is_empty());
    Ok(records)
}

fn authoring_request<'a>(
    prepared: &'a PreparedAttempt,
    roots: &'a BTreeMap<SourceAuthorityRole, PathBuf>,
    exports: &'a BTreeMap<String, ArtifactRef>,
    targets: &'a [String],
) -> AuthoringRequest<'a> {
    AuthoringRequest {
        proof: &prepared.plan,
        source_roots: roots,
        predecessor_exports: exports,
        scratch_root: &prepared.staging_dir,
        targets,
    }
}

fn retain_authored(
    prepared: &PreparedAttempt,
    identity: &str,
    authored: AuthoredPrograms,
    state: (&mut Vec<SourceRecord>, &mut BTreeMap<String, ArtifactRef>),
    bytes_max: u64,
) -> Result<(), RunError> {
    let (records, exports) = state;
    for key in authored.exports.keys() {
        if exports.contains_key(key) {
            return Err(proof_error(format!("duplicate authored predecessor export {key}")));
        }
    }
    let record = package_programs(&prepared.staging_dir, &prepared.final_dir, identity, authored.files, bytes_max)?;
    exports.extend(authored.exports);
    records.push(record);
    assert!(!records.is_empty());
    assert!(!exports.is_empty());
    Ok(())
}

fn append_program_records(
    records: &mut Vec<SourceRecord>,
    programs: &[SourceRecord],
    records_max: u32,
) -> Result<(), RunError> {
    let records_max_usize =
        usize::try_from(records_max).map_err(|_| proof_error("source record bound overflow".into()))?;
    let count = records
        .len()
        .checked_add(programs.len())
        .ok_or_else(|| proof_error("source record count overflow".into()))?;
    if count > records_max_usize || count > crate::source_bundle::MAX_SOURCE_RECORDS {
        return Err(proof_error("authored source records exceed the admitted record bound".into()));
    }
    for program in programs {
        if records.iter().any(|record| record.identity == program.identity) {
            return Err(proof_error(format!("source program identity already exists: {}", program.identity)));
        }
    }
    records.extend_from_slice(programs);
    assert_eq!(records.len(), count);
    assert!(records.len() <= records_max_usize);
    Ok(())
}

fn package_programs(
    staging: &Path,
    final_root: &Path,
    identity: &str,
    files: BTreeMap<String, String>,
    bytes_max: u64,
) -> Result<SourceRecord, RunError> {
    recipe::relative(identity, false)?;
    if identity.contains('/') {
        return Err(proof_error("source program identity must be one path component".into()));
    }
    let directory = staging.join(PROGRAMS_DIR).join(identity);
    fs::create_dir_all(&directory)
        .map_err(|error| proof_error(format!("creating source program directory: {error}")))?;
    let payload_bytes = write_source_files(&directory, &files, bytes_max)?;
    write_program_archive(&staging.join(PROGRAMS_DIR).join(format!("{identity}.tar")), &files)?;
    let nar = crunch_nar::observe_path(
        &directory,
        crunch_nar::FilesystemNarRequest::new(
            nix_compat::nixhash::HashAlgo::Blake3,
            crunch_nar::CaseHackPolicy::native(),
            bytes_max,
        ),
    )
    .map_err(|error| proof_error(format!("hashing authored source NAR: {error}")))?;
    let url = url::Url::from_file_path(final_root.join(PROGRAMS_DIR).join(format!("{identity}.tar")))
        .map_err(|()| proof_error("source program archive URL must be absolute".into()))?;
    let metadata = BTreeMap::from([
        ("builder".into(), "builtin:fetchurl".into()),
        ("name".into(), identity.into()),
        ("url".into(), url.to_string()),
        ("hash_algo".into(), "blake3".into()),
        ("hash".into(), data_encoding::HEXLOWER.encode(nar.digest.digest_as_bytes())),
        ("hash_mode".into(), "recursive".into()),
        ("unpack".into(), "1".into()),
    ]);
    let files = authored_source_entries(files)?;
    let content_blake3 =
        crate::source_bundle::digest_source_record_content(&SourceRecordKind::FixedUrl, &metadata, &files)?;
    assert!(!files.is_empty());
    assert!(payload_bytes <= bytes_max);
    Ok(SourceRecord {
        kind: SourceRecordKind::FixedUrl,
        identity: identity.into(),
        // The bundle admits a store prefix only for provider-manifest and
        // toolchain-source-root records; a fetch record carries none.
        store_prefix: crate::source_bundle::record_store_prefix(&SourceRecordKind::FixedUrl, LOGICAL_STORE_PREFIX),
        adapter: None,
        metadata,
        payload_bytes,
        content_blake3,
        files,
        store_path_attestation: None,
    })
}

fn authored_source_entry(path: String, content: &[u8], chunk: Option<(u32, u32)>) -> Result<SourceFileEntry, RunError> {
    let size = u64::try_from(content.len())
        .map_err(|_| proof_error("authored source chunk length does not fit in u64".into()))?;
    let (chunk_index, chunk_count) = chunk.map_or((None, None), |(index, count)| (Some(index), Some(count)));
    Ok(SourceFileEntry {
        path,
        file_type: SourceFileType::Regular,
        executable: false,
        size,
        content_hex: Some(data_encoding::HEXLOWER.encode(content)),
        symlink_target: None,
        chunk_index,
        chunk_count,
        blake3: crunch_store::Blake3Hex::from_bytes(blake3::hash(content).as_bytes()),
    })
}

/// Authored members keep the bundle's canonical regular-file layout. A member
/// above the single-file ceiling is carried as the same full-size chunk
/// sequence the bundle observer produces, so hydration concatenates it back to
/// exactly one file; the logical byte bound is unchanged.
fn authored_source_entries(files: BTreeMap<String, String>) -> Result<Vec<SourceFileEntry>, RunError> {
    let chunk_bytes = usize::try_from(crate::source_bundle::MAX_SOURCE_FILE_BYTES)
        .map_err(|_| proof_error("authored source chunk size does not fit in usize".into()))?;
    authored_source_entries_with_ceiling(files, chunk_bytes)
}

fn authored_source_entries_with_ceiling(
    files: BTreeMap<String, String>,
    chunk_bytes: usize,
) -> Result<Vec<SourceFileEntry>, RunError> {
    if chunk_bytes == 0 {
        return Err(proof_error("authored source chunk size is zero".into()));
    }
    const MAX_AUTHORED_SOURCE_ENTRIES: usize = 65_536;
    let mut entries = Vec::with_capacity(files.len());
    for (path, text) in files {
        let content = text.as_bytes();
        if content.len() <= chunk_bytes {
            if entries.len() >= MAX_AUTHORED_SOURCE_ENTRIES {
                return Err(proof_error("authored source entry count exceeded".into()));
            }
            entries.push(authored_source_entry(path, content, None)?);
            continue;
        }
        let chunk_count = u32::try_from(content.len().div_ceil(chunk_bytes))
            .map_err(|_| proof_error(format!("authored source chunk count overflow: {path}")))?;
        if chunk_count < 2 {
            return Err(proof_error(format!("authored source chunk count is not canonical: {path}")));
        }
        for (index, chunk) in content.chunks(chunk_bytes).enumerate() {
            let index = u32::try_from(index)
                .map_err(|_| proof_error(format!("authored source chunk index overflow: {path}")))?;
            if entries.len() >= MAX_AUTHORED_SOURCE_ENTRIES {
                return Err(proof_error("authored source entry count exceeded".into()));
            }
            entries.push(authored_source_entry(path.clone(), chunk, Some((index, chunk_count)))?);
        }
        if entries.last().map(|entry| entry.path.as_str()) != Some(path.as_str()) {
            return Err(proof_error(format!("authored source chunk sequence is incomplete: {path}")));
        }
    }
    if entries.is_empty() {
        return Err(proof_error("authored source program has no member entries".into()));
    }
    Ok(entries)
}

fn validate_source_files(files: &BTreeMap<String, String>, bytes_max: u64) -> Result<u64, RunError> {
    if files.is_empty() || files.len() > crate::source_bundle::MAX_SOURCE_FILES_PER_RECORD {
        return Err(proof_error("authored source program file count is outside its bound".into()));
    }
    let mut total = 0u64;
    for (path, text) in files {
        recipe::relative(path, false)?;
        recipe::validate_text(text)?;
        let bytes = text.len() as u64;
        total = total.checked_add(bytes).ok_or_else(|| proof_error("authored source byte count overflow".into()))?;
        if total > bytes_max {
            return Err(proof_error("authored source program exceeds the admitted byte bound".into()));
        }
    }
    assert!(files.len() <= crate::source_bundle::MAX_SOURCE_FILES_PER_RECORD);
    assert!(total <= bytes_max);
    Ok(total)
}

fn write_source_files(root: &Path, files: &BTreeMap<String, String>, bytes_max: u64) -> Result<u64, RunError> {
    let bytes = validate_source_files(files, bytes_max)?;
    for (relative, text) in files {
        let path = source_destination(root, relative)?;
        write_bytes_create_new(&path, text.as_bytes())?;
    }
    assert!(!files.is_empty());
    assert!(bytes <= bytes_max);
    Ok(bytes)
}

fn source_destination(root: &Path, relative: &str) -> Result<PathBuf, RunError> {
    recipe::relative(relative, false)?;
    let mut path = root.to_path_buf();
    let parent = Path::new(relative)
        .parent()
        .ok_or_else(|| proof_error("relative source path lacks a parent".into()))?;
    for component in std::iter::once(Path::new("")).chain(parent.iter().map(Path::new)) {
        path.push(component);
        match fs::create_dir(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(proof_error(format!("creating source parent {}: {error}", path.display()))),
        }
        if !fs::symlink_metadata(&path).map_err(|error| proof_error(error.to_string()))?.is_dir() {
            return Err(proof_error(format!("source parent is not a real directory: {}", path.display())));
        }
    }
    let name = Path::new(relative)
        .file_name()
        .ok_or_else(|| proof_error("validated source path lacks a leaf".into()))?;
    path.push(name);
    assert!(path.starts_with(root));
    assert_ne!(path, root);
    Ok(path)
}

fn write_program_archive(path: &Path, files: &BTreeMap<String, String>) -> Result<(), RunError> {
    let file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| proof_error(format!("creating source archive: {error}")))?;
    let mut archive = tar::Builder::new(file);
    for (path, text) in files {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(text.len() as u64);
        header.set_mode(0o644);
        header.set_uid(0);
        header.set_gid(0);
        header.set_mtime(0);
        header.set_cksum();
        archive
            .append_data(&mut header, format!("source/{path}"), text.as_bytes())
            .map_err(|error| proof_error(format!("writing source archive member: {error}")))?;
    }
    let file = archive.into_inner().map_err(|error| proof_error(format!("finishing source archive: {error}")))?;
    file.sync_all().map_err(|error| proof_error(format!("syncing source archive: {error}")))?;
    assert!(!files.is_empty());
    assert!(file.metadata().map_err(|error| proof_error(error.to_string()))?.len() > 0);
    Ok(())
}

fn write_selector(files: &mut BTreeMap<String, String>) -> Result<(), RunError> {
    // Authored programs are independently authenticated source records, never
    // additions to the Cargo source tree whose unit identities they describe.
    let program = |record: &str, member: &str| ArtifactRef::ManifestSource {
        role: SourceAuthorityRole::NativeSourceBundle,
        record_identity: record.into(),
        member: member.into(),
    };
    let stagex = |member: &str| program(crate::source_built_stagex_programs::PROGRAM_RECORD, member);
    let mantle = |member: &str| program(crate::source_built_mantle_programs::PROGRAM_RECORD, member);
    let route = serde_json::json!({
        "schema": "mantle-source-built-cold-route-v2",
        "stagex_transition": stagex("stagex-transition.json"),
        "stagex_publication": stagex("stagex-provider-publication.json"),
        "native": {
            "record_identity": crate::source_built_native_programs::RECORD_IDENTITY,
            "recipe_member": crate::source_built_native_programs::RECIPE_MEMBER,
            "index_member": crate::source_built_native_programs::INDEX_MEMBER,
        },
        "rust_provider": ArtifactRef::Source {
            role: SourceAuthorityRole::RustSourceArchiveSet,
            path: crate::source_built_rust_programs::RECIPE_MEMBER.into(),
        },
        "mantle_recipes": [
            mantle("bootstrap/source-built/mantle-stage1.json"),
            mantle("bootstrap/source-built/mantle-stage2.json"),
        ],
    });
    let mut text = serde_json::to_string_pretty(&route).map_err(|error| proof_error(error.to_string()))?;
    text.push('\n');
    if files.insert(crate::source_built_mantle_programs::COLD_ROUTE_MEMBER.into(), text).is_some() {
        return Err(proof_error("authored cold selector member already exists".into()));
    }
    assert!(files.contains_key(crate::source_built_mantle_programs::COLD_ROUTE_MEMBER));
    assert!(!files.is_empty());
    Ok(())
}

fn publish_preparation(prepared: &PreparedAttempt) -> Result<(), RunError> {
    crate::linux_rename::rename_path_no_replace(&prepared.staging_dir, &prepared.final_dir)
        .map_err(|error| proof_error(format!("publishing source preparation: {error}")))?;
    let parent = prepared
        .final_dir
        .parent()
        .ok_or_else(|| proof_error("validated preparation root lacks a parent".into()))?;
    fs::File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(|error| proof_error(format!("syncing source preparation publication: {error}")))?;
    assert!(prepared.final_dir.is_dir());
    assert!(!prepared.staging_dir.exists());
    Ok(())
}

fn verify_preparation(root: &Path, expected: &PreparationReport) -> Result<(), RunError> {
    let bytes = fs::read(root.join(REPORT_FILE)).map_err(|error| proof_error(error.to_string()))?;
    let observed: PreparationReport = serde_json::from_slice(&bytes).map_err(|error| proof_error(error.to_string()))?;
    if &observed != expected || observed.non_claim != NON_CLAIM {
        return Err(proof_error("persisted source preparation report differs".into()));
    }
    let profile = crate::source_bundle::read_source_bundle(&expected.source_profile)?;
    if profile.manifest_blake3 != expected.output_profile_blake3 {
        return Err(proof_error("persisted authored source profile identity differs".into()));
    }
    let selected = source_built_fixed_point_profile_records(&profile)?;
    let native = crate::source_bundle::read_source_bundle(
        &root
            .join(INPUTS_DIR)
            .join(NATIVE_SOURCE_AUTHORITY_DIR)
            .join(&selected.native_source_manifest.files[0].path),
    )?;
    let stagex = crate::source_bundle::read_source_bundle(
        &root
            .join(INPUTS_DIR)
            .join(STAGEX_SOURCE_BUNDLE_DIR)
            .join(&selected.stagex_source_bundle.files[0].path),
    )?;
    validate_materialized_source_records(&native, &stagex, &selected.native_source_records)?;
    for (identity, digest) in &expected.program_records {
        if !selected
            .native_source_records
            .iter()
            .any(|record| &record.identity == identity && &record.content_blake3 == digest)
        {
            return Err(proof_error(format!("persisted source program identity differs: {identity}")));
        }
    }
    assert_eq!(observed.output_profile_blake3, profile.manifest_blake3);
    assert_eq!(observed.non_claim, NON_CLAIM);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packaged_source_round_trip_rejects_payload_tampering() {
        let temp = tempfile::tempdir().unwrap();
        let files = BTreeMap::from([("helpers/main.c".into(), "int main(void) { return 0; }\n".into())]);
        let record = package_programs(temp.path(), temp.path(), "source-program", files, 1024 * 1024).unwrap();
        let output = temp.path().join("decoded");
        crate::source_bundle::materialize_source_record_for_offline_use(&record, &output).unwrap();
        assert_eq!(fs::read_to_string(output.join("helpers/main.c")).unwrap(), "int main(void) { return 0; }\n");
        let mut altered = record;
        altered.files[0].content_hex = Some(data_encoding::HEXLOWER.encode(b"int main(void) { return 1; }\n"));
        altered.files[0].blake3 =
            crunch_store::Blake3Hex::from_bytes(blake3::hash(b"int main(void) { return 1; }\n").as_bytes());
        assert!(
            crate::source_bundle::materialize_source_record_for_offline_use(&altered, &temp.path().join("altered"))
                .is_err()
        );
    }

    #[test]
    fn authored_members_use_canonical_chunk_sequences() {
        let small = BTreeMap::from([("helpers/main.c".to_string(), "small\n".to_string())]);
        let entries = authored_source_entries_with_ceiling(small, 8).unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].chunk_index.is_none() && entries[0].chunk_count.is_none());

        let text = "0123456789abcdefghij".to_string();
        let entries =
            authored_source_entries_with_ceiling(BTreeMap::from([("member".to_string(), text.clone())]), 8).unwrap();
        assert_eq!(entries.len(), 3);
        let mut rebuilt = Vec::new();
        for (index, entry) in entries.iter().enumerate() {
            assert_eq!(entry.path, "member");
            assert_eq!(entry.chunk_index, Some(u32::try_from(index).unwrap()));
            assert_eq!(entry.chunk_count, Some(3));
            let content = data_encoding::HEXLOWER.decode(entry.content_hex.as_ref().unwrap().as_bytes()).unwrap();
            assert_eq!(u64::try_from(content.len()).unwrap(), entry.size);
            assert_eq!(blake3::hash(&content).to_hex().to_string(), entry.blake3);
            if index < 2 {
                assert_eq!(entry.size, 8);
            } else {
                assert!(entry.size < 8);
            }
            rebuilt.extend(content);
        }
        assert_eq!(String::from_utf8(rebuilt).unwrap(), text);
        assert!(authored_source_entries_with_ceiling(BTreeMap::new(), 8).is_err());
        assert!(authored_source_entries_with_ceiling(BTreeMap::from([("member".to_string(), text)]), 0).is_err());
    }

    #[test]
    fn source_writes_reject_escape_binary_payloads_and_symlinked_parents() {
        let temp = tempfile::tempdir().unwrap();
        for (path, text) in [
            ("../escape.c", "int main(void){}"),
            ("helper.c", "\u{7f}ELFbinary"),
            ("helper.c", "a\0b"),
        ] {
            let files = BTreeMap::from([(path.into(), text.into())]);
            assert!(write_source_files(temp.path(), &files, 1024).is_err());
        }
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), temp.path().join("linked")).unwrap();
        assert!(
            write_source_files(temp.path(), &BTreeMap::from([("linked/helper.c".into(), "int x;".into())]), 1024)
                .is_err()
        );
        assert!(!outside.path().join("helper.c").exists());
        write_source_files(temp.path(), &BTreeMap::from([("safe/helper.c".into(), "int x;".into())]), 1024).unwrap();
        assert_eq!(fs::read_to_string(temp.path().join("safe/helper.c")).unwrap(), "int x;");
    }
}

#[cfg(test)]
mod immutable_source_tests {
    use super::*;

    fn compiler_options(root: &Path) -> crate::rust_plan::RustPlanOptions {
        let host_triple = crate::rust_plan::host_target_triple();
        crate::rust_plan::RustPlanOptions {
            root: root.to_path_buf(),
            cargo: PathBuf::from("cargo-forbidden"),
            rustc: PathBuf::from("rustc-not-produced"),
            targets: vec![host_triple.clone()],
            host_triple,
            profile: crate::rust_plan::default_profile(),
            profile_table: crate::rust_plan::load_root_profile_table(root).unwrap(),
            workspace_members: std::collections::BTreeSet::new(),
            features: Vec::new(),
            all_features: false,
            no_default_features: false,
            no_cargo_oracle: true,
            deterministic_release_paths: true,
            path_remaps: crate::rust_plan::deterministic_release_path_remaps(root, None),
        }
    }

    #[test]
    fn source_program_packaging_preserves_cargo_unit_identity_and_rejects_source_mutation() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("compiler-source");
        fs::create_dir_all(source.join("src")).unwrap();
        fs::write(
            source.join("Cargo.toml"),
            "[package]\nname = \"identity-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        )
        .unwrap();
        fs::write(
            source.join("Cargo.lock"),
            "version = 4\n[[package]]\nname = \"identity-fixture\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(source.join("src/main.rs"), "fn main() {0;}\n").unwrap();
        let options = compiler_options(&source);
        let before = crate::rust_plan::plan_cargo_free_unit_topology(&options, &[]).unwrap();
        let mut proof = crate::source_built_fixed_point_action_trust::tests::fixture().0;
        let original = proof
            .source_inputs
            .iter_mut()
            .find(|input| input.role == SourceAuthorityRole::MantleSource)
            .unwrap();
        (original.size_bytes, original.digest_blake3) = recipe::digest(&source).unwrap();
        let mut files = BTreeMap::from([(
            "bootstrap/source-built/mantle-stage1.unit-plan.json".into(),
            "{\"unit\":\"original\"}\n".into(),
        )]);
        write_selector(&mut files).unwrap();
        let record = package_programs(
            directory.path(),
            directory.path(),
            crate::source_built_mantle_programs::PROGRAM_RECORD,
            files,
            1024 * 1024,
        )
        .unwrap();
        let decoded = directory.path().join("decoded-program");
        crate::source_bundle::materialize_source_record_for_offline_use(&record, &decoded).unwrap();
        assert_eq!(
            fs::read_to_string(decoded.join("bootstrap/source-built/mantle-stage1.unit-plan.json")).unwrap(),
            "{\"unit\":\"original\"}\n"
        );
        verify_original_mantle_source(&source, &proof).unwrap();
        let after = crate::rust_plan::plan_cargo_free_unit_topology(&options, &[]).unwrap();
        assert_eq!(before.effects[0].unit_id, after.effects[0].unit_id);
        assert!(!source.join(crate::source_built_mantle_programs::COLD_ROUTE_MEMBER).exists());
        fs::write(source.join("src/main.rs"), "fn main() {1;}\n").unwrap();
        assert!(verify_original_mantle_source(&source, &proof).is_err());
        let changed = crate::rust_plan::plan_cargo_free_unit_topology(&options, &[]).unwrap();
        assert_ne!(before.effects[0].unit_id, changed.effects[0].unit_id);
    }
}
