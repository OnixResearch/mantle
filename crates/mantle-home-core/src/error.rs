//! Typed domain errors for `mantle-home-core`.

use alloc::string::String;
use core::fmt;

use serde::Deserialize;
use serde::Serialize;

/// Every validation, planning, CAS fence, and rollback failure produced by the pure core.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "kebab-case")]
pub enum HomeError {
    InvalidSchema {
        expected: String,
        actual: String,
    },
    UnsupportedVersion {
        expected: u32,
        actual: u32,
    },
    InvalidUser {
        value: String,
        reason: String,
    },
    InvalidHomeDir {
        value: String,
        reason: String,
    },
    InvalidRelativePath {
        field: String,
        path: String,
        reason: String,
    },
    InvalidAbsolutePath {
        field: String,
        path: String,
        reason: String,
    },
    OverlappingPaths {
        parent: String,
        child: String,
    },
    DuplicateTargetPath {
        path: String,
    },
    DuplicatePackageName {
        name: String,
    },
    InvalidIdentifier {
        field: String,
        value: String,
        reason: String,
    },
    InvalidUnitName {
        name: String,
        reason: String,
    },
    InvalidUnitContent {
        name: String,
        reason: String,
    },
    UnknownEnabledUnit {
        unit: String,
    },
    InvalidSystemdTarget {
        unit: String,
        target: String,
        reason: String,
    },
    DuplicateEnabledTarget {
        unit: String,
        target: String,
    },
    MissingFileSource {
        path: String,
    },
    AmbiguousFileSource {
        path: String,
    },
    InvalidPermissions {
        path: String,
        reason: String,
    },
    InvalidBlake3Hex {
        field: String,
        value: String,
    },
    ContentDigestMismatch {
        path: String,
        expected: String,
        actual: String,
    },
    UnknownReloadHook {
        path: String,
        hook: String,
    },
    ReloadHookRequiresReactive {
        path: String,
        hook: String,
    },
    InvalidReloadHookArgv {
        hook: String,
        reason: String,
    },
    InvalidPreflightWorkflow {
        path: String,
        reason: String,
    },
    BoundExceeded {
        field: String,
        limit: u32,
    },
    InvalidGenerationExpectation {
        value: String,
    },
    GenerationMismatch {
        expected: Option<u64>,
        actual: Option<u64>,
    },
    NoActiveGeneration,
    NoPreviousGeneration {
        active: u64,
    },
    GenerationNotFound {
        requested: u64,
    },
    InvalidLedger {
        reason: String,
    },
    MissingSourceContent {
        path: String,
        source_path: String,
    },
    InvalidManifestJson {
        reason: String,
    },
}

impl fmt::Display for HomeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(res) = fmt_schema_error(self, f) {
            return res;
        }
        fmt_plan_and_ledger_error(self, f)
    }
}

fn fmt_schema_error(err: &HomeError, f: &mut fmt::Formatter<'_>) -> Option<fmt::Result> {
    let result = match err {
        HomeError::InvalidSchema { expected, actual } => {
            write!(f, "invalid schema '{actual}': expected '{expected}'")
        }
        HomeError::UnsupportedVersion { expected, actual } => {
            write!(f, "unsupported manifest version {actual}: expected {expected}")
        }
        HomeError::InvalidUser { value, reason } => write!(f, "invalid user '{value}': {reason}"),
        HomeError::InvalidHomeDir { value, reason } => write!(f, "invalid home_dir '{value}': {reason}"),
        HomeError::InvalidRelativePath { field, path, reason } => {
            write!(f, "invalid relative path for {field} ('{path}'): {reason}")
        }
        HomeError::InvalidAbsolutePath { field, path, reason } => {
            write!(f, "invalid absolute path for {field} ('{path}'): {reason}")
        }
        HomeError::OverlappingPaths { parent, child } => {
            write!(f, "overlapping parent-child target paths: '{parent}' is an ancestor of '{child}'")
        }
        HomeError::DuplicateTargetPath { path } => {
            write!(f, "duplicate target path '{path}' across manifest sections")
        }
        HomeError::DuplicatePackageName { name } => write!(f, "duplicate package name '{name}'"),
        HomeError::InvalidIdentifier { field, value, reason } => {
            write!(f, "invalid {field} '{value}': {reason}")
        }
        HomeError::InvalidUnitName { name, reason } => write!(f, "invalid user unit '{name}': {reason}"),
        HomeError::InvalidUnitContent { name, reason } => {
            write!(f, "invalid content for user unit '{name}': {reason}")
        }
        HomeError::UnknownEnabledUnit { unit } => {
            write!(f, "enabled_user_units references undeclared user unit '{unit}'")
        }
        HomeError::InvalidSystemdTarget { unit, target, reason } => {
            write!(f, "invalid systemd target '{target}' for enabled unit '{unit}': {reason}")
        }
        HomeError::DuplicateEnabledTarget { unit, target } => {
            write!(f, "enabled_user_units for '{unit}' lists duplicate target '{target}'")
        }
        HomeError::MissingFileSource { path } => {
            write!(f, "file '{path}' must specify either 'source_path' or 'content'")
        }
        HomeError::AmbiguousFileSource { path } => {
            write!(f, "file '{path}' must not specify both 'source_path' and 'content'")
        }
        _ => return None,
    };
    Some(result)
}

