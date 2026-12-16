//! Sandboxed commit-derivation executor (`mantle.vcs.commit-derivation.v1`).
//!
//! Enforces Mantle's fail-closed sandbox boundary for source-tree commit
//! derivations across `HermeticRecipe`, `PijulResidual`, and `FodInference`
//! modes:
//! - Network isolation (`network_isolated = true`)
//! - Read-only materialized parent trees (`parents_read_only = true`)
//! - Isolated writable output tree (`output_tree_isolated = true`)
//! - Declared-only environment allowlist (`declared_only_env = true`)
//! - Zero ambient host filesystem escape (`allow_ambient_host_fs = false`)
//! - Canonical BLAKE3 output tree hashing via `crunch_store::hash_directory_on_disk`
//! - Equivocation-checked `drv_id -> tree_id` indexing via `CommitDerivationTreeIndex`
//! - Fixed-output (`expected_tree_id`) verification for `FodInference`
//! - Verified `CommitDerivationReceiptV1` emission via `crunch_attestation_core`

use std::collections::BTreeMap;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use crunch_attestation_core::CommitDerivationReceiptError;
use crunch_attestation_core::CommitDerivationReceiptInput;
use crunch_attestation_core::CommitDerivationReceiptV1;
use crunch_attestation_core::emit_commit_derivation_receipt;
use crunch_attestation_core::verify_commit_derivation_replay;
use crunch_store::CANONICAL_FILE_MODE_EXECUTABLE;
use crunch_store::CANONICAL_FILE_MODE_REGULAR;
use crunch_store::CanonicalSourceTree;
use crunch_store::CanonicalTreeError;
use crunch_store::CommitDerivationTreeIndex;
use crunch_store::MAX_CANONICAL_TREE_ENTRIES;
use crunch_store::MAX_DISK_WALK_DEPTH;
use crunch_store::SourceTreeEntry;
use crunch_store::SourceTreeEntryKind;
use crunch_store::TreeIndexRecordOutcome;
use crunch_store::hash_directory_on_disk;
use crunch_store::normalize_relative_path;
use crunch_store::normalize_source_tree;
use mantle_build_contract::CommitDerivationError;
use mantle_build_contract::CommitDerivationMode;
use mantle_build_contract::CommitDerivationV1;
use serde::Deserialize;
use serde::Serialize;

use crate::environment_policy::classify_denied_environment_variable;

/// Schema version for serialized commit-derivation sandbox policies.
pub const COMMIT_DERIVATION_SANDBOX_POLICY_SCHEMA: &str = "mantle.vcs.commit-derivation-sandbox-policy.v1";
/// Maximum declared environment variables admitted in a commit-derivation sandbox.
pub const MAX_COMMIT_DERIVATION_ENV_VARS: usize = 128;
/// Maximum byte length of a single declared environment variable key.
pub const MAX_COMMIT_DERIVATION_ENV_KEY_BYTES: usize = 128;
/// Maximum byte length of a single declared environment variable value.
pub const MAX_COMMIT_DERIVATION_ENV_VALUE_BYTES: usize = 8_192;
/// Maximum filesystem operations admitted in a single `LocalBoundedCommitExecutor` invocation.
pub const MAX_COMMIT_DERIVATION_OPS: usize = 4_096;
/// Default maximum output tree entries admitted by a commit-derivation sandbox.
pub const DEFAULT_MAX_COMMIT_OUTPUT_ENTRIES: u32 = MAX_CANONICAL_TREE_ENTRIES;

const POSIX_EXEC_MASK: u32 = 0o111;
#[cfg(unix)]
const READ_ONLY_REGULAR_MODE: u32 = 0o444;
#[cfg(unix)]
const READ_ONLY_EXEC_OR_DIR_MODE: u32 = 0o555;
#[cfg(unix)]
const OWNER_WRITABLE_DIR_MODE: u32 = 0o700;

/// Fail-closed sandbox policy governing commit-derivation execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitDerivationSandboxPolicy {
    pub network_isolated: bool,
    pub parents_read_only: bool,
    pub output_tree_isolated: bool,
    pub declared_only_env: bool,
    pub allow_ambient_host_fs: bool,
    pub declared_env: BTreeMap<String, String>,
    pub max_output_entries: u32,
}

impl Default for CommitDerivationSandboxPolicy {
    fn default() -> Self {
        Self::strict_default()
    }
}

impl CommitDerivationSandboxPolicy {
    /// Strict fail-closed default policy for commit derivations.
    #[must_use]
    pub fn strict_default() -> Self {
        Self {
            network_isolated: true,
            parents_read_only: true,
            output_tree_isolated: true,
            declared_only_env: true,
            allow_ambient_host_fs: false,
            declared_env: BTreeMap::new(),
            max_output_entries: DEFAULT_MAX_COMMIT_OUTPUT_ENTRIES,
        }
    }

    /// Add a declared environment variable to this policy allowlist.
    #[must_use]
    pub fn with_declared_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.declared_env.insert(key.into(), value.into());
        self
    }

    /// Validate all fail-closed sandbox invariants.
    // r[impl mantle.derive_vcs.sandbox]
    pub fn validate(&self) -> Result<(), CommitDerivationExecutionError> {
        if !self.network_isolated {
            return Err(CommitDerivationExecutionError::NetworkIsolationRequired);
        }
        if !self.parents_read_only {
            return Err(CommitDerivationExecutionError::ReadOnlyParentsRequired);
        }
        if !self.output_tree_isolated {
            return Err(CommitDerivationExecutionError::IsolatedOutputTreeRequired);
        }
        if !self.declared_only_env {
            return Err(CommitDerivationExecutionError::DeclaredOnlyEnvRequired);
        }
        if self.allow_ambient_host_fs {
            return Err(CommitDerivationExecutionError::AmbientHostFsForbidden);
        }
        if self.max_output_entries == 0 || self.max_output_entries > MAX_CANONICAL_TREE_ENTRIES {
            return Err(CommitDerivationExecutionError::InvalidOutputEntryLimit {
                configured: self.max_output_entries,
                max: MAX_CANONICAL_TREE_ENTRIES,
            });
        }
        validate_declared_env(&self.declared_env)?;
        debug_assert!(self.network_isolated);
        debug_assert!(self.parents_read_only);
        debug_assert!(!self.allow_ambient_host_fs);
        Ok(())
    }

    /// Construct deterministic Linux `bwrap` arguments realizing this sandbox policy.
    // r[impl mantle.derive_vcs.sandbox]
    pub fn build_bwrap_args(
        &self,
        context: &CommitDerivationSandboxContext<'_>,
        command: &[String],
    ) -> Result<Vec<String>, CommitDerivationExecutionError> {
        self.validate()?;
        if command.is_empty() || command.iter().any(|arg| arg.is_empty() || arg.as_bytes().contains(&0)) {
            return Err(CommitDerivationExecutionError::ExecutorFailed(
                "sandbox command must be non-empty and free of NUL bytes".to_string(),
            ));
        }

        let mut args = Vec::with_capacity(32);
        args.push("--unshare-all".to_string());
        args.push("--unshare-net".to_string());
        args.push("--die-with-parent".to_string());
        args.push("--new-session".to_string());
        args.push("--clearenv".to_string());

        for (key, value) in &self.declared_env {
            args.push("--setenv".to_string());
            args.push(key.clone());
            args.push(value.clone());
        }

        args.push("--tmpfs".to_string());
        args.push("/".to_string());
        args.push("--dir".to_string());
        args.push("/parents".to_string());
        args.push("--dir".to_string());
        args.push("/output".to_string());
        args.push("--dir".to_string());
        args.push("/work".to_string());

        for (parent_tree_id, mount_path) in context.parent_mounts {
            args.push("--ro-bind".to_string());
            args.push(mount_path.display().to_string());
            args.push(format!("/parents/{parent_tree_id}"));
        }

        args.push("--bind".to_string());
        args.push(context.output_dir.display().to_string());
        args.push("/output".to_string());

        args.push("--bind".to_string());
        args.push(context.work_dir.display().to_string());
        args.push("/work".to_string());

        args.push("--chdir".to_string());
        args.push("/work".to_string());
        args.push("--".to_string());
        args.extend(command.iter().cloned());
        Ok(args)
    }
}

