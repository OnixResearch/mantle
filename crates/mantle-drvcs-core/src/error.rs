//! Typed fail-closed errors for the purely-functional VCS derivation core.

use alloc::string::String;
use core::fmt;

use serde::Deserialize;
use serde::Serialize;

/// All failure modes produced by tree validation, transform application,
/// derivation replay, and commutativity proving.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "error", rename_all = "snake_case")]
pub enum DrvcsError {
    /// A repository-relative path violated canonical path syntax or length bounds.
    InvalidPath { path: String, reason: String },
    /// A tree snapshot exceeded [`crate::MAX_TREE_FILES`].
    TreeTooManyFiles { count: usize, max: usize },
    /// A single file exceeded [`crate::MAX_FILE_BYTES`].
    FileTooLarge { path: String, size: usize, max: usize },
    /// A BLAKE3 digest string was not formatted as `"blake3:<64 lowercase hex>"`.
    InvalidDigest { field: String, value: String },
    /// A transform operation or derivation violated a structural precondition.
    InvalidOperation { reason: String },
    /// A derivation's `parent_tree_blake3` did not match the supplied base tree.
    ParentTreeMismatch { expected: String, actual: String },
    /// A transform required an existing file that was absent from the tree.
    MissingFile { path: String },
    /// A transform refused to overwrite an existing file.
    FileAlreadyExists { path: String },
    /// A content-addressed precondition did not match the existing file's BLAKE3 digest.
    ContentDigestMismatch {
        path: String,
        expected: String,
        actual: String,
    },
    /// A text-oriented transform encountered non-UTF-8 file bytes.
    NonUtf8File { path: String },
    /// Canonical JSON serialization for hashing failed.
    SerializationError { reason: String },
}

impl fmt::Display for DrvcsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPath { path, reason } => write!(f, "invalid path `{path}`: {reason}"),
            Self::TreeTooManyFiles { count, max } => {
                write!(f, "tree contains {count} files, exceeding max {max}")
            }
            Self::FileTooLarge { path, size, max } => {
                write!(f, "file `{path}` is {size} bytes, exceeding max {max}")
            }
            Self::InvalidDigest { field, value } => {
                write!(f, "invalid blake3 digest for `{field}`: `{value}`")
            }
            Self::InvalidOperation { reason } => write!(f, "invalid transform operation: {reason}"),
            Self::ParentTreeMismatch { expected, actual } => {
                write!(f, "parent tree mismatch: expected `{expected}`, actual `{actual}`")
            }
            Self::MissingFile { path } => write!(f, "missing required file `{path}`"),
            Self::FileAlreadyExists { path } => write!(f, "file already exists: `{path}`"),
            Self::ContentDigestMismatch { path, expected, actual } => {
                write!(f, "content digest mismatch for `{path}`: expected `{expected}`, actual `{actual}`")
            }
            Self::NonUtf8File { path } => write!(f, "file `{path}` is not valid UTF-8"),
            Self::SerializationError { reason } => write!(f, "canonical serialization error: {reason}"),
        }
    }
}

impl core::error::Error for DrvcsError {}
