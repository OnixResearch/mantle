use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use crate::source_bundle::SourceFileType;
use crate::source_bundle::SourceRecord;
use crate::source_bundle::SourceRecordKind;
use crate::source_bundle::materialize_source_record_for_offline_use;
use crate::source_bundle::read_source_bundle;
use crate::stagex_mes_lib::MesLibraryPlanError;

const SOURCE_RECORD_NAME_KEY: &str = "name";

pub(crate) enum ProcessFailureCheckError {
    Materialization(String),
    Runtime(MesLibraryPlanError),
}

pub(crate) struct SourceFileCheckError(String);

pub(crate) trait SourceMaterializationError {
    fn materialization(message: String) -> Self;
    fn source_record_not_found() -> Self;
}

macro_rules! impl_expected_failure_error {
    ($($ty:path),+ $(,)?) => {
        $(
            impl From<ProcessFailureCheckError> for $ty {
                fn from(error: ProcessFailureCheckError) -> Self {
                    match error {
                        ProcessFailureCheckError::Materialization(message) => Self::Materialization(message),
                        ProcessFailureCheckError::Runtime(runtime) => Self::Runtime(runtime),
                    }
                }
            }
        )+
    };
}

macro_rules! impl_source_materialization_error {
    ($($ty:path),+ $(,)?) => {
        $(
            impl SourceMaterializationError for $ty {
                fn materialization(message: String) -> Self {
                    Self::Materialization(message)
                }

                fn source_record_not_found() -> Self {
                    Self::SourceRecordNotFound
                }
            }

            impl From<SourceFileCheckError> for $ty {
                fn from(error: SourceFileCheckError) -> Self {
                    Self::Materialization(error.0)
                }
            }
        )+
    };
}

impl_expected_failure_error!(
    crate::stagex_bash::StagexBashError,
    crate::stagex_bzip2::StagexBzip2Error,
    crate::stagex_coreutils::StagexCoreutilsError,
    crate::stagex_gnu_patch::StagexGnuPatchError,
    crate::stagex_gzip::StagexGzipError,
    crate::stagex_make::StagexMakeError,
    crate::stagex_musl::StagexMuslError,
    crate::stagex_musl_native::Error,
    crate::stagex_oyacc::StagexOyaccError,
    crate::stagex_sed::StagexSedError,
    crate::stagex_tar::StagexTarError,
    crate::stagex_tcc_musl::TccMuslError,
    crate::stagex_tcc_musl_prep::TccMuslPrepError,
    crate::stagex_tcc_musl_v2::Error,
    crate::stagex_tinycc27::Tinycc27Error,
);

impl_source_materialization_error!(
    crate::stagex_bash::StagexBashError,
    crate::stagex_binutils::StagexBinutilsError,
    crate::stagex_bison::StagexBisonError,
    crate::stagex_bzip2::StagexBzip2Error,
    crate::stagex_coreutils::StagexCoreutilsError,
    crate::stagex_diffutils::StagexDiffutilsError,
    crate::stagex_flex::StagexFlexError,
    crate::stagex_gawk::StagexGawkError,
    crate::stagex_gnu_patch::StagexGnuPatchError,
    crate::stagex_grep::StagexGrepError,
    crate::stagex_gzip::StagexGzipError,
    crate::stagex_m4::StagexM4Error,
    crate::stagex_musl::StagexMuslError,
    crate::stagex_oyacc::StagexOyaccError,
    crate::stagex_sed::StagexSedError,
    crate::stagex_tar::StagexTarError,
);

#[derive(Clone, Copy)]
pub(crate) enum BundlePathCheck {
    AbsoluteFile,
    AbsoluteNonEmptyRegularFile,
}

#[derive(Clone, Copy)]
pub(crate) enum RecordLookupPolicy {
    FirstMatch,
    UniqueMatch,
}

pub(crate) struct SourceMaterializationSpec<'a> {
    pub(crate) label: &'a str,
    pub(crate) record_name: &'a str,
    pub(crate) output_name: &'a str,
    pub(crate) bundle_check: BundlePathCheck,
    pub(crate) record_lookup: RecordLookupPolicy,
    pub(crate) include_identity_in_error: bool,
}

impl<'a> SourceMaterializationSpec<'a> {
    pub(crate) const fn absolute_file_first_match(label: &'a str, record_name: &'a str, output_name: &'a str) -> Self {
        Self {
            label,
            record_name,
            output_name,
            bundle_check: BundlePathCheck::AbsoluteFile,
            record_lookup: RecordLookupPolicy::FirstMatch,
            include_identity_in_error: true,
        }
    }