/// Fail-closed execution, sandbox, FOD-pinning, index, and attestation errors.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CommitDerivationExecutionError {
    #[error("invalid commit derivation contract: {0}")]
    InvalidContract(#[from] CommitDerivationError),

    #[error("commit derivation sandbox requires network_isolated = true")]
    NetworkIsolationRequired,

    #[error("commit derivation sandbox requires parents_read_only = true")]
    ReadOnlyParentsRequired,

    #[error("commit derivation sandbox requires output_tree_isolated = true")]
    IsolatedOutputTreeRequired,

    #[error("commit derivation sandbox requires declared_only_env = true")]
    DeclaredOnlyEnvRequired,

    #[error("commit derivation sandbox forbids ambient host filesystem access")]
    AmbientHostFsForbidden,

    #[error("commit derivation sandbox max_output_entries {configured} is outside 1..={max}")]
    InvalidOutputEntryLimit { configured: u32, max: u32 },

    #[error("commit derivation sandbox declared_env count {count} exceeds limit {max}")]
    TooManyEnvironmentVariables { count: usize, max: usize },

    #[error("commit derivation sandbox invalid environment variable '{key}': {reason}")]
    InvalidEnvironmentVariable { key: String, reason: String },

    #[error("commit derivation sandbox denied environment variable '{key}' ({class})")]
    DeniedEnvironmentVariable { key: String, class: String },

    #[error("undeclared network access rejected by sandbox for endpoint '{endpoint}'")]
    UndeclaredNetworkAccess { endpoint: String },

    #[error("ambient host filesystem escape rejected: path '{path}' ({reason})")]
    AmbientHostFsEscape { path: String, reason: String },

    #[error("declared parent tree '{parent_tree_id}' was not provided for materialization")]
    MissingParentTree { parent_tree_id: String },

    #[error("parent tree digest mismatch: expected '{expected}', actual '{actual}'")]
    ParentTreeDigestMismatch { expected: String, actual: String },

    #[error("parent tree '{parent_tree_id}' entry '{path}' cannot be materialized without raw file bytes")]
    UnmaterializableParentEntry { parent_tree_id: String, path: String },

    #[error("read-only parent mount '{parent_tree_id}' was mutated during execution (observed '{actual_tree_id}')")]
    ReadOnlyParentMutated {
        parent_tree_id: String,
        actual_tree_id: String,
    },

    #[error("fod_inference output tree_id mismatch for drv '{drv_id}': expected '{expected_tree_id}', actual '{actual_tree_id}'")]
    FodTreeIdMismatch {
        drv_id: String,
        expected_tree_id: String,
        actual_tree_id: String,
    },

    #[error("drv_id equivocation rejected for '{drv_id}': existing tree '{existing_tree_id}', conflicting tree '{conflicting_tree_id}'")]
    DrvIdEquivocation {
        drv_id: String,
        existing_tree_id: String,
        conflicting_tree_id: String,
    },

    #[error("commit derivation output entry count {count} exceeds sandbox limit {limit}")]
    OutputEntryLimitExceeded { count: u64, limit: u32 },

    #[error("commit derivation canonical tree error: {0}")]
    CanonicalTree(#[from] CanonicalTreeError),

    #[error("commit derivation attestation error: {0}")]
    Attestation(#[from] CommitDerivationReceiptError),

    #[error("commit derivation executor failed: {0}")]
    ExecutorFailed(String),

    #[error("commit derivation sandbox I/O error: {0}")]
    Io(String),
}

/// Isolated workspace view supplied to a [`CommitDerivationExecutor`].
#[derive(Debug, Clone)]
pub struct CommitDerivationSandboxContext<'a> {
    pub drv_id: &'a str,
    pub derivation: &'a CommitDerivationV1,
    pub policy: &'a CommitDerivationSandboxPolicy,
    pub sandbox_root: &'a Path,
    pub parent_mounts: &'a BTreeMap<String, PathBuf>,
    pub output_dir: &'a Path,
    pub work_dir: &'a Path,
    pub env: &'a BTreeMap<String, String>,
}

impl CommitDerivationSandboxContext<'_> {
    /// Fail closed whenever network isolation is active (always true under strict policy).
    // r[impl mantle.derive_vcs.sandbox]
    pub fn check_network_access(&self, endpoint: &str) -> Result<(), CommitDerivationExecutionError> {
        if self.policy.network_isolated {
            return Err(CommitDerivationExecutionError::UndeclaredNetworkAccess {
                endpoint: endpoint.to_string(),
            });
        }
        Err(CommitDerivationExecutionError::NetworkIsolationRequired)
    }

    /// Look up an allowlisted environment variable; ambient host variables are never visible.
    #[must_use]
    pub fn declared_env(&self, key: &str) -> Option<&str> {
        self.env.get(key).map(String::as_str)
    }

    /// Resolve a relative path strictly inside the isolated writable `output_dir`.
    ///
    /// Rejects empty paths, absolute paths, `..` traversal, backslashes, NUL bytes,
    /// and traversal through existing symlinks.
    // r[impl mantle.derive_vcs.sandbox]
    pub fn resolve_output_path(&self, rel_path: &str) -> Result<PathBuf, CommitDerivationExecutionError> {
        resolve_bounded_child_path(self.output_dir, rel_path)
    }

    /// Resolve a relative path strictly inside a declared read-only parent tree mount.
    // r[impl mantle.derive_vcs.sandbox]
    pub fn resolve_parent_path(
        &self,
        parent_tree_id: &str,
        rel_path: &str,
    ) -> Result<PathBuf, CommitDerivationExecutionError> {
        let Some(parent_root) = self.parent_mounts.get(parent_tree_id) else {
            return Err(CommitDerivationExecutionError::MissingParentTree {
                parent_tree_id: parent_tree_id.to_string(),
            });
        };
        resolve_bounded_child_path(parent_root, rel_path)
    }

    /// Validate that an arbitrary filesystem path lies strictly inside the isolated sandbox
    /// (declared parent mounts, `output_dir`, or `work_dir`), rejecting any ambient host escape.
    // r[impl mantle.derive_vcs.sandbox]
    pub fn validate_sandbox_read_path(&self, path: &Path) -> Result<PathBuf, CommitDerivationExecutionError> {
        let raw_display = path.display().to_string();
        if path.as_os_str().is_empty() {
            return Err(CommitDerivationExecutionError::AmbientHostFsEscape {
                path: raw_display,
                reason: "empty path is not permitted".to_string(),
            });
        }
        if path.components().any(|component| matches!(component, Component::ParentDir)) {
            return Err(CommitDerivationExecutionError::AmbientHostFsEscape {
                path: raw_display,
                reason: "parent directory traversal '..' is forbidden".to_string(),
            });
        }
        if !path.is_absolute() {
            return Err(CommitDerivationExecutionError::AmbientHostFsEscape {
                path: raw_display,
                reason: "relative paths outside explicit sandbox resolvers are forbidden".to_string(),
            });
        }

        let canonical_root = std::fs::canonicalize(self.sandbox_root).map_err(|error| {
            CommitDerivationExecutionError::Io(format!("canonicalizing sandbox root: {error}"))
        })?;
        let canonical_target = std::fs::canonicalize(path).map_err(|_| {
            CommitDerivationExecutionError::AmbientHostFsEscape {
                path: raw_display.clone(),
                reason: "path escapes isolated sandbox or does not exist inside sandbox".to_string(),
            }
        })?;
        if !canonical_target.starts_with(&canonical_root) {
            return Err(CommitDerivationExecutionError::AmbientHostFsEscape {
                path: raw_display,
                reason: "resolved path escapes isolated sandbox root".to_string(),
            });
        }

        let mut allowed_roots: Vec<PathBuf> = Vec::with_capacity(self.parent_mounts.len().saturating_add(2));
        for mount in self.parent_mounts.values() {
            allowed_roots.push(std::fs::canonicalize(mount).map_err(|error| {
                CommitDerivationExecutionError::Io(format!("canonicalizing parent mount: {error}"))
            })?);
        }
        allowed_roots.push(std::fs::canonicalize(self.output_dir).map_err(|error| {
            CommitDerivationExecutionError::Io(format!("canonicalizing output_dir: {error}"))
        })?);
        allowed_roots.push(std::fs::canonicalize(self.work_dir).map_err(|error| {
            CommitDerivationExecutionError::Io(format!("canonicalizing work_dir: {error}"))
        })?);

        if !allowed_roots.iter().any(|allowed| canonical_target.starts_with(allowed)) {
            return Err(CommitDerivationExecutionError::AmbientHostFsEscape {
                path: raw_display,
                reason: "path is outside declared parent mounts, output_dir, and work_dir".to_string(),
            });
        }
        Ok(canonical_target)
    }
}

/// Injectable execution backend for sandboxed commit derivations.
pub trait CommitDerivationExecutor {
    fn execute(&self, context: &CommitDerivationSandboxContext<'_>) -> Result<(), CommitDerivationExecutionError>;
}

/// Deterministic filesystem operation executed by [`LocalBoundedCommitExecutor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalFilesystemOp {
    CopyParent {
        parent_tree_id: String,
    },
    WriteFile {
        rel_path: String,
        bytes: Vec<u8>,
        executable: bool,
    },
    RemoveFile {
        rel_path: String,
    },
    CreateDir {
        rel_path: String,
    },
    CreateSymlink {
        rel_path: String,
        target: String,
    },
    ReplaceText {
        rel_path: String,
        find: String,
        replace: String,
    },
    AttemptNetworkConnect {
        endpoint: String,
    },
    ReadExternalPath {
        path: PathBuf,
    },
}

/// Rootless local bounded filesystem executor for deterministic commit derivations and tests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalBoundedCommitExecutor {
    pub ops: Vec<LocalFilesystemOp>,
}

impl LocalBoundedCommitExecutor {
    #[must_use]
    pub fn new(ops: Vec<LocalFilesystemOp>) -> Self {
        Self { ops }
    }

    /// Build an executor that materializes a static slice of [`SourceTreeEntry`] records into `output_dir`.
    pub fn from_entries(entries: &[SourceTreeEntry]) -> Result<Self, CommitDerivationExecutionError> {
        let mut ops = Vec::with_capacity(entries.len());
        for entry in entries {
            match &entry.kind {
                SourceTreeEntryKind::File { bytes, mode_bits } => {
                    ops.push(LocalFilesystemOp::WriteFile {
                        rel_path: entry.path.clone(),
                        bytes: bytes.clone(),
                        executable: (*mode_bits & POSIX_EXEC_MASK) != 0,
                    });
                }
                SourceTreeEntryKind::FileDigest { .. } => {
                    return Err(CommitDerivationExecutionError::ExecutorFailed(format!(
                        "cannot materialize digest-only entry '{}' without raw bytes",
                        entry.path
                    )));
                }
                SourceTreeEntryKind::Symlink { target } => {
                    ops.push(LocalFilesystemOp::CreateSymlink {
                        rel_path: entry.path.clone(),
                        target: target.clone(),
                    });
                }
                SourceTreeEntryKind::Directory => {
                    ops.push(LocalFilesystemOp::CreateDir {
                        rel_path: entry.path.clone(),
                    });
                }
            }
        }
        Ok(Self { ops })
    }
}