fn fmt_plan_and_ledger_error(err: &HomeError, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match err {
        HomeError::InvalidPermissions { path, reason } => {
            write!(f, "invalid permissions for '{path}': {reason}")
        }
        HomeError::InvalidBlake3Hex { field, value } => {
            write!(f, "invalid BLAKE3 hex digest for {field}: '{value}'")
        }
        HomeError::ContentDigestMismatch { path, expected, actual } => {
            write!(f, "BLAKE3 mismatch for '{path}': expected {expected}, got {actual}")
        }
        HomeError::UnknownReloadHook { path, hook } => {
            write!(f, "file '{path}' references unknown reload_hook '{hook}'")
        }
        HomeError::ReloadHookRequiresReactive { path, hook } => {
            write!(f, "file '{path}' specifies reload_hook '{hook}' but only 'reactive' files may trigger reload hooks")
        }
        HomeError::InvalidReloadHookArgv { hook, reason } => {
            write!(f, "invalid reload_hook '{hook}': {reason}")
        }
        HomeError::InvalidPreflightWorkflow { path, reason } => {
            write!(f, "invalid preflight_workflow '{path}': {reason}")
        }
        HomeError::BoundExceeded { field, limit } => {
            write!(f, "{field} exceeds maximum bound of {limit}")
        }
        HomeError::InvalidGenerationExpectation { value } => {
            write!(f, "invalid --expect-generation '{value}': expected 'empty' or a positive integer")
        }
        HomeError::GenerationMismatch { expected, actual } => {
            write!(f, "generation CAS mismatch: expected {expected:?}, active {actual:?}")
        }
        HomeError::NoActiveGeneration => write!(f, "no active generation to roll back"),
        HomeError::NoPreviousGeneration { active } => {
            write!(f, "no previous generation exists before active generation {active}")
        }
        HomeError::GenerationNotFound { requested } => {
            write!(f, "generation {requested} not found in ledger")
        }
        HomeError::InvalidLedger { reason } => write!(f, "invalid home generation ledger: {reason}"),
        HomeError::MissingSourceContent { path, source_path } => {
            write!(f, "source_path '{source_path}' for file '{path}' was not found or unreadable")
        }
        HomeError::InvalidManifestJson { reason } => {
            write!(f, "invalid home manifest JSON: {reason}")
        }
        HomeError::InvalidSchema { .. }
        | HomeError::UnsupportedVersion { .. }
        | HomeError::InvalidUser { .. }
        | HomeError::InvalidHomeDir { .. }
        | HomeError::InvalidRelativePath { .. }
        | HomeError::InvalidAbsolutePath { .. }
        | HomeError::OverlappingPaths { .. }
        | HomeError::DuplicateTargetPath { .. }
        | HomeError::DuplicatePackageName { .. }
        | HomeError::InvalidIdentifier { .. }
        | HomeError::InvalidUnitName { .. }
        | HomeError::InvalidUnitContent { .. }
        | HomeError::UnknownEnabledUnit { .. }
        | HomeError::InvalidSystemdTarget { .. }
        | HomeError::DuplicateEnabledTarget { .. }
        | HomeError::MissingFileSource { .. }
        | HomeError::AmbiguousFileSource { .. } => Ok(()),
    }
}