    pub(crate) const fn regular_file_unique_match(label: &'a str, record_name: &'a str, output_name: &'a str) -> Self {
        Self {
            label,
            record_name,
            output_name,
            bundle_check: BundlePathCheck::AbsoluteNonEmptyRegularFile,
            record_lookup: RecordLookupPolicy::UniqueMatch,
            include_identity_in_error: false,
        }
    }
}

pub(crate) struct MaterializedSource {
    pub(crate) source_bundle_manifest_blake3: String,
    pub(crate) record_identity: String,
    pub(crate) record_content_blake3: String,
    pub(crate) output_path: PathBuf,
}

pub(crate) struct FetchUrlArchiveSpec<'a> {
    pub(crate) label: &'a str,
    pub(crate) identity: &'a str,
    pub(crate) hash: &'a str,
    pub(crate) payload_encoding: &'a str,
    pub(crate) unpack: &'a str,
    pub(crate) url: &'a str,
    pub(crate) content_blake3: &'a str,
}

pub(crate) fn require_expected_process_failure(
    executable: &Path,
    args: &[&str],
    current_dir: &Path,
    stderr_path: &Path,
    unexpected_success_message: &str,
) -> Result<(), ProcessFailureCheckError> {
    match crate::stagex_mes_lib::run_bounded_process(
        executable,
        args,
        current_dir,
        &BTreeMap::<String, String>::new(),
        stderr_path,
    ) {
        Err(MesLibraryPlanError::ProcessFailure {
            exit_code: Some(exit_code),
            stderr,
            ..
        }) if exit_code != 0 && !stderr.trim().is_empty() => {
            assert_ne!(exit_code, 0);
            assert!(!stderr.trim().is_empty());
            Ok(())
        }
        Ok(()) => Err(ProcessFailureCheckError::Materialization(unexpected_success_message.to_string())),
        Err(error) => Err(ProcessFailureCheckError::Runtime(error)),
    }
}

pub(crate) fn validate_bundle_path<E: SourceMaterializationError>(
    path: &Path,
    check: BundlePathCheck,
) -> Result<(), E> {
    match check {
        BundlePathCheck::AbsoluteFile => {
            if !path.is_absolute() || !path.is_file() {
                return Err(E::materialization(format!("source bundle is not an absolute file: {}", path.display())));
            }
            assert!(path.is_absolute());
            assert!(path.is_file());
        }
        BundlePathCheck::AbsoluteNonEmptyRegularFile => {
            if !path.is_absolute() || !path.is_file() {
                return Err(E::materialization(format!(
                    "source bundle must be an absolute regular file: {}",
                    path.display()
                )));
            }
            let bytes_len = path
                .metadata()
                .map_err(|error| E::materialization(format!("reading source-bundle metadata: {error}")))?
                .len();
            if bytes_len == 0 {
                return Err(E::materialization("source bundle is empty".to_string()));
            }
            assert!(path.is_absolute());
            assert!(bytes_len > 0);
        }
    }
    Ok(())
}

pub(crate) fn find_source_record<'a, E: SourceMaterializationError>(
    records: &'a [SourceRecord],
    record_name: &str,
    policy: RecordLookupPolicy,
) -> Result<&'a SourceRecord, E> {
    match policy {
        RecordLookupPolicy::FirstMatch => records
            .iter()
            .find(|record| record.metadata.get(SOURCE_RECORD_NAME_KEY).map(String::as_str) == Some(record_name))
            .ok_or_else(E::source_record_not_found),
        RecordLookupPolicy::UniqueMatch => {
            let matches = records
                .iter()
                .filter(|record| record.metadata.get(SOURCE_RECORD_NAME_KEY).map(String::as_str) == Some(record_name))
                .collect::<Vec<_>>();
            if matches.len() != 1 {
                return Err(E::source_record_not_found());
            }
            assert_eq!(matches.len(), 1);
            assert_eq!(matches[0].metadata.get(SOURCE_RECORD_NAME_KEY).map(String::as_str), Some(record_name));
            Ok(matches[0])
        }
    }
}

pub(crate) fn validate_fixed_url_archive_record<E: SourceMaterializationError>(
    record: &SourceRecord,
    expected_content_blake3: &str,
    label: &str,
) -> Result<(), E> {
    if record.kind != SourceRecordKind::FixedUrl || record.content_blake3 != expected_content_blake3 {
        return Err(E::materialization(format!(
            "{label} source record {} has substituted kind or content identity",
            record.identity
        )));
    }
    if record.files.len() != 1 || record.files.iter().any(|entry| entry.file_type != SourceFileType::Regular) {
        return Err(E::materialization(format!("{label} source record must contain exactly one archive payload")));
    }
    assert_eq!(record.kind, SourceRecordKind::FixedUrl);
    assert_eq!(record.content_blake3, expected_content_blake3);
    Ok(())
}