impl CommitDerivationExecutor for LocalBoundedCommitExecutor {
    // r[impl mantle.derive_vcs.sandbox]
    fn execute(&self, context: &CommitDerivationSandboxContext<'_>) -> Result<(), CommitDerivationExecutionError> {
        if self.ops.len() > MAX_COMMIT_DERIVATION_OPS {
            return Err(CommitDerivationExecutionError::ExecutorFailed(format!(
                "local executor op count {} exceeds limit {MAX_COMMIT_DERIVATION_OPS}",
                self.ops.len()
            )));
        }

        for op in &self.ops {
            execute_local_op(context, op)?;
        }
        Ok(())
    }
}

/// Verified outcome of a sandboxed commit-derivation execution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitDerivationMaterialization {
    pub drv_id: String,
    pub tree_id: String,
    pub mode: CommitDerivationMode,
    pub canonical_tree: CanonicalSourceTree,
    pub index_outcome: TreeIndexRecordOutcome,
    pub receipt: CommitDerivationReceiptV1,
    pub receipt_digest: String,
}

/// Execute a commit derivation inside an isolated Mantle sandbox, normalize & hash
/// its canonical output tree, verify FOD pins, update `CommitDerivationTreeIndex`
/// (failing closed on equivocation), and emit a verified `CommitDerivationReceiptV1`.
// r[impl mantle.derive_vcs.sandbox]
// r[impl mantle.derive_vcs.fod]
// r[impl mantle.derive_vcs.attestation]
pub fn execute_commit_derivation(
    derivation: &CommitDerivationV1,
    parent_trees: &BTreeMap<String, Vec<SourceTreeEntry>>,
    policy: &CommitDerivationSandboxPolicy,
    executor: &dyn CommitDerivationExecutor,
    tree_index: &mut CommitDerivationTreeIndex,
) -> Result<CommitDerivationMaterialization, CommitDerivationExecutionError> {
    policy.validate()?;
    derivation.validate()?;
    let drv_id = derivation.drv_id()?;

    let workspace = SandboxWorkspace::create()?;
    let parent_mounts = materialize_read_only_parents(
        &workspace.parents_dir,
        &derivation.parent_tree_ids,
        parent_trees,
    )?;

    let context = CommitDerivationSandboxContext {
        drv_id: &drv_id,
        derivation,
        policy,
        sandbox_root: workspace.root_dir(),
        parent_mounts: &parent_mounts,
        output_dir: &workspace.output_dir,
        work_dir: &workspace.work_dir,
        env: &policy.declared_env,
    };

    executor.execute(&context)?;

    audit_output_tree_containment(&workspace.output_dir, policy.max_output_entries)?;
    verify_parent_mounts_unmodified(&parent_mounts)?;

    let canonical_tree = hash_directory_on_disk(&workspace.output_dir)?;
    let entry_count = u64::try_from(canonical_tree.entries.len()).unwrap_or(u64::MAX);
    if entry_count > u64::from(policy.max_output_entries) {
        return Err(CommitDerivationExecutionError::OutputEntryLimitExceeded {
            count: entry_count,
            limit: policy.max_output_entries,
        });
    }

    let tree_id = canonical_tree.tree_id.clone();
    verify_fod_output_pin(derivation, &drv_id, &tree_id)?;

    let index_outcome = record_tree_index_fail_closed(tree_index, &drv_id, &tree_id)?;
    let (receipt, receipt_digest) = emit_and_verify_receipt(derivation, &drv_id, &tree_id)?;

    debug_assert_eq!(receipt.drv_id, drv_id);
    debug_assert_eq!(receipt.tree_id, tree_id);
    Ok(CommitDerivationMaterialization {
        drv_id,
        tree_id,
        mode: derivation.mode,
        canonical_tree,
        index_outcome,
        receipt,
        receipt_digest,
    })
}

fn validate_declared_env(env: &BTreeMap<String, String>) -> Result<(), CommitDerivationExecutionError> {
    if env.len() > MAX_COMMIT_DERIVATION_ENV_VARS {
        return Err(CommitDerivationExecutionError::TooManyEnvironmentVariables {
            count: env.len(),
            max: MAX_COMMIT_DERIVATION_ENV_VARS,
        });
    }

    for (key, value) in env {
        if key.is_empty() || key.len() > MAX_COMMIT_DERIVATION_ENV_KEY_BYTES {
            return Err(CommitDerivationExecutionError::InvalidEnvironmentVariable {
                key: key.clone(),
                reason: format!("key length must be within 1..={MAX_COMMIT_DERIVATION_ENV_KEY_BYTES}"),
            });
        }
        let first_byte = key.as_bytes()[0];
        let valid_first = first_byte.is_ascii_alphabetic() || first_byte == b'_';
        let valid_rest = key.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_');
        if !valid_first || !valid_rest {
            return Err(CommitDerivationExecutionError::InvalidEnvironmentVariable {
                key: key.clone(),
                reason: "key must be a valid ASCII POSIX identifier".to_string(),
            });
        }
        if let Some(rejection) = classify_denied_environment_variable(key) {
            return Err(CommitDerivationExecutionError::DeniedEnvironmentVariable {
                key: key.clone(),
                class: rejection.class,
            });
        }
        if value.len() > MAX_COMMIT_DERIVATION_ENV_VALUE_BYTES {
            return Err(CommitDerivationExecutionError::InvalidEnvironmentVariable {
                key: key.clone(),
                reason: format!("value length exceeds {MAX_COMMIT_DERIVATION_ENV_VALUE_BYTES} bytes"),
            });
        }
        if value.as_bytes().contains(&0) {
            return Err(CommitDerivationExecutionError::InvalidEnvironmentVariable {
                key: key.clone(),
                reason: "value must not contain NUL bytes".to_string(),
            });
        }
    }
    Ok(())
}

struct SandboxWorkspace {
    root: tempfile::TempDir,
    parents_dir: PathBuf,
    output_dir: PathBuf,
    work_dir: PathBuf,
}

impl SandboxWorkspace {
    fn create() -> Result<Self, CommitDerivationExecutionError> {
        let root = tempfile::Builder::new()
            .prefix("mantle-commit-drv-")
            .tempdir()
            .map_err(|error| CommitDerivationExecutionError::Io(format!("creating sandbox tempdir: {error}")))?;
        let parents_dir = root.path().join("parents");
        let output_dir = root.path().join("output");
        let work_dir = root.path().join("work");
        for dir in [&parents_dir, &output_dir, &work_dir] {
            std::fs::create_dir_all(dir).map_err(|error| {
                CommitDerivationExecutionError::Io(format!("creating sandbox dir '{}': {error}", dir.display()))
            })?;
        }
        Ok(Self {
            root,
            parents_dir,
            output_dir,
            work_dir,
        })
    }

    fn root_dir(&self) -> &Path {
        self.root.path()
    }
}

impl Drop for SandboxWorkspace {
    fn drop(&mut self) {
        #[cfg(unix)]
        restore_writable_permissions_for_cleanup(&self.parents_dir);
    }
}

fn materialize_read_only_parents(
    parents_dir: &Path,
    declared_parent_ids: &[String],
    parent_trees: &BTreeMap<String, Vec<SourceTreeEntry>>,
) -> Result<BTreeMap<String, PathBuf>, CommitDerivationExecutionError> {
    let mut mounts = BTreeMap::new();
    for parent_tree_id in declared_parent_ids {
        let Some(entries) = parent_trees.get(parent_tree_id) else {
            return Err(CommitDerivationExecutionError::MissingParentTree {
                parent_tree_id: parent_tree_id.clone(),
            });
        };

        let canonical = normalize_source_tree(entries)?;
        if canonical.tree_id != *parent_tree_id {
            return Err(CommitDerivationExecutionError::ParentTreeDigestMismatch {
                expected: parent_tree_id.clone(),
                actual: canonical.tree_id,
            });
        }

        let mount_dir = parents_dir.join(parent_tree_id);
        std::fs::create_dir_all(&mount_dir).map_err(|error| {
            CommitDerivationExecutionError::Io(format!("creating parent mount '{}': {error}", mount_dir.display()))
        })?;

        for entry in entries {
            materialize_single_parent_entry(parent_tree_id, &mount_dir, entry)?;
        }

        lock_directory_read_only(&mount_dir)?;
        mounts.insert(parent_tree_id.clone(), mount_dir);
    }
    Ok(mounts)
}

fn materialize_single_parent_entry(
    parent_tree_id: &str,
    mount_dir: &Path,
    entry: &SourceTreeEntry,
) -> Result<(), CommitDerivationExecutionError> {
    let normalized = normalize_relative_path(&entry.path)?;
    let target_path = resolve_bounded_child_path(mount_dir, &normalized)?;
    match &entry.kind {
        SourceTreeEntryKind::File { bytes, mode_bits } => {
            ensure_parent_dirs(&target_path)?;
            std::fs::write(&target_path, bytes).map_err(|error| {
                CommitDerivationExecutionError::Io(format!("writing parent file '{}': {error}", target_path.display()))
            })?;
            set_canonical_file_mode(&target_path, (*mode_bits & POSIX_EXEC_MASK) != 0)?;
        }
        SourceTreeEntryKind::FileDigest { .. } => {
            return Err(CommitDerivationExecutionError::UnmaterializableParentEntry {
                parent_tree_id: parent_tree_id.to_string(),
                path: normalized,
            });
        }
        SourceTreeEntryKind::Symlink { target } => {
            validate_symlink_within_root(&normalized, target)?;
            ensure_parent_dirs(&target_path)?;
            create_symlink(&target_path, target)?;
        }
        SourceTreeEntryKind::Directory => {
            std::fs::create_dir_all(&target_path).map_err(|error| {
                CommitDerivationExecutionError::Io(format!("creating parent dir '{}': {error}", target_path.display()))
            })?;
        }
    }
    Ok(())
}

