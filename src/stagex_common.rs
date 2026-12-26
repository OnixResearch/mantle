use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;

use crate::source_bundle::SourceFileType;
use crate::source_bundle::SourceRecord;
use crate::source_bundle::SourceRecordKind;
use crate::source_bundle::materialize_source_record_for_offline_use;
use crate::source_bundle::read_source_bundle;
use crate::stagex_mes_lib::MesLibraryPlanError;

const SOURCE_RECORD_NAME_KEY: &str = "name";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagexOutputReport {
    pub artifact_id: String,
    pub path: PathBuf,
    pub bytes_len: u64,
    pub digest_blake3: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StagexExpectedOutput {
    pub artifact_id: &'static str,
    pub digest_blake3: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StagexSourceMaterializationReport {
    pub format: &'static str,
    pub source_bundle_manifest_blake3: String,
    pub artifact_id: &'static str,
    pub record_name: &'static str,
    pub record_identity: String,
    pub record_content_blake3: String,
    pub output_path: PathBuf,
    pub non_claim: &'static str,
}

#[derive(Debug, Clone, Copy)]
pub struct StagexInventoryRequest<'a> {
    pub source_root: &'a Path,
    pub tinycc27_root: &'a Path,
    pub scratch_dir: &'a Path,
    pub protected_exec_enforced: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct StagexMuslNativeInventoryRequest<'a> {
    pub source_root: &'a Path,
    pub tcc_musl_v2_root: &'a Path,
    pub musl_native_root: &'a Path,
    pub scratch_dir: &'a Path,
    pub protected_exec_enforced: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct StagexPatchedInventoryRequest<'a> {
    pub source_root: &'a Path,
    pub tinycc27_root: &'a Path,
    pub patch_root: &'a Path,
    pub scratch_dir: &'a Path,
    pub protected_exec_enforced: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct StagexM4MuslInventoryRequest<'a> {
    pub source_root: &'a Path,
    pub tcc_musl_v2_root: &'a Path,
    pub musl_native_root: &'a Path,
    pub m4_root: &'a Path,
    pub scratch_dir: &'a Path,
    pub protected_exec_enforced: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagexPlannedExecutable {
    pub authorization_id: String,
    pub source_stage_id: String,
    pub path: PathBuf,
    pub digest_blake3: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagexFileObservation {
    pub path: PathBuf,
    pub bytes_len: u64,
    pub digest_blake3: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StagexNegativeSmokeInventoryReport {
    pub format: &'static str,
    pub configured_source_digest_blake3: String,
    pub source_compile_count: u32,
    pub build_command_count: u32,
    pub smoke_command_count: u32,
    pub negative_exit_code: i32,
    pub outputs: Vec<StagexOutputReport>,
    pub protected_exec_enforced: bool,
    pub fallback_events: Vec<String>,
    pub non_claim: &'static str,
}

#[derive(Debug)]
pub enum StagexPlanError {
    SourceRecordNotFound,
    Materialization(String),
    Runtime(MesLibraryPlanError),
}

impl std::fmt::Display for StagexPlanError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SourceRecordNotFound => write!(formatter, "StageX source record was not found"),
            Self::Materialization(message) => write!(formatter, "StageX materialization failed: {message}"),
            Self::Runtime(error) => write!(formatter, "StageX runtime failed: {error}"),
        }
    }
}

impl std::error::Error for StagexPlanError {}

impl From<MesLibraryPlanError> for StagexPlanError {
    fn from(error: MesLibraryPlanError) -> Self {
        Self::Runtime(error)
    }
}

impl From<StagexBundleRuntimeError> for StagexPlanError {
    fn from(error: StagexBundleRuntimeError) -> Self {
        Self::Materialization(error.to_string())
    }
}

impl From<StagexRuntimeError> for StagexPlanError {
    fn from(error: StagexRuntimeError) -> Self {
        match error {
            StagexRuntimeError::Materialization(message) => Self::Materialization(message),
            StagexRuntimeError::Runtime(runtime) => Self::Runtime(runtime),
        }
    }
}

#[derive(Debug)]
pub enum StagexRuntimeError {
    Materialization(String),
    Runtime(MesLibraryPlanError),
}

impl std::fmt::Display for StagexRuntimeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Materialization(message) => write!(formatter, "StageX materialization failed: {message}"),
            Self::Runtime(error) => write!(formatter, "StageX runtime failed: {error}"),
        }
    }
}