pub(crate) fn validate_fetchurl_archive_record<E: SourceMaterializationError>(
    record: &SourceRecord,
    spec: &FetchUrlArchiveSpec<'_>,
) -> Result<(), E> {
    let require_fact = |condition: bool, fact: &str| -> Result<(), E> {
        if !condition {
            return Err(E::materialization(format!("unexpected {} {fact}", spec.label)));
        }
        Ok(())
    };
    let require_metadata = |key: &str, expected: &str| -> Result<(), E> {
        let observed = record.metadata.get(key).map(String::as_str);
        if observed != Some(expected) {
            return Err(E::materialization(format!(
                "unexpected {} source metadata {key}: expected {expected}, observed {observed:?}",
                spec.label
            )));
        }
        Ok(())
    };
    require_fact(record.identity == spec.identity, "source record identity")?;
    require_fact(record.kind == SourceRecordKind::FixedUrl, "source record kind")?;
    require_metadata("builder", "builtin:fetchurl")?;
    require_metadata("hash", spec.hash)?;
    require_metadata("hash_algo", "sha256")?;
    require_metadata("hash_mode", "recursive")?;
    require_metadata("payload_encoding", spec.payload_encoding)?;
    require_metadata("unpack", spec.unpack)?;
    require_metadata("url", spec.url)?;
    require_fact(record.content_blake3 == spec.content_blake3, "source content BLAKE3")?;
    require_fact(record.files.len() == 1, "source record file count")?;
    let archive = &record.files[0];
    require_fact(archive.path == "archive", "source archive path")?;
    require_fact(archive.file_type == SourceFileType::Regular, "source archive file type")?;
    require_fact(!archive.executable, "source archive mode")?;
    require_fact(archive.size > 0, "source archive size")?;
    require_fact(archive.content_hex.is_some(), "source archive bytes")?;
    assert_eq!(record.identity, spec.identity);
    assert_eq!(record.files.len(), 1);
    Ok(())
}

pub(crate) fn validate_required_source_files(
    output_path: &Path,
    required_relative_files: &[&str],
    missing_message: &str,
) -> Result<(), SourceFileCheckError> {
    if required_relative_files.iter().any(|relative| !output_path.join(relative).is_file()) {
        return Err(SourceFileCheckError(missing_message.to_string()));
    }
    assert!(output_path.is_absolute());
    assert!(!required_relative_files.is_empty());
    Ok(())
}

pub(crate) fn materialize_authenticated_source<E, FValidate, FFinalize>(
    bundle_path: &Path,
    expected_manifest_blake3: &str,
    scratch_dir: &Path,
    spec: &SourceMaterializationSpec<'_>,
    validate_record: FValidate,
    finalize_output: FFinalize,
) -> Result<MaterializedSource, E>
where
    E: SourceMaterializationError,
    FValidate: FnOnce(&SourceRecord) -> Result<(), E>,
    FFinalize: FnOnce(&SourceRecord, PathBuf) -> Result<PathBuf, E>,
{
    validate_bundle_path::<E>(bundle_path, spec.bundle_check)?;
    let manifest = read_source_bundle(bundle_path)
        .map_err(|error| E::materialization(format!("reading source bundle: {error}")))?;
    if manifest.manifest_blake3 != expected_manifest_blake3 {
        return Err(E::materialization(format!(
            "source-bundle manifest mismatch: expected {expected_manifest_blake3}, observed {}",
            manifest.manifest_blake3
        )));
    }
    let record = find_source_record::<E>(&manifest.records, spec.record_name, spec.record_lookup)?;
    validate_record(record)?;
    fs::create_dir(scratch_dir)
        .map_err(|error| E::materialization(format!("creating {} source scratch: {error}", spec.label)))?;
    let output_path = scratch_dir.join(spec.output_name);
    materialize_source_record_for_offline_use(record, &output_path).map_err(|error| {
        if spec.include_identity_in_error {
            E::materialization(format!("materializing {} source {}: {error}", spec.label, record.identity))
        } else {
            E::materialization(format!("materializing {} source: {error}", spec.label))
        }
    })?;
    let output_path = finalize_output(record, output_path)?;
    assert!(output_path.is_absolute());
    Ok(MaterializedSource {
        source_bundle_manifest_blake3: manifest.manifest_blake3,
        record_identity: record.identity.clone(),
        record_content_blake3: record.content_blake3.clone(),
        output_path,
    })
}