fn execute_local_op(
    context: &CommitDerivationSandboxContext<'_>,
    op: &LocalFilesystemOp,
) -> Result<(), CommitDerivationExecutionError> {
    match op {
        LocalFilesystemOp::CopyParent { parent_tree_id } => {
            let Some(parent_mount) = context.parent_mounts.get(parent_tree_id) else {
                return Err(CommitDerivationExecutionError::MissingParentTree {
                    parent_tree_id: parent_tree_id.clone(),
                });
            };
            copy_directory_into_output(parent_mount, context.output_dir)?;
        }
        LocalFilesystemOp::WriteFile {
            rel_path,
            bytes,
            executable,
        } => {
            let target = context.resolve_output_path(rel_path)?;
            ensure_parent_dirs(&target)?;
            remove_if_exists_non_dir(&target)?;
            std::fs::write(&target, bytes).map_err(|error| {
                CommitDerivationExecutionError::Io(format!("writing output file '{}': {error}", target.display()))
            })?;
            set_canonical_file_mode(&target, *executable)?;
        }
        LocalFilesystemOp::RemoveFile { rel_path } => {
            let target = context.resolve_output_path(rel_path)?;
            if std::fs::symlink_metadata(&target).is_ok() {
                std::fs::remove_file(&target).map_err(|error| {
                    CommitDerivationExecutionError::Io(format!("removing output file '{}': {error}", target.display()))
                })?;
            }
        }
        LocalFilesystemOp::CreateDir { rel_path } => {
            let target = context.resolve_output_path(rel_path)?;
            std::fs::create_dir_all(&target).map_err(|error| {
                CommitDerivationExecutionError::Io(format!("creating output dir '{}': {error}", target.display()))
            })?;
        }
        LocalFilesystemOp::CreateSymlink { rel_path, target } => {
            let normalized = normalize_and_guard_relative_path(rel_path)?;
            validate_symlink_within_root(&normalized, target)?;
            let link_path = context.resolve_output_path(&normalized)?;
            ensure_parent_dirs(&link_path)?;
            remove_if_exists_non_dir(&link_path)?;
            create_symlink(&link_path, target)?;
        }
        LocalFilesystemOp::ReplaceText {
            rel_path,
            find,
            replace,
        } => {
            let target = context.resolve_output_path(rel_path)?;
            let original = std::fs::read_to_string(&target).map_err(|error| {
                CommitDerivationExecutionError::Io(format!("reading output file '{}': {error}", target.display()))
            })?;
            if !original.contains(find.as_str()) {
                return Err(CommitDerivationExecutionError::ExecutorFailed(format!(
                    "replace pattern not found in '{rel_path}'"
                )));
            }
            let updated = original.replace(find.as_str(), replace.as_str());
            std::fs::write(&target, updated.as_bytes()).map_err(|error| {
                CommitDerivationExecutionError::Io(format!("writing updated file '{}': {error}", target.display()))
            })?;
        }
        LocalFilesystemOp::AttemptNetworkConnect { endpoint } => {
            context.check_network_access(endpoint)?;
        }
        LocalFilesystemOp::ReadExternalPath { path } => {
            let validated = context.validate_sandbox_read_path(path)?;
            let _bytes = std::fs::read(&validated).map_err(|error| {
                CommitDerivationExecutionError::Io(format!("reading validated path '{}': {error}", validated.display()))
            })?;
        }
    }
    Ok(())
}

fn copy_directory_into_output(source_root: &Path, output_root: &Path) -> Result<(), CommitDerivationExecutionError> {
    let mut stack: Vec<(PathBuf, String, u32)> = vec![(source_root.to_path_buf(), String::new(), 0_u32)];
    while let Some((current_dir, rel_prefix, depth)) = stack.pop() {
        if depth > MAX_DISK_WALK_DEPTH {
            return Err(CommitDerivationExecutionError::CanonicalTree(
                CanonicalTreeError::MaxDepthExceeded {
                    path: rel_prefix,
                    max_depth: MAX_DISK_WALK_DEPTH,
                },
            ));
        }

        let read_dir = std::fs::read_dir(&current_dir).map_err(|error| {
            CommitDerivationExecutionError::Io(format!("reading parent dir '{}': {error}", current_dir.display()))
        })?;
        let mut children: Vec<(String, PathBuf)> = Vec::new();
        for entry_res in read_dir {
            let entry = entry_res.map_err(|error| {
                CommitDerivationExecutionError::Io(format!("iterating parent dir '{}': {error}", current_dir.display()))
            })?;
            let name = entry.file_name().into_string().map_err(|_| {
                CommitDerivationExecutionError::Io("parent tree contains non-UTF-8 file name".to_string())
            })?;
            let rel_path = if rel_prefix.is_empty() {
                name
            } else {
                format!("{rel_prefix}/{name}")
            };
            children.push((rel_path, entry.path()));
        }
        children.sort_by(|left, right| left.0.cmp(&right.0));

        if children.is_empty() && !rel_prefix.is_empty() {
            let dest_dir = resolve_bounded_child_path(output_root, &rel_prefix)?;
            std::fs::create_dir_all(&dest_dir).map_err(|error| {
                CommitDerivationExecutionError::Io(format!("creating copied dir '{}': {error}", dest_dir.display()))
            })?;
        }

        for (rel_path, src_path) in children {
            let meta = std::fs::symlink_metadata(&src_path).map_err(|error| {
                CommitDerivationExecutionError::Io(format!("stat '{}': {error}", src_path.display()))
            })?;
            let file_type = meta.file_type();
            let dest_path = resolve_bounded_child_path(output_root, &rel_path)?;
            if file_type.is_symlink() {
                let target_os = std::fs::read_link(&src_path).map_err(|error| {
                    CommitDerivationExecutionError::Io(format!("read_link '{}': {error}", src_path.display()))
                })?;
                let target = target_os.into_os_string().into_string().map_err(|_| {
                    CommitDerivationExecutionError::Io("parent symlink target is not valid UTF-8".to_string())
                })?;
                validate_symlink_within_root(&rel_path, &target)?;
                ensure_parent_dirs(&dest_path)?;
                remove_if_exists_non_dir(&dest_path)?;
                create_symlink(&dest_path, &target)?;
            } else if file_type.is_file() {
                let bytes = std::fs::read(&src_path).map_err(|error| {
                    CommitDerivationExecutionError::Io(format!("reading parent file '{}': {error}", src_path.display()))
                })?;
                ensure_parent_dirs(&dest_path)?;
                remove_if_exists_non_dir(&dest_path)?;
                std::fs::write(&dest_path, bytes).map_err(|error| {
                    CommitDerivationExecutionError::Io(format!("writing copied file '{}': {error}", dest_path.display()))
                })?;
                let is_exec = is_executable_metadata(&meta);
                set_canonical_file_mode(&dest_path, is_exec)?;
            } else if file_type.is_dir() {
                stack.push((src_path, rel_path, depth.saturating_add(1)));
            } else {
                return Err(CommitDerivationExecutionError::Io(format!(
                    "unsupported special file in parent tree: '{}'",
                    src_path.display()
                )));
            }
        }
    }
    Ok(())
}

fn audit_output_tree_containment(
    output_root: &Path,
    max_entries: u32,
) -> Result<(), CommitDerivationExecutionError> {
    let mut visited_entries: u64 = 0;
    let mut stack: Vec<(PathBuf, String, u32)> = vec![(output_root.to_path_buf(), String::new(), 0_u32)];

    while let Some((current_dir, rel_prefix, depth)) = stack.pop() {
        if depth > MAX_DISK_WALK_DEPTH {
            return Err(CommitDerivationExecutionError::CanonicalTree(
                CanonicalTreeError::MaxDepthExceeded {
                    path: rel_prefix,
                    max_depth: MAX_DISK_WALK_DEPTH,
                },
            ));
        }

        let read_dir = std::fs::read_dir(&current_dir).map_err(|error| {
            CommitDerivationExecutionError::Io(format!("auditing output dir '{}': {error}", current_dir.display()))
        })?;
        for entry_res in read_dir {
            let entry = entry_res.map_err(|error| {
                CommitDerivationExecutionError::Io(format!(
                    "iterating output dir '{}': {error}",
                    current_dir.display()
                ))
            })?;
            let name = entry.file_name().into_string().map_err(|_| {
                CommitDerivationExecutionError::AmbientHostFsEscape {
                    path: entry.path().display().to_string(),
                    reason: "output entry name must be valid UTF-8".to_string(),
                }
            })?;
            let rel_path = if rel_prefix.is_empty() {
                name
            } else {
                format!("{rel_prefix}/{name}")
            };
            let normalized = normalize_and_guard_relative_path(&rel_path)?;
            let meta = std::fs::symlink_metadata(entry.path()).map_err(|error| {
                CommitDerivationExecutionError::Io(format!("stat output '{}': {error}", entry.path().display()))
            })?;
            let file_type = meta.file_type();
            if file_type.is_symlink() {
                visited_entries = visited_entries.saturating_add(1);
                if visited_entries > u64::from(max_entries) {
                    return Err(CommitDerivationExecutionError::OutputEntryLimitExceeded {
                        count: visited_entries,
                        limit: max_entries,
                    });
                }
                let target_os = std::fs::read_link(entry.path()).map_err(|error| {
                    CommitDerivationExecutionError::Io(format!("read_link output '{}': {error}", entry.path().display()))
                })?;
                let target = target_os.into_os_string().into_string().map_err(|_| {
                    CommitDerivationExecutionError::AmbientHostFsEscape {
                        path: normalized.clone(),
                        reason: "output symlink target must be valid UTF-8".to_string(),
                    }
                })?;
                validate_symlink_within_root(&normalized, &target)?;
            } else if file_type.is_file() {
                visited_entries = visited_entries.saturating_add(1);
                if visited_entries > u64::from(max_entries) {
                    return Err(CommitDerivationExecutionError::OutputEntryLimitExceeded {
                        count: visited_entries,
                        limit: max_entries,
                    });
                }
            } else if file_type.is_dir() {
                stack.push((entry.path(), normalized, depth.saturating_add(1)));
            } else {
                return Err(CommitDerivationExecutionError::AmbientHostFsEscape {
                    path: normalized,
                    reason: "special filesystem node is forbidden in commit output tree".to_string(),
                });
            }
        }
    }
    Ok(())
}