impl std::error::Error for StagexRuntimeError {}

impl From<MesLibraryPlanError> for StagexRuntimeError {
    fn from(error: MesLibraryPlanError) -> Self {
        Self::Runtime(error)
    }
}

impl From<StagexPlanError> for StagexRuntimeError {
    fn from(error: StagexPlanError) -> Self {
        Self::Materialization(error.to_string())
    }
}

impl From<StagexBundleRuntimeError> for StagexRuntimeError {
    fn from(error: StagexBundleRuntimeError) -> Self {
        Self::Materialization(error.to_string())
    }
}

#[derive(Debug)]
pub enum StagexBundleRuntimeError {
    Bundle(crate::RunError),
    InvalidAuthority(String),
    Materialization(String),
    Runtime(MesLibraryPlanError),
}

impl std::fmt::Display for StagexBundleRuntimeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bundle(error) => write!(formatter, "reading StageX source bundle: {error}"),
            Self::InvalidAuthority(message) => write!(formatter, "invalid StageX source authority: {message}"),
            Self::Materialization(message) => write!(formatter, "materializing StageX source: {message}"),
            Self::Runtime(error) => write!(formatter, "StageX runtime failed: {error}"),
        }
    }
}

impl std::error::Error for StagexBundleRuntimeError {}

impl From<crate::RunError> for StagexBundleRuntimeError {
    fn from(error: crate::RunError) -> Self {
        Self::Bundle(error)
    }
}

impl From<MesLibraryPlanError> for StagexBundleRuntimeError {
    fn from(error: MesLibraryPlanError) -> Self {
        Self::Runtime(error)
    }
}

impl From<StagexRuntimeError> for StagexBundleRuntimeError {
    fn from(error: StagexRuntimeError) -> Self {
        match error {
            StagexRuntimeError::Materialization(message) => Self::Materialization(message),
            StagexRuntimeError::Runtime(runtime) => Self::Runtime(runtime),
        }
    }
}

#[derive(Debug)]
pub enum StagexBundleSourceError {
    Bundle(crate::RunError),
    InvalidAuthority(String),
    Materialization(String),
}

impl std::fmt::Display for StagexBundleSourceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bundle(error) => write!(formatter, "reading StageX source bundle: {error}"),
            Self::InvalidAuthority(message) => write!(formatter, "invalid StageX source authority: {message}"),
            Self::Materialization(message) => write!(formatter, "materializing StageX sources: {message}"),
        }
    }
}

impl std::error::Error for StagexBundleSourceError {}

impl From<crate::RunError> for StagexBundleSourceError {
    fn from(error: crate::RunError) -> Self {
        Self::Bundle(error)
    }
}

pub(crate) struct SourceFileCheckError(String);

pub(crate) trait SourceMaterializationError {
    fn materialization(message: String) -> Self;
    fn source_record_not_found() -> Self;
}

pub(crate) trait ExpectedOutputEntry {
    fn artifact_id(&self) -> &'static str;
    fn digest_blake3(&self) -> &'static str;
}

pub(crate) trait OutputReportEntry {
    fn artifact_id(&self) -> &str;
    fn digest_blake3(&self) -> &str;
    fn bytes_len(&self) -> u64;
}

pub(crate) trait OutputValidationError {
    fn materialization(message: String) -> Self;
}

impl ExpectedOutputEntry for StagexExpectedOutput {
    fn artifact_id(&self) -> &'static str {
        self.artifact_id
    }

    fn digest_blake3(&self) -> &'static str {
        self.digest_blake3
    }
}

