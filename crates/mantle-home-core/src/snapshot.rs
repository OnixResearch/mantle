//! Pure filesystem snapshot inputs supplied by the imperative shell to the planner.

use alloc::collections::BTreeMap;
use alloc::string::String;

use serde::Deserialize;
use serde::Serialize;

/// Observed live state of a single relative path under `$HOME`.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum FsEntryState {
    Absent,
    RegularFile {
        blake3: String,
        mode: u32,
    },
    Symlink {
        target: String,
        target_blake3: Option<String>,
    },
    Directory,
    SpecialFile,
    ParentNotDirectory {
        blocking_ancestor: String,
    },
}

/// Observed BLAKE3 digest and size of a `source_path` referenced by a manifest file entry.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceFileInfo {
    pub blake3: String,
    pub size_bytes: u64,
}

/// Pure, serializable snapshot of relevant `$HOME` target paths and `source_path` digests.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FsSnapshot {
    pub entries: BTreeMap<String, FsEntryState>,
    pub source_digests: BTreeMap<String, SourceFileInfo>,
}

impl FsSnapshot {
    /// Construct an empty filesystem snapshot.
    pub fn empty() -> Self {
        Self {
            entries: BTreeMap::new(),
            source_digests: BTreeMap::new(),
        }
    }

    /// Look up the observed state of a relative `$HOME` path, defaulting to `Absent`.
    pub fn entry_or_absent(&self, relative_path: &str) -> &FsEntryState {
        match self.entries.get(relative_path) {
            Some(state) => state,
            None => &FsEntryState::Absent,
        }
    }
}