fn verify_parent_mounts_unmodified(
    parent_mounts: &BTreeMap<String, PathBuf>,
) -> Result<(), CommitDerivationExecutionError> {
    for (expected_tree_id, mount_path) in parent_mounts {
        let observed = hash_directory_on_disk(mount_path)?;
        if observed.tree_id != *expected_tree_id {
            return Err(CommitDerivationExecutionError::ReadOnlyParentMutated {
                parent_tree_id: expected_tree_id.clone(),
                actual_tree_id: observed.tree_id,
            });
        }
    }
    Ok(())
}

fn verify_fod_output_pin(
    derivation: &CommitDerivationV1,
    drv_id: &str,
    realized_tree_id: &str,
) -> Result<(), CommitDerivationExecutionError> {
    if derivation.mode != CommitDerivationMode::FodInference {
        return Ok(());
    }
    let Some(fod) = &derivation.fod_provenance else {
        return Err(CommitDerivationExecutionError::InvalidContract(
            CommitDerivationError::UnpinnedFodInference,
        ));
    };
    if realized_tree_id != fod.expected_tree_id {
        return Err(CommitDerivationExecutionError::FodTreeIdMismatch {
            drv_id: drv_id.to_string(),
            expected_tree_id: fod.expected_tree_id.clone(),
            actual_tree_id: realized_tree_id.to_string(),
        });
    }
    Ok(())
}

fn record_tree_index_fail_closed(
    tree_index: &mut CommitDerivationTreeIndex,
    drv_id: &str,
    tree_id: &str,
) -> Result<TreeIndexRecordOutcome, CommitDerivationExecutionError> {
    tree_index.record(drv_id, tree_id).map_err(|error| match error {
        CanonicalTreeError::Equivocation {
            drv_id,
            existing_tree_id,
            conflicting_tree_id,
        } => CommitDerivationExecutionError::DrvIdEquivocation {
            drv_id,
            existing_tree_id,
            conflicting_tree_id,
        },
        other => CommitDerivationExecutionError::CanonicalTree(other),
    })
}

fn emit_and_verify_receipt(
    derivation: &CommitDerivationV1,
    drv_id: &str,
    tree_id: &str,
) -> Result<(CommitDerivationReceiptV1, String), CommitDerivationExecutionError> {
    let expected_tree_id = derivation
        .fod_provenance
        .as_ref()
        .map(|fod| fod.expected_tree_id.clone());
    let receipt_input = CommitDerivationReceiptInput {
        drv_id: drv_id.to_string(),
        tree_id: tree_id.to_string(),
        mode: to_attestation_mode(derivation.mode),
        recipe_digest: derivation.recipe_digest.clone(),
        tool_closure_digest: derivation.tool_closure_digest.clone(),
        expected_tree_id,
    };
    let receipt = emit_commit_derivation_receipt(&receipt_input)?;
    let verified = verify_commit_derivation_replay(&receipt, drv_id, tree_id)?;
    Ok((receipt, verified.to_hex()))
}

const fn to_attestation_mode(mode: CommitDerivationMode) -> crunch_attestation_core::CommitDerivationMode {
    match mode {
        CommitDerivationMode::HermeticRecipe => crunch_attestation_core::CommitDerivationMode::HermeticRecipe,
        CommitDerivationMode::PijulResidual => crunch_attestation_core::CommitDerivationMode::PijulResidual,
        CommitDerivationMode::FodInference => crunch_attestation_core::CommitDerivationMode::FodInference,
    }
}

fn normalize_and_guard_relative_path(raw_path: &str) -> Result<String, CommitDerivationExecutionError> {
    normalize_relative_path(raw_path).map_err(|error| match error {
        CanonicalTreeError::AbsolutePath { path } => CommitDerivationExecutionError::AmbientHostFsEscape {
            path,
            reason: "absolute path escapes isolated tree".to_string(),
        },
        CanonicalTreeError::PathTraversal { path } => CommitDerivationExecutionError::AmbientHostFsEscape {
            path,
            reason: "parent traversal '..' escapes isolated tree".to_string(),
        },
        other => CommitDerivationExecutionError::CanonicalTree(other),
    })
}

fn resolve_bounded_child_path(root: &Path, rel_path: &str) -> Result<PathBuf, CommitDerivationExecutionError> {
    let normalized = normalize_and_guard_relative_path(rel_path)?;
    let mut current = root.to_path_buf();
    let segments: Vec<&str> = normalized.split('/').collect();
    for (index, segment) in segments.iter().enumerate() {
        current.push(segment);
        let is_intermediate = index.saturating_add(1) < segments.len();
        if is_intermediate
            && let Ok(meta) = std::fs::symlink_metadata(&current)
            && meta.file_type().is_symlink()
        {
            return Err(CommitDerivationExecutionError::AmbientHostFsEscape {
                path: rel_path.to_string(),
                reason: "traversing through a symbolic link inside sandbox is forbidden".to_string(),
            });
        }
    }
    Ok(current)
}

fn validate_symlink_within_root(entry_rel_path: &str, target: &str) -> Result<(), CommitDerivationExecutionError> {
    if target.is_empty() {
        return Err(CommitDerivationExecutionError::CanonicalTree(
            CanonicalTreeError::EmptySymlinkTarget {
                path: entry_rel_path.to_string(),
            },
        ));
    }
    if target.as_bytes().contains(&0) {
        return Err(CommitDerivationExecutionError::AmbientHostFsEscape {
            path: entry_rel_path.to_string(),
            reason: "symlink target contains NUL byte".to_string(),
        });
    }
    if target.starts_with('/') {
        return Err(CommitDerivationExecutionError::AmbientHostFsEscape {
            path: entry_rel_path.to_string(),
            reason: format!("absolute symlink target '{target}' escapes isolated tree"),
        });
    }

    let mut depth = entry_rel_path.split('/').count().saturating_sub(1);
    for segment in target.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            if depth == 0 {
                return Err(CommitDerivationExecutionError::AmbientHostFsEscape {
                    path: entry_rel_path.to_string(),
                    reason: format!("relative symlink target '{target}' escapes isolated tree"),
                });
            }
            depth = depth.saturating_sub(1);
        } else {
            depth = depth.saturating_add(1);
        }
    }
    Ok(())
}

fn ensure_parent_dirs(path: &Path) -> Result<(), CommitDerivationExecutionError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| {
            CommitDerivationExecutionError::Io(format!("creating parent dir '{}': {error}", parent.display()))
        })?;
    }
    Ok(())
}

fn remove_if_exists_non_dir(path: &Path) -> Result<(), CommitDerivationExecutionError> {
    if let Ok(meta) = std::fs::symlink_metadata(path)
        && !meta.file_type().is_dir()
    {
        std::fs::remove_file(path).map_err(|error| {
            CommitDerivationExecutionError::Io(format!("replacing existing file '{}': {error}", path.display()))
        })?;
    }
    Ok(())
}

#[cfg(unix)]
fn create_symlink(link_path: &Path, target: &str) -> Result<(), CommitDerivationExecutionError> {
    std::os::unix::fs::symlink(target, link_path).map_err(|error| {
        CommitDerivationExecutionError::Io(format!(
            "creating symlink '{}' -> '{target}': {error}",
            link_path.display()
        ))
    })
}

#[cfg(not(unix))]
fn create_symlink(link_path: &Path, _target: &str) -> Result<(), CommitDerivationExecutionError> {
    Err(CommitDerivationExecutionError::Io(format!(
        "symlinks are not supported on this platform for '{}'",
        link_path.display()
    )))
}

#[cfg(unix)]
fn set_canonical_file_mode(path: &Path, executable: bool) -> Result<(), CommitDerivationExecutionError> {
    use std::os::unix::fs::PermissionsExt;
    let mode = if executable {
        CANONICAL_FILE_MODE_EXECUTABLE
    } else {
        CANONICAL_FILE_MODE_REGULAR
    };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).map_err(|error| {
        CommitDerivationExecutionError::Io(format!("setting permissions on '{}': {error}", path.display()))
    })
}

#[cfg(not(unix))]
fn set_canonical_file_mode(_path: &Path, _executable: bool) -> Result<(), CommitDerivationExecutionError> {
    Ok(())
}

#[cfg(unix)]
fn is_executable_metadata(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    (meta.permissions().mode() & POSIX_EXEC_MASK) != 0
}

#[cfg(not(unix))]
fn is_executable_metadata(_meta: &std::fs::Metadata) -> bool {
    false
}

