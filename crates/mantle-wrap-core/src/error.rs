//! Typed fail-closed error enum for `mantle-wrap-core`.

use alloc::string::String;
use core::fmt;

/// Every validation, DAG resolution, sealing, and verification failure in `mantle-wrap-core`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WrapCoreError {
    InvalidJson {
        reason: String,
    },
    InvalidSchema {
        expected: String,
        actual: String,
    },
    UnsupportedVersion {
        expected: u32,
        actual: u32,
    },
    InvalidToken {
        field: String,
        value: String,
        reason: String,
    },
    InvalidPath {
        field: String,
        path: String,
        reason: String,
    },
    InvalidEnvVar {
        field: String,
        name: String,
        reason: String,
    },
    InvalidEnvValue {
        name: String,
        reason: String,
    },
    InvalidPermissions {
        path: String,
        reason: String,
    },
    BoundExceeded {
        field: String,
        limit: u32,
    },
    DuplicateFlagId {
        id: String,
    },
    UnknownFlagEdge {
        from: String,
        target: String,
    },
    FlagCycle {
        remaining: String,
    },
    ConfigPathOverlap {
        first: String,
        second: String,
    },
    DuplicateCredentialEnvVar {
        env_var: String,
    },
    CredentialEnvConflict {
        env_var: String,
    },
    InvalidMantleBin {
        path: String,
        reason: String,
    },
    ShebangTooLong {
        length: u32,
        limit: u32,
    },
    InvalidSealedFormat {
        reason: String,
    },
    InvalidBlake3Hex {
        field: String,
        value: String,
    },
    DigestMismatch {
        expected: String,
        actual: String,
    },
    SerializationFailed {
        reason: String,
    },
}

impl fmt::Display for WrapCoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidJson { reason } => write!(f, "invalid wrapper JSON: {reason}"),
            Self::InvalidSchema { expected, actual } => {
                write!(f, "invalid schema '{actual}': expected '{expected}'")
            }
            Self::UnsupportedVersion { expected, actual } => {
                write!(f, "unsupported wrapper version {actual}: expected {expected}")
            }
            Self::InvalidToken { field, value, reason } => {
                write!(f, "invalid {field} '{value}': {reason}")
            }
            Self::InvalidPath { field, path, reason } => {
                write!(f, "invalid {field} path '{path}': {reason}")
            }
            Self::InvalidEnvVar { field, name, reason } => {
                write!(f, "invalid {field} environment variable '{name}': {reason}")
            }
            Self::InvalidEnvValue { name, reason } => {
                write!(f, "invalid environment value for '{name}': {reason}")
            }
            Self::InvalidPermissions { path, reason } => {
                write!(f, "invalid permissions for '{path}': {reason}")
            }
            Self::BoundExceeded { field, limit } => {
                write!(f, "{field} exceeds maximum limit of {limit}")
            }
            Self::DuplicateFlagId { id } => write!(f, "duplicate flag node id '{id}'"),
            Self::UnknownFlagEdge { from, target } => {
                write!(f, "flag node '{from}' references unknown target '{target}'")
            }
            Self::FlagCycle { remaining } => {
                write!(f, "cycle detected in wrapper flag DAG involving: {remaining}")
            }
            Self::ConfigPathOverlap { first, second } => {
                write!(f, "overlapping config file paths '{first}' and '{second}'")
            }
            Self::DuplicateCredentialEnvVar { env_var } => {
                write!(f, "duplicate credential env_var '{env_var}'")
            }
            Self::CredentialEnvConflict { env_var } => {
                write!(f, "credential env_var '{env_var}' must not also be set in static env")
            }
            Self::InvalidMantleBin { path, reason } => {
                write!(f, "invalid mantle_bin '{path}': {reason}")
            }
            Self::ShebangTooLong { length, limit } => {
                write!(f, "shebang line is {length} bytes, exceeding Linux BINPRM safety limit of {limit} bytes")
            }
            Self::InvalidSealedFormat { reason } => {
                write!(f, "invalid sealed wrapper format: {reason}")
            }
            Self::InvalidBlake3Hex { field, value } => {
                write!(f, "invalid BLAKE3 hex digest for {field}: '{value}'")
            }
            Self::DigestMismatch { expected, actual } => {
                write!(f, "sealed wrapper BLAKE3 digest mismatch: expected {expected}, found {actual}")
            }
            Self::SerializationFailed { reason } => {
                write!(f, "canonical wrapper serialization failed: {reason}")
            }
        }
    }
}

impl core::error::Error for WrapCoreError {}