impl OutputReportEntry for StagexOutputReport {
    fn artifact_id(&self) -> &str {
        &self.artifact_id
    }

    fn digest_blake3(&self) -> &str {
        &self.digest_blake3
    }

    fn bytes_len(&self) -> u64 {
        self.bytes_len
    }
}

impl OutputValidationError for StagexPlanError {
    fn materialization(message: String) -> Self {
        Self::Materialization(message)
    }
}

impl OutputValidationError for StagexRuntimeError {
    fn materialization(message: String) -> Self {
        Self::Materialization(message)
    }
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

impl_source_materialization_error!(StagexPlanError, crate::stagex_binutils::StagexBinutilsError);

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
) -> Result<(), StagexRuntimeError> {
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
        Ok(()) => Err(StagexRuntimeError::Materialization(unexpected_success_message.to_string())),
        Err(error) => Err(StagexRuntimeError::Runtime(error)),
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

#[derive(Clone, Copy)]
pub(crate) enum OutputCountCheck {
    None,
    LabelPrefix,
    ExpectedFirst,
}

#[derive(Clone, Copy)]
pub(crate) enum MissingOutputStyle {
    OutputIsMissing,
    OutputIsMissingColon,
    ReportLacks,
}

#[derive(Clone, Copy)]
pub(crate) enum OutputMismatchMode {
    FailFast {
        missing_style: MissingOutputStyle,
    },
    CollectAll {
        missing_style: Option<MissingOutputStyle>,
        separator: &'static str,
    },
}

#[derive(Clone, Copy)]
pub(crate) enum OutputPostCheck {
    OutputCountOnly,
    ObservedCountOnly,
    NonEmptyBytes,
    Blake3HexLen,
}

#[derive(Clone, Copy)]
pub(crate) struct ExpectedOutputsValidationSpec<'a> {
    pub(crate) label: &'a str,
    pub(crate) count_check: OutputCountCheck,
    pub(crate) mismatch_mode: OutputMismatchMode,
    pub(crate) post_check: OutputPostCheck,
}

impl<'a> ExpectedOutputsValidationSpec<'a> {
    pub(crate) const fn fail_fast_non_empty(label: &'a str) -> Self {
        Self {
            label,
            count_check: OutputCountCheck::LabelPrefix,
            mismatch_mode: OutputMismatchMode::FailFast {
                missing_style: MissingOutputStyle::OutputIsMissing,
            },
            post_check: OutputPostCheck::NonEmptyBytes,
        }
    }

    pub(crate) const fn fail_fast_blake3_hex(label: &'a str) -> Self {
        Self {
            label,
            count_check: OutputCountCheck::ExpectedFirst,
            mismatch_mode: OutputMismatchMode::FailFast {
                missing_style: MissingOutputStyle::OutputIsMissingColon,
            },
            post_check: OutputPostCheck::Blake3HexLen,
        }
    }

    pub(crate) const fn collect_report_lacks(label: &'a str) -> Self {
        Self::collect_missing_immediate(label, OutputCountCheck::None, MissingOutputStyle::ReportLacks)
    }

    pub(crate) const fn collect_missing_immediate(
        label: &'a str,
        count_check: OutputCountCheck,
        missing_style: MissingOutputStyle,
    ) -> Self {
        Self {
            label,
            count_check,
            mismatch_mode: OutputMismatchMode::CollectAll {
                missing_style: Some(missing_style),
                separator: ",",
            },
            post_check: OutputPostCheck::Blake3HexLen,
        }
    }

    pub(crate) const fn collect_map_mismatches(
        label: &'a str,
        count_check: OutputCountCheck,
        separator: &'static str,
        post_check: OutputPostCheck,
    ) -> Self {
        Self {
            label,
            count_check,
            mismatch_mode: OutputMismatchMode::CollectAll {
                missing_style: None,
                separator,
            },
            post_check,
        }
    }
}