#[cfg(unix)]
fn lock_directory_read_only(root: &Path) -> Result<(), CommitDerivationExecutionError> {
    use std::os::unix::fs::PermissionsExt;

    let mut dirs_to_lock: Vec<PathBuf> = Vec::new();
    let mut stack: Vec<(PathBuf, u32)> = vec![(root.to_path_buf(), 0_u32)];

    while let Some((dir, depth)) = stack.pop() {
        if depth > MAX_DISK_WALK_DEPTH {
            return Err(CommitDerivationExecutionError::CanonicalTree(
                CanonicalTreeError::MaxDepthExceeded {
                    path: dir.display().to_string(),
                    max_depth: MAX_DISK_WALK_DEPTH,
                },
            ));
        }
        dirs_to_lock.push(dir.clone());
        let entries = std::fs::read_dir(&dir).map_err(|error| {
            CommitDerivationExecutionError::Io(format!("reading parent dir '{}' for chmod: {error}", dir.display()))
        })?;
        for entry_res in entries {
            let entry = entry_res.map_err(|error| {
                CommitDerivationExecutionError::Io(format!("iterating '{}' for chmod: {error}", dir.display()))
            })?;
            let path = entry.path();
            let meta = std::fs::symlink_metadata(&path).map_err(|error| {
                CommitDerivationExecutionError::Io(format!("stat '{}' for chmod: {error}", path.display()))
            })?;
            let file_type = meta.file_type();
            if file_type.is_symlink() {
                continue;
            }
            if file_type.is_dir() {
                stack.push((path, depth.saturating_add(1)));
            } else if file_type.is_file() {
                let ro_mode = if is_executable_metadata(&meta) {
                    READ_ONLY_EXEC_OR_DIR_MODE
                } else {
                    READ_ONLY_REGULAR_MODE
                };
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(ro_mode)).map_err(|error| {
                    CommitDerivationExecutionError::Io(format!("locking file '{}' read-only: {error}", path.display()))
                })?;
            }
        }
    }

    // Lock directories deepest-first so children are chmodded before parents lose write permission.
    for dir in dirs_to_lock.into_iter().rev() {
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(READ_ONLY_EXEC_OR_DIR_MODE)).map_err(
            |error| {
                CommitDerivationExecutionError::Io(format!("locking directory '{}' read-only: {error}", dir.display()))
            },
        )?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn lock_directory_read_only(_root: &Path) -> Result<(), CommitDerivationExecutionError> {
    Ok(())
}

#[cfg(unix)]
fn restore_writable_permissions_for_cleanup(root: &Path) {
    use std::os::unix::fs::PermissionsExt;

    if !root.exists() {
        return;
    }
    let mut stack: Vec<(PathBuf, u32)> = vec![(root.to_path_buf(), 0_u32)];
    while let Some((dir, depth)) = stack.pop() {
        if depth > MAX_DISK_WALK_DEPTH {
            continue;
        }
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(OWNER_WRITABLE_DIR_MODE));
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_dir() {
                stack.push((path, depth.saturating_add(1)));
            } else if meta.file_type().is_file() {
                let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(CANONICAL_FILE_MODE_REGULAR));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use crunch_attestation_core::verify_commit_derivation_receipt;
    use mantle_build_contract::COMMIT_DERIVATION_SCHEMA_V1;
    use mantle_build_contract::FodInferenceProvenance;

    use super::*;

    fn hex_of(ch: char) -> String {
        ch.to_string().repeat(64)
    }

    fn base_parent_entries() -> Vec<SourceTreeEntry> {
        vec![
            SourceTreeEntry::file("src/lib.rs", b"pub fn greeting() -> &'static str { \"hello\" }\n", 0o644),
            SourceTreeEntry::file("scripts/check.sh", b"#!/bin/sh\nexit 0\n", 0o755),
            SourceTreeEntry::symlink("docs/current", "src/lib.rs"),
        ]
    }

    fn register_parent(entries: Vec<SourceTreeEntry>) -> (String, BTreeMap<String, Vec<SourceTreeEntry>>) {
        let canonical = normalize_source_tree(&entries).expect("parent tree must normalize");
        let mut map = BTreeMap::new();
        map.insert(canonical.tree_id.clone(), entries);
        (canonical.tree_id, map)
    }

    fn make_derivation(parent_tree_ids: Vec<String>, mode: CommitDerivationMode) -> CommitDerivationV1 {
        CommitDerivationV1 {
            schema_version: COMMIT_DERIVATION_SCHEMA_V1.to_string(),
            parent_tree_ids,
            mode,
            recipe_digest: hex_of('2'),
            tool_closure_digest: hex_of('3'),
            fod_provenance: None,
        }
    }

    // r[verify mantle.derive_vcs.sandbox]
    // r[verify mantle.derive_vcs.attestation]
    #[test]
    fn hermetic_recipe_executes_end_to_end_verifies_receipt_and_is_idempotent() {
        let (parent_id, parents) = register_parent(base_parent_entries());
        let derivation = make_derivation(vec![parent_id.clone()], CommitDerivationMode::HermeticRecipe);
        let policy = CommitDerivationSandboxPolicy::strict_default().with_declared_env("MANTLE_RECIPE_MODE", "strict");
        let executor = LocalBoundedCommitExecutor::new(vec![
            LocalFilesystemOp::CopyParent {
                parent_tree_id: parent_id,
            },
            LocalFilesystemOp::ReplaceText {
                rel_path: "src/lib.rs".to_string(),
                find: "\"hello\"".to_string(),
                replace: "\"derived\"".to_string(),
            },
            LocalFilesystemOp::WriteFile {
                rel_path: "generated/manifest.txt".to_string(),
                bytes: b"version=1\n".to_vec(),
                executable: false,
            },
        ]);

        let mut index = CommitDerivationTreeIndex::new();
        let first = execute_commit_derivation(&derivation, &parents, &policy, &executor, &mut index)
            .expect("hermetic derivation must succeed");
        assert_eq!(first.mode, CommitDerivationMode::HermeticRecipe);
        assert_eq!(first.index_outcome, TreeIndexRecordOutcome::Inserted);
        assert_eq!(
            index.tree_id_for_drv(&first.drv_id).expect("index lookup"),
            Some(first.tree_id.as_str())
        );

        let verified_digest = verify_commit_derivation_receipt(&first.receipt).expect("receipt must verify");
        assert_eq!(verified_digest.to_hex(), first.receipt_digest);
        assert_eq!(first.receipt.drv_id, first.drv_id);
        assert_eq!(first.receipt.tree_id, first.tree_id);
        assert_eq!(
            first.receipt.mode,
            crunch_attestation_core::CommitDerivationMode::HermeticRecipe
        );
        assert_eq!(first.receipt.expected_tree_id, None);

        // Idempotent replay produces identical drv_id, tree_id, and receipt_digest.
        let second = execute_commit_derivation(&derivation, &parents, &policy, &executor, &mut index)
            .expect("idempotent repeat must succeed");
        assert_eq!(second.drv_id, first.drv_id);
        assert_eq!(second.tree_id, first.tree_id);
        assert_eq!(second.receipt, first.receipt);
        assert_eq!(second.receipt_digest, first.receipt_digest);
        assert_eq!(second.index_outcome, TreeIndexRecordOutcome::AlreadyRecorded);
    }

    // r[verify mantle.derive_vcs.sandbox]
    // r[verify mantle.derive_vcs.attestation]
    #[test]
    fn pijul_residual_executes_updates_index_and_emits_verified_receipt() {
        let (parent_id, parents) = register_parent(base_parent_entries());
        let derivation = make_derivation(vec![parent_id.clone()], CommitDerivationMode::PijulResidual);
        let policy = CommitDerivationSandboxPolicy::strict_default();
        let executor = LocalBoundedCommitExecutor::new(vec![
            LocalFilesystemOp::CopyParent {
                parent_tree_id: parent_id,
            },
            LocalFilesystemOp::WriteFile {
                rel_path: "patches/residual.patch".to_string(),
                bytes: b"+pub const PATCHED: bool = true;\n".to_vec(),
                executable: false,
            },
            LocalFilesystemOp::CreateDir {
                rel_path: "empty_residual_dir".to_string(),
            },
        ]);

        let mut index = CommitDerivationTreeIndex::new();
        let outcome = execute_commit_derivation(&derivation, &parents, &policy, &executor, &mut index)
            .expect("pijul_residual execution must succeed");

        assert_eq!(outcome.mode, CommitDerivationMode::PijulResidual);
        assert_eq!(outcome.index_outcome, TreeIndexRecordOutcome::Inserted);
        assert_eq!(
            index.drvs_for_tree(&outcome.tree_id).expect("reverse lookup"),
            vec![outcome.drv_id.clone()]
        );
        assert_eq!(
            outcome.receipt.mode,
            crunch_attestation_core::CommitDerivationMode::PijulResidual
        );
        assert!(outcome.receipt.verify_replay(&outcome.drv_id, &outcome.tree_id).is_ok());
    }

    // r[verify mantle.derive_vcs.fod]
    // r[verify mantle.derive_vcs.attestation]
    #[test]
    fn fod_inference_passes_when_tree_matches_expected_and_fails_closed_on_mismatch_or_unpinned() {
        let (parent_id, parents) = register_parent(base_parent_entries());
        let expected_entries = vec![
            SourceTreeEntry::file("src/lib.rs", b"pub fn generated_by_llm() -> u32 { 7 }\n", 0o644),
            SourceTreeEntry::file("README.md", b"# FOD Output\n", 0o644),
        ];
        let expected_tree = normalize_source_tree(&expected_entries).expect("expected FOD tree");

        let mut sampler_params = BTreeMap::new();
        sampler_params.insert("temperature".to_string(), "0.0".to_string());
        let mut fod_derivation = make_derivation(vec![parent_id], CommitDerivationMode::FodInference);
        fod_derivation.fod_provenance = Some(FodInferenceProvenance {
            expected_tree_id: expected_tree.tree_id.clone(),
            prompt_digest: hex_of('a'),
            model_weights_blake3: hex_of('b'),
            sampler_params,
            seed: 1337,
        });

        let policy = CommitDerivationSandboxPolicy::strict_default();
        let matching_executor = LocalBoundedCommitExecutor::from_entries(&expected_entries).expect("matching executor");
        let mut index = CommitDerivationTreeIndex::new();

        // Matching FOD output succeeds and binds expected_tree_id on the receipt.
        let ok = execute_commit_derivation(&fod_derivation, &parents, &policy, &matching_executor, &mut index)
            .expect("matching FOD inference must pass");
        assert_eq!(ok.tree_id, expected_tree.tree_id);
        assert_eq!(ok.receipt.expected_tree_id, Some(expected_tree.tree_id.clone()));
        assert_eq!(
            ok.receipt.mode,
            crunch_attestation_core::CommitDerivationMode::FodInference
        );
        assert!(ok.receipt.verify().is_ok());

        // Mismatched realized output fails closed and does NOT pollute a fresh index.
        let drifted_entries = vec![
            SourceTreeEntry::file("src/lib.rs", b"pub fn generated_by_llm() -> u32 { 8 }\n", 0o644),
            SourceTreeEntry::file("README.md", b"# FOD Output\n", 0o644),
        ];
        let drifted_tree = normalize_source_tree(&drifted_entries).expect("drifted tree");
        let drifted_executor = LocalBoundedCommitExecutor::from_entries(&drifted_entries).expect("drifted executor");
        let mut fresh_index = CommitDerivationTreeIndex::new();
        let err = execute_commit_derivation(&fod_derivation, &parents, &policy, &drifted_executor, &mut fresh_index)
            .expect_err("mismatched FOD tree_id must fail closed");
        assert_eq!(
            err,
            CommitDerivationExecutionError::FodTreeIdMismatch {
                drv_id: fod_derivation.drv_id().expect("drv_id"),
                expected_tree_id: expected_tree.tree_id,
                actual_tree_id: drifted_tree.tree_id,
            }
        );
        assert!(fresh_index.is_empty());

        // Unpinned FOD (missing provenance or empty expected_tree_id) fails closed before execution.
        let mut unpinned = fod_derivation.clone();
        unpinned.fod_provenance = None;
        assert_eq!(
            execute_commit_derivation(&unpinned, &parents, &policy, &matching_executor, &mut fresh_index)
                .expect_err("unpinned FOD must fail closed"),
            CommitDerivationExecutionError::InvalidContract(CommitDerivationError::UnpinnedFodInference)
        );

        let mut empty_pin = fod_derivation;
        if let Some(fod) = &mut empty_pin.fod_provenance {
            fod.expected_tree_id.clear();
        }
        assert_eq!(
            execute_commit_derivation(&empty_pin, &parents, &policy, &matching_executor, &mut fresh_index)
                .expect_err("empty expected_tree_id must fail closed"),
            CommitDerivationExecutionError::InvalidContract(CommitDerivationError::UnpinnedFodInference)
        );
    }

    // r[verify mantle.derive_vcs.sandbox]
    #[test]
    fn undeclared_network_access_and_disabled_sandbox_isolation_fail_closed() {
        let (parent_id, parents) = register_parent(base_parent_entries());
        let derivation = make_derivation(vec![parent_id], CommitDerivationMode::HermeticRecipe);
        let mut index = CommitDerivationTreeIndex::new();

        // Attempting network access inside strict sandbox fails closed.
        let strict_policy = CommitDerivationSandboxPolicy::strict_default();
        let net_executor = LocalBoundedCommitExecutor::new(vec![LocalFilesystemOp::AttemptNetworkConnect {
            endpoint: "https://example.invalid/fetch".to_string(),
        }]);
        assert_eq!(
            execute_commit_derivation(&derivation, &parents, &strict_policy, &net_executor, &mut index)
                .expect_err("undeclared network access must fail closed"),
            CommitDerivationExecutionError::UndeclaredNetworkAccess {
                endpoint: "https://example.invalid/fetch".to_string(),
            }
        );

        // Relaxing any sandbox isolation flag fails closed before execution.
        let noop = LocalBoundedCommitExecutor::default();
        let mut no_net_iso = CommitDerivationSandboxPolicy::strict_default();
        no_net_iso.network_isolated = false;
        assert_eq!(
            execute_commit_derivation(&derivation, &parents, &no_net_iso, &noop, &mut index).unwrap_err(),
            CommitDerivationExecutionError::NetworkIsolationRequired
        );

        let mut rw_parents = CommitDerivationSandboxPolicy::strict_default();
        rw_parents.parents_read_only = false;
        assert_eq!(
            execute_commit_derivation(&derivation, &parents, &rw_parents, &noop, &mut index).unwrap_err(),
            CommitDerivationExecutionError::ReadOnlyParentsRequired
        );

        let mut ambient_fs = CommitDerivationSandboxPolicy::strict_default();
        ambient_fs.allow_ambient_host_fs = true;
        assert_eq!(
            execute_commit_derivation(&derivation, &parents, &ambient_fs, &noop, &mut index).unwrap_err(),
            CommitDerivationExecutionError::AmbientHostFsForbidden
        );

        let denied_env = CommitDerivationSandboxPolicy::strict_default().with_declared_env("HTTP_PROXY", "http://127.0.0.1:8080");
        assert!(matches!(
            execute_commit_derivation(&derivation, &parents, &denied_env, &noop, &mut index).unwrap_err(),
            CommitDerivationExecutionError::DeniedEnvironmentVariable { key, .. } if key == "HTTP_PROXY"
        ));
    }

    // r[verify mantle.derive_vcs.sandbox]
    #[test]
    fn ambient_path_traversal_and_symlink_escape_fail_closed() {
        let (parent_id, parents) = register_parent(base_parent_entries());
        let derivation = make_derivation(vec![parent_id], CommitDerivationMode::HermeticRecipe);
        let policy = CommitDerivationSandboxPolicy::strict_default();
        let mut index = CommitDerivationTreeIndex::new();

        // Write traversal outside isolated output_dir via `..` fails closed.
        let write_escape = LocalBoundedCommitExecutor::new(vec![LocalFilesystemOp::WriteFile {
            rel_path: "../escaped.txt".to_string(),
            bytes: b"nope".to_vec(),
            executable: false,
        }]);
        assert!(matches!(
            execute_commit_derivation(&derivation, &parents, &policy, &write_escape, &mut index).unwrap_err(),
            CommitDerivationExecutionError::AmbientHostFsEscape { .. }
        ));

        // Absolute path read outside sandbox fails closed.
        let host_read = LocalBoundedCommitExecutor::new(vec![LocalFilesystemOp::ReadExternalPath {
            path: PathBuf::from("/etc/hosts"),
        }]);
        assert!(matches!(
            execute_commit_derivation(&derivation, &parents, &policy, &host_read, &mut index).unwrap_err(),
            CommitDerivationExecutionError::AmbientHostFsEscape { .. }
        ));

        // Malicious custom executor planting a symlink escaping output_dir is caught by post-execution audit.
        struct SymlinkEscapeExecutor;
        impl CommitDerivationExecutor for SymlinkEscapeExecutor {
            fn execute(
                &self,
                context: &CommitDerivationSandboxContext<'_>,
            ) -> Result<(), CommitDerivationExecutionError> {
                let link_path = context.output_dir.join("escape_link");
                create_symlink(&link_path, "../../outside")?;
                Ok(())
            }
        }
        assert!(matches!(
            execute_commit_derivation(&derivation, &parents, &policy, &SymlinkEscapeExecutor, &mut index).unwrap_err(),
            CommitDerivationExecutionError::AmbientHostFsEscape { .. }
        ));

        // Custom executor attempting to mutate a read-only parent mount fails closed.
        struct MutateParentExecutor;
        impl CommitDerivationExecutor for MutateParentExecutor {
            fn execute(
                &self,
                context: &CommitDerivationSandboxContext<'_>,
            ) -> Result<(), CommitDerivationExecutionError> {
                let mount = context
                    .parent_mounts
                    .values()
                    .next()
                    .expect("parent mount must exist");
                std::fs::write(mount.join("tamper.txt"), b"evil").map_err(|error| {
                    CommitDerivationExecutionError::Io(format!("read-only parent write rejected: {error}"))
                })?;
                Ok(())
            }
        }
        assert!(matches!(
            execute_commit_derivation(&derivation, &parents, &policy, &MutateParentExecutor, &mut index).unwrap_err(),
            CommitDerivationExecutionError::Io(_) | CommitDerivationExecutionError::ReadOnlyParentMutated { .. }
        ));
    }

    // r[verify mantle.derive_vcs.sandbox]
    #[test]
    fn drv_id_equivocation_fails_closed() {
        let (parent_id, parents) = register_parent(base_parent_entries());
        let derivation = make_derivation(vec![parent_id], CommitDerivationMode::HermeticRecipe);
        let policy = CommitDerivationSandboxPolicy::strict_default();
        let mut index = CommitDerivationTreeIndex::new();

        let exec_a = LocalBoundedCommitExecutor::new(vec![LocalFilesystemOp::WriteFile {
            rel_path: "result.txt".to_string(),
            bytes: b"version-a\n".to_vec(),
            executable: false,
        }]);
        let exec_b = LocalBoundedCommitExecutor::new(vec![LocalFilesystemOp::WriteFile {
            rel_path: "result.txt".to_string(),
            bytes: b"version-b\n".to_vec(),
            executable: false,
        }]);

        let first = execute_commit_derivation(&derivation, &parents, &policy, &exec_a, &mut index)
            .expect("first execution succeeds");
        let err = execute_commit_derivation(&derivation, &parents, &policy, &exec_b, &mut index)
            .expect_err("different tree_id for identical drv_id must fail closed as equivocation");
        assert!(matches!(
            err,
            CommitDerivationExecutionError::DrvIdEquivocation {
                drv_id,
                existing_tree_id,
                conflicting_tree_id,
            } if drv_id == first.drv_id && existing_tree_id == first.tree_id && conflicting_tree_id != first.tree_id
        ));
        assert_eq!(
            index.tree_id_for_drv(&first.drv_id).expect("index remains intact"),
            Some(first.tree_id.as_str())
        );
    }

    // r[verify mantle.derive_vcs.sandbox]
    #[test]
    fn bwrap_args_enforce_network_isolation_ro_parents_and_clearenv() {
        let (parent_id, parents) = register_parent(base_parent_entries());
        let derivation = make_derivation(vec![parent_id.clone()], CommitDerivationMode::HermeticRecipe);
        let drv_id = derivation.drv_id().expect("drv_id");
        let policy = CommitDerivationSandboxPolicy::strict_default().with_declared_env("MANTLE_UNIT", "commit");

        let workspace = SandboxWorkspace::create().expect("workspace");
        let parent_mounts =
            materialize_read_only_parents(&workspace.parents_dir, &derivation.parent_tree_ids, &parents)
                .expect("parent mounts");
        let context = CommitDerivationSandboxContext {
            drv_id: &drv_id,
            derivation: &derivation,
            policy: &policy,
            sandbox_root: workspace.root_dir(),
            parent_mounts: &parent_mounts,
            output_dir: &workspace.output_dir,
            work_dir: &workspace.work_dir,
            env: &policy.declared_env,
        };

        let argv = policy
            .build_bwrap_args(&context, &["/tool/bin/recipe".to_string(), "--run".to_string()])
            .expect("bwrap args");
        assert!(argv.contains(&"--unshare-all".to_string()));
        assert!(argv.contains(&"--unshare-net".to_string()));
        assert!(argv.contains(&"--clearenv".to_string()));
        assert!(argv.contains(&"--ro-bind".to_string()));
        assert!(argv.contains(&format!("/parents/{parent_id}")));
        assert!(argv.contains(&"--setenv".to_string()));
        assert!(argv.contains(&"MANTLE_UNIT".to_string()));
    }

    // r[verify mantle.derive_vcs.sandbox]
    // r[verify mantle.derive_vcs.attestation]
    #[test]
    fn root_and_merge_topologies_execute_with_multiple_ro_parents_and_declared_only_env() {
        let mut index = CommitDerivationTreeIndex::new();
        let policy = CommitDerivationSandboxPolicy::strict_default().with_declared_env("RECIPE_STAGE", "merge");

        // Root derivation (0 parents)
        let root_drv = make_derivation(vec![], CommitDerivationMode::HermeticRecipe);
        let root_exec = LocalBoundedCommitExecutor::new(vec![LocalFilesystemOp::WriteFile {
            rel_path: "init.txt".to_string(),
            bytes: b"genesis\n".to_vec(),
            executable: false,
        }]);
        let root_out = execute_commit_derivation(&root_drv, &BTreeMap::new(), &policy, &root_exec, &mut index)
            .expect("root derivation must succeed");
        assert!(root_out.receipt.verify_replay(&root_out.drv_id, &root_out.tree_id).is_ok());

        // Merge derivation (2 sorted parents)
        let entries_a = vec![SourceTreeEntry::file("a.txt", b"branch-a\n", 0o644)];
        let entries_b = vec![SourceTreeEntry::file("b.txt", b"branch-b\n", 0o755)];
        let tree_a = normalize_source_tree(&entries_a).expect("tree a");
        let tree_b = normalize_source_tree(&entries_b).expect("tree b");
        let mut parent_ids = vec![tree_a.tree_id.clone(), tree_b.tree_id.clone()];
        parent_ids.sort();
        let mut parents = BTreeMap::new();
        parents.insert(tree_a.tree_id.clone(), entries_a);
        parents.insert(tree_b.tree_id.clone(), entries_b);

        struct MergeCheckExecutor {
            left: String,
            right: String,
        }
        impl CommitDerivationExecutor for MergeCheckExecutor {
            fn execute(
                &self,
                context: &CommitDerivationSandboxContext<'_>,
            ) -> Result<(), CommitDerivationExecutionError> {
                // Ambient host env is never visible; only explicitly declared env is present.
                assert_eq!(context.declared_env("RECIPE_STAGE"), Some("merge"));
                assert_eq!(context.declared_env("PATH"), None);
                assert_eq!(context.declared_env("HOME"), None);

                let a_bytes = std::fs::read(context.resolve_parent_path(&self.left, "a.txt")?).map_err(|error| {
                    CommitDerivationExecutionError::Io(format!("read left parent: {error}"))
                })?;
                let b_bytes = std::fs::read(context.resolve_parent_path(&self.right, "b.txt")?).map_err(|error| {
                    CommitDerivationExecutionError::Io(format!("read right parent: {error}"))
                })?;
                let mut merged = a_bytes;
                merged.extend_from_slice(&b_bytes);
                let out_path = context.resolve_output_path("merged.txt")?;
                std::fs::write(&out_path, merged).map_err(|error| {
                    CommitDerivationExecutionError::Io(format!("write merged output: {error}"))
                })?;
                Ok(())
            }
        }

        let merge_drv = make_derivation(parent_ids, CommitDerivationMode::HermeticRecipe);
        let merge_exec = MergeCheckExecutor {
            left: tree_a.tree_id,
            right: tree_b.tree_id,
        };
        let merged = execute_commit_derivation(&merge_drv, &parents, &policy, &merge_exec, &mut index)
            .expect("merge derivation must succeed");
        assert!(merged.receipt.verify_replay(&merged.drv_id, &merged.tree_id).is_ok());
        assert_eq!(merged.canonical_tree.entries.len(), 1);
        assert_eq!(merged.canonical_tree.entries[0].path, "merged.txt");
    }

    // r[verify mantle.derive_vcs.sandbox]
    #[test]
    fn missing_or_corrupt_parent_trees_and_policy_bounds_fail_closed() {
        let (parent_id, mut parents) = register_parent(base_parent_entries());
        let derivation = make_derivation(vec![parent_id.clone()], CommitDerivationMode::HermeticRecipe);
        let policy = CommitDerivationSandboxPolicy::strict_default();
        let noop = LocalBoundedCommitExecutor::default();
        let mut index = CommitDerivationTreeIndex::new();

        // Missing declared parent tree fails closed.
        assert_eq!(
            execute_commit_derivation(&derivation, &BTreeMap::new(), &policy, &noop, &mut index).unwrap_err(),
            CommitDerivationExecutionError::MissingParentTree {
                parent_tree_id: parent_id.clone(),
            }
        );

        // Parent tree entries that hash to a different tree_id than declared fail closed.
        parents.insert(parent_id, vec![SourceTreeEntry::file("tampered.txt", b"wrong", 0o644)]);
        assert!(matches!(
            execute_commit_derivation(&derivation, &parents, &policy, &noop, &mut index).unwrap_err(),
            CommitDerivationExecutionError::ParentTreeDigestMismatch { .. }
        ));

        // Output entry limit exceeded fails closed.
        let (clean_parent_id, clean_parents) = register_parent(base_parent_entries());
        let clean_drv = make_derivation(vec![clean_parent_id], CommitDerivationMode::HermeticRecipe);
        let mut tiny_policy = CommitDerivationSandboxPolicy::strict_default();
        tiny_policy.max_output_entries = 1;
        let two_files = LocalBoundedCommitExecutor::new(vec![
            LocalFilesystemOp::WriteFile {
                rel_path: "one.txt".to_string(),
                bytes: b"1".to_vec(),
                executable: false,
            },
            LocalFilesystemOp::WriteFile {
                rel_path: "two.txt".to_string(),
                bytes: b"2".to_vec(),
                executable: false,
            },
        ]);
        assert_eq!(
            execute_commit_derivation(&clean_drv, &clean_parents, &tiny_policy, &two_files, &mut index).unwrap_err(),
            CommitDerivationExecutionError::OutputEntryLimitExceeded { count: 2, limit: 1 }
        );

        // Disabled declared_only_env or output_tree_isolated or invalid env keys fail closed.
        let mut no_decl_env = CommitDerivationSandboxPolicy::strict_default();
        no_decl_env.declared_only_env = false;
        assert_eq!(
            no_decl_env.validate().unwrap_err(),
            CommitDerivationExecutionError::DeclaredOnlyEnvRequired
        );

        let mut no_iso_out = CommitDerivationSandboxPolicy::strict_default();
        no_iso_out.output_tree_isolated = false;
        assert_eq!(
            no_iso_out.validate().unwrap_err(),
            CommitDerivationExecutionError::IsolatedOutputTreeRequired
        );

        let bad_env_key = CommitDerivationSandboxPolicy::strict_default().with_declared_env("1BAD", "val");
        assert!(matches!(
            bad_env_key.validate().unwrap_err(),
            CommitDerivationExecutionError::InvalidEnvironmentVariable { key, .. } if key == "1BAD"
        ));
    }
}