fn missing_output_message(label: &str, artifact_id: &str, style: MissingOutputStyle) -> String {
    match style {
        MissingOutputStyle::OutputIsMissing => format!("{label} output {artifact_id} is missing"),
        MissingOutputStyle::OutputIsMissingColon => format!("{label} output is missing: {artifact_id}"),
        MissingOutputStyle::ReportLacks => format!("{label} report lacks {artifact_id}"),
    }
}

pub(crate) fn validate_expected_outputs<TExpected, TReport, E>(
    outputs: &[TReport],
    expected: &[TExpected],
    spec: ExpectedOutputsValidationSpec<'_>,
) -> Result<(), E>
where
    TExpected: ExpectedOutputEntry,
    TReport: OutputReportEntry,
    E: OutputValidationError,
{
    if outputs.len() != expected.len() {
        match spec.count_check {
            OutputCountCheck::None => {}
            OutputCountCheck::LabelPrefix => {
                return Err(E::materialization(format!(
                    "{} output count mismatch: expected {}, observed {}",
                    spec.label,
                    expected.len(),
                    outputs.len()
                )));
            }
            OutputCountCheck::ExpectedFirst => {
                return Err(E::materialization(format!(
                    "expected {} {} outputs, observed {}",
                    expected.len(),
                    spec.label,
                    outputs.len()
                )));
            }
        }
    }
    match spec.mismatch_mode {
        OutputMismatchMode::FailFast { missing_style } => {
            for item in expected {
                let observed =
                    outputs.iter().find(|output| output.artifact_id() == item.artifact_id()).ok_or_else(|| {
                        E::materialization(missing_output_message(spec.label, item.artifact_id(), missing_style))
                    })?;
                if observed.digest_blake3() != item.digest_blake3() {
                    return Err(E::materialization(format!(
                        "{} output {} BLAKE3 mismatch: expected {}, observed {}",
                        spec.label,
                        item.artifact_id(),
                        item.digest_blake3(),
                        observed.digest_blake3()
                    )));
                }
            }
        }
        OutputMismatchMode::CollectAll {
            missing_style,
            separator,
        } => {
            let mut mismatches = Vec::new();
            let mut observed_unique = 0usize;
            if let Some(style) = missing_style {
                for item in expected {
                    let observed =
                        outputs.iter().find(|output| output.artifact_id() == item.artifact_id()).ok_or_else(|| {
                            E::materialization(missing_output_message(spec.label, item.artifact_id(), style))
                        })?;
                    if observed.digest_blake3() != item.digest_blake3() {
                        mismatches.push(format!("{}={}", item.artifact_id(), observed.digest_blake3()));
                    }
                }
            } else {
                let observed = outputs
                    .iter()
                    .map(|output| (output.artifact_id(), output.digest_blake3()))
                    .collect::<BTreeMap<_, _>>();
                observed_unique = observed.len();
                for item in expected {
                    let actual = observed.get(item.artifact_id()).copied().unwrap_or("missing");
                    if actual != item.digest_blake3() {
                        mismatches.push(format!("{}={actual}", item.artifact_id()));
                    }
                }
            }
            if !mismatches.is_empty() {
                return Err(E::materialization(format!(
                    "{} output BLAKE3 mismatches: {}",
                    spec.label,
                    mismatches.join(separator)
                )));
            }
            if matches!(spec.post_check, OutputPostCheck::ObservedCountOnly) {
                assert_eq!(observed_unique, expected.len());
            }
        }
    }
    match spec.post_check {
        OutputPostCheck::OutputCountOnly => assert_eq!(outputs.len(), expected.len()),
        OutputPostCheck::ObservedCountOnly => {}
        OutputPostCheck::NonEmptyBytes => {
            assert_eq!(outputs.len(), expected.len());
            assert!(outputs.iter().all(|output| output.bytes_len() > 0));
        }
        OutputPostCheck::Blake3HexLen => {
            assert_eq!(outputs.len(), expected.len());
            assert!(outputs.iter().all(|output| output.digest_blake3().len() == blake3::OUT_LEN * 2));
        }
    }
    Ok(())
}
