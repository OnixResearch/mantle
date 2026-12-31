//! Unprivileged store ownership and Linux `idmapped` read-only `/mantle/store` view
//! (`mantle.idmap-store.v1`).
//!
//! Mantle's store can be owned on disk by an unprivileged host user (e.g. `_mantle-store` or
//! the operator's UID) while build sandboxes observe a read-only `root:root` (`0:0`) view of
//! `/mantle/store` projected by the Linux kernel via `open_tree(OPEN_TREE_CLONE)` +
//! `mount_setattr(MOUNT_ATTR_IDMAP | MOUNT_ATTR_RDONLY | MOUNT_ATTR_NOSUID | MOUNT_ATTR_NODEV)`
//! + `move_mount(MOVE_MOUNT_F_EMPTY_PATH)`.
//!
//! All validation, path safety checks, ID-map projections, syscall planning, and policy state
//! transitions are pure Rust. Only the minimal Linux `statfs` and mount syscall wrappers use
//! `unsafe`, strictly gated behind `#[cfg(target_os = "linux")]` with explicit `// SAFETY:`
//! invariants.

use std::fmt;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;

use crate::subuid_broker::IdmapExtent;

/// Canonical schema identifier for [`IdmapAuditReport`].
pub const IDMAP_STORE_AUDIT_SCHEMA_V1: &str = "mantle.idmap-store-audit.v1";

/// Canonical schema identifier for [`IdmapSupportReport`].
pub const IDMAP_SUPPORT_REPORT_SCHEMA_V1: &str = "mantle.idmap-support-report.v1";

/// Canonical schema identifier for [`IdmapSyscallSequence`].
pub const IDMAP_SYSCALL_SEQUENCE_SCHEMA_V1: &str = "mantle.idmap-syscall-sequence.v1";

/// Minimum Linux kernel version supporting `MOUNT_ATTR_IDMAP` (ext4, xfs, fat).
pub const MIN_IDMAP_KERNEL_VERSION: KernelVersion = KernelVersion {
    major: 5,
    minor: 12,
    patch: 0,
};

/// Minimum Linux kernel version supporting idmapped `tmpfs` and `overlayfs`.
pub const MIN_TMPFS_OVERLAY_IDMAP_KERNEL_VERSION: KernelVersion = KernelVersion {
    major: 5,
    minor: 19,
    patch: 0,
};

/// Linux `open_tree(2)` flag: clone the mount tree into a detached mount fd.
pub const OPEN_TREE_CLONE: u32 = 0x0000_0001;

/// Linux `open_tree(2)` flag: set `FD_CLOEXEC` on the returned detached mount fd.
#[cfg(target_os = "linux")]
pub const OPEN_TREE_CLOEXEC: u32 = libc::O_CLOEXEC as u32;
#[cfg(not(target_os = "linux"))]
pub const OPEN_TREE_CLOEXEC: u32 = 0o2000000;

/// Linux `mount_setattr(2)` attribute: make mount read-only.
pub const MOUNT_ATTR_RDONLY: u64 = 0x0000_0001;

/// Linux `mount_setattr(2)` attribute: ignore set-user-ID and set-group-ID bits.
pub const MOUNT_ATTR_NOSUID: u64 = 0x0000_0002;

/// Linux `mount_setattr(2)` attribute: disallow access to device special files.
pub const MOUNT_ATTR_NODEV: u64 = 0x0000_0004;

/// Linux `mount_setattr(2)` attribute: attach an ID-mapping user namespace to the mount.
pub const MOUNT_ATTR_IDMAP: u64 = 0x0010_0000;

/// Canonical hardened attribute bitmask for Mantle's read-only idmapped store view.
pub const STORE_IDMAP_MOUNT_ATTRS: u64 = MOUNT_ATTR_RDONLY | MOUNT_ATTR_IDMAP | MOUNT_ATTR_NOSUID | MOUNT_ATTR_NODEV;

/// Linux `move_mount(2)` flag: `from_fd` itself is the mount point (empty `from_pathname`).
pub const MOVE_MOUNT_F_EMPTY_PATH: u32 = 0x0000_0004;

/// Linux `CAP_SYS_ADMIN` capability bit index in `/proc/self/status` `CapEff`.
pub const CAP_SYS_ADMIN_BIT: u32 = 21;

/// Linux `statfs(2)` filesystem magic numbers relevant to idmapped mounts.
pub mod fs_magic {
    pub const EXT4_SUPER_MAGIC: u64 = 0x0000_EF53;
    pub const XFS_SUPER_MAGIC: u64 = 0x5846_5342;
    pub const BTRFS_SUPER_MAGIC: u64 = 0x9123_683E;
    pub const TMPFS_MAGIC: u64 = 0x0102_1994;
    pub const OVERLAYFS_SUPER_MAGIC: u64 = 0x794C_7630;
    pub const F2FS_SUPER_MAGIC: u64 = 0xF2F5_2010;
    pub const BCACHEFS_SUPER_MAGIC: u64 = 0xCA45_1A4E;
    pub const ZFS_SUPER_MAGIC: u64 = 0x2FC1_2FC1;
    pub const EROFS_SUPER_MAGIC_V1: u64 = 0xE0F5_E1E2;
    pub const NFS_SUPER_MAGIC: u64 = 0x0000_6969;
    pub const FUSE_SUPER_MAGIC: u64 = 0x6573_5546;
    pub const PROC_SUPER_MAGIC: u64 = 0x0000_9FA0;
    pub const SYSFS_MAGIC: u64 = 0x6265_6572;
}

/// Linux UAPI `struct mount_attr` passed to `mount_setattr(2)`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinuxMountAttr {
    pub attr_set: u64,
    pub attr_clr: u64,
    pub propagation: u64,
    pub userns_fd: u64,
}

impl LinuxMountAttr {
    /// Builds the canonical read-only idmapped store `mount_attr` struct for `userns_fd`.
    pub const fn for_store_idmap(userns_fd: u64) -> Self {
        Self {
            attr_set: STORE_IDMAP_MOUNT_ATTRS,
            attr_clr: 0,
            propagation: 0,
            userns_fd,
        }
    }
}

/// Fail-closed diagnostics for unprivileged store ownership and idmapped mount operations.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IdmapStoreError {
    /// Unprivileged store ownership was requested with UID 0 or GID 0.
    #[error("unprivileged store ownership forbids root {kind} 0")]
    RootOwnerDisallowed { kind: &'static str },

    /// A configured store or mount path is relative, root `/`, or contains `..` traversal.
    #[error("invalid {role} path '{path}': {reason}")]
    InvalidPath {
        role: &'static str,
        path: PathBuf,
        reason: String,
    },

    /// `mount_point` and `backing_store` are equal or nested inside one another.
    #[error(
        "unsafe overlapping paths: backing_store '{}' and mount_point '{}' must be disjoint",
        backing_store.display(),
        mount_point.display()
    )]
    OverlappingPaths {
        backing_store: PathBuf,
        mount_point: PathBuf,
    },

    /// Syscall sequence planning was requested for a direct (non-idmapped) store mode.
    #[error("idmapped mount syscalls require IdmappedRootReadOnly view mode")]
    IdmapNotConfigured,

    /// The running Linux kernel is older than the minimum required version (`>= 5.12`).
    #[error("kernel version '{found}' is too old for idmapped mounts (minimum required: {minimum_required})")]
    KernelTooOld {
        found: String,
        minimum_required: &'static str,
    },

    /// The backing store filesystem does not support `MOUNT_ATTR_IDMAP` on this kernel.
    #[error("filesystem '{filesystem}' at '{}' does not support idmapped mounts: {reason}", path.display())]
    UnsupportedFilesystem {
        path: PathBuf,
        filesystem: String,
        reason: String,
    },

    /// The process lacks `CAP_SYS_ADMIN` or received `EPERM`/`EACCES` from a mount syscall.
    #[error("permission denied during {operation}: {detail}")]
    PermissionDenied { operation: &'static str, detail: String },

    /// The host operating system is not Linux.
    #[error("idmapped store mounts require Linux")]
    UnsupportedPlatform,

    /// A privileged mount call requires an explicit user-namespace file descriptor.
    #[error("privileged idmapped mount execution requires a prepared userns_fd")]
    MissingUserNamespaceFd,

    /// Underlying OS syscall or path check failed.
    #[error("idmap mount syscall '{operation}' failed: {detail}")]
    SyscallFailed { operation: &'static str, detail: String },

    /// JSON serialization of the audit report failed.
    #[error("failed to serialize idmap audit report: {detail}")]
    SerializationFailed { detail: String },
}

/// How build sandboxes view the unprivileged on-disk store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "kebab-case", deny_unknown_fields)]
pub enum StoreViewMode {
    /// Mount `backing_store` read-only at `mount_point` with kernel `MOUNT_ATTR_IDMAP`
    /// projecting `store_uid:store_gid` as `0:0` (`root:root`).
    IdmappedRootReadOnly {
        mount_point: PathBuf,
        backing_store: PathBuf,
        allow_fallback_direct: bool,
    },
    /// Access the unprivileged store directory directly without kernel idmapped mounts.
    DirectUnprivileged { store_dir: PathBuf },
}

/// Top-level ownership configuration for Mantle's local store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "model", rename_all = "kebab-case", deny_unknown_fields)]
pub enum StoreOwnershipModel {
    /// Store files on disk are owned by an unprivileged UID/GID (`!= 0`).
    UnprivilegedOwner {
        store_uid: u32,
        store_gid: u32,
        view_mode: StoreViewMode,
    },
}

/// Typed lifecycle state machine for an idmapped store view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum IdmapStoreState {
    /// Plan validated; mount not yet applied.
    Planned {
        backing_store: PathBuf,
        mount_point: PathBuf,
    },
    /// Read-only `root:root` idmapped mount is active.
    MountedIdmappedReadOnly {
        backing_store: PathBuf,
        mount_point: PathBuf,
        mapped_owner_uid: u32,
        mapped_owner_gid: u32,
    },
    /// Operating in explicit direct-unprivileged mode (either configured directly or via
    /// explicitly authorized `allow_fallback_direct`).
    FallbackDirectUnprivileged { store_dir: PathBuf, reason: String },
    /// Idmapped mount could not be established and fallback was disallowed (fail closed).
    FailedClosed { reason: String },
}

/// Parsed Linux kernel release version (`major.minor.patch`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct KernelVersion {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl KernelVersion {
    /// Returns `true` if the kernel supports basic `MOUNT_ATTR_IDMAP` (`>= 5.12`).
    pub const fn supports_idmap(self) -> bool {
        self.major > 5 || (self.major == 5 && self.minor >= 12)
    }

    /// Returns `true` if the kernel supports idmapped `tmpfs` and `overlayfs` (`>= 5.19`).
    pub const fn supports_tmpfs_overlay_idmap(self) -> bool {
        self.major > 5 || (self.major == 5 && self.minor >= 19)
    }
}

impl fmt::Display for KernelVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// Pure, validated plan describing the kernel `uid_map`/`gid_map` projection and mount
/// attributes for an unprivileged store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdmapMappingPlan {
    pub store_uid: u32,
    pub store_gid: u32,
    pub view_mode: StoreViewMode,
    pub uid_map_extents: Vec<IdmapExtent>,
    pub gid_map_extents: Vec<IdmapExtent>,
    pub uid_map_line: String,
    pub gid_map_line: String,
    pub mount_attr_flags: u64,
    pub mount_attr_names: Vec<String>,
}

/// Serializable audit report emitted from an [`IdmapMappingPlan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdmapAuditReport {
    pub schema: String,
    pub ownership_mode: String,
    pub store_uid: u32,
    pub store_gid: u32,
    pub backing_store: PathBuf,
    pub mount_point: Option<PathBuf>,
    pub allow_fallback_direct: bool,
    pub uid_map_projection: String,
    pub gid_map_projection: String,
    pub mount_attr_mask_hex: String,
    pub mount_attr_flags: Vec<String>,
    pub read_only_enforced: bool,
}

impl IdmapMappingPlan {
    /// Validates `model` and builds a deterministic [`IdmapMappingPlan`].
    ///
    /// Fails closed when:
    /// - `store_uid == 0` or `store_gid == 0` (root disallowed for unprivileged store ownership)
    /// - Any path is relative, `/` itself, or contains `..` parent traversal
    /// - `mount_point` and `backing_store` are equal or overlap hierarchically
    pub fn from_ownership_model(model: &StoreOwnershipModel) -> Result<Self, IdmapStoreError> {
        let StoreOwnershipModel::UnprivilegedOwner {
            store_uid,
            store_gid,
            view_mode,
        } = model;

        if *store_uid == 0 {
            return Err(IdmapStoreError::RootOwnerDisallowed { kind: "uid" });
        }
        if *store_gid == 0 {
            return Err(IdmapStoreError::RootOwnerDisallowed { kind: "gid" });
        }

        let (mount_attr_flags, mount_attr_names) = match view_mode {
            StoreViewMode::IdmappedRootReadOnly {
                mount_point,
                backing_store,
                ..
            } => {
                validate_store_path(backing_store, "backing_store")?;
                validate_store_path(mount_point, "mount_point")?;
                if paths_overlap_lexically(backing_store, mount_point) {
                    return Err(IdmapStoreError::OverlappingPaths {
                        backing_store: backing_store.clone(),
                        mount_point: mount_point.clone(),
                    });
                }
                (STORE_IDMAP_MOUNT_ATTRS, vec![
                    "MOUNT_ATTR_RDONLY".to_string(),
                    "MOUNT_ATTR_IDMAP".to_string(),
                    "MOUNT_ATTR_NOSUID".to_string(),
                    "MOUNT_ATTR_NODEV".to_string(),
                ])
            }
            StoreViewMode::DirectUnprivileged { store_dir } => {
                validate_store_path(store_dir, "store_dir")?;
                (MOUNT_ATTR_RDONLY | MOUNT_ATTR_NOSUID | MOUNT_ATTR_NODEV, vec![
                    "MOUNT_ATTR_RDONLY".to_string(),
                    "MOUNT_ATTR_NOSUID".to_string(),
                    "MOUNT_ATTR_NODEV".to_string(),
                ])
            }
        };

        let uid_extent = IdmapExtent {
            inside_id: 0,
            outside_id: *store_uid,
            length: 1,
        };
        let gid_extent = IdmapExtent {
            inside_id: 0,
            outside_id: *store_gid,
            length: 1,
        };

        Ok(Self {
            store_uid: *store_uid,
            store_gid: *store_gid,
            view_mode: view_mode.clone(),
            uid_map_extents: vec![uid_extent],
            gid_map_extents: vec![gid_extent],
            uid_map_line: uid_extent.to_proc_line(),
            gid_map_line: gid_extent.to_proc_line(),
            mount_attr_flags,
            mount_attr_names,
        })
    }

    /// Returns the initial typed state for this plan before mounting.
    pub fn initial_state(&self) -> IdmapStoreState {
        match &self.view_mode {
            StoreViewMode::IdmappedRootReadOnly {
                mount_point,
                backing_store,
                ..
            } => IdmapStoreState::Planned {
                backing_store: backing_store.clone(),
                mount_point: mount_point.clone(),
            },
            StoreViewMode::DirectUnprivileged { store_dir } => IdmapStoreState::FallbackDirectUnprivileged {
                store_dir: store_dir.clone(),
                reason: "configured for direct unprivileged store access".to_string(),
            },
        }
    }

    /// Produces a structured [`IdmapAuditReport`] for logging and attestation.
    pub fn audit_report(&self) -> IdmapAuditReport {
        match &self.view_mode {
            StoreViewMode::IdmappedRootReadOnly {
                mount_point,
                backing_store,
                allow_fallback_direct,
            } => IdmapAuditReport {
                schema: IDMAP_STORE_AUDIT_SCHEMA_V1.to_string(),
                ownership_mode: "unprivileged-owner-idmapped-root-ro".to_string(),
                store_uid: self.store_uid,
                store_gid: self.store_gid,
                backing_store: backing_store.clone(),
                mount_point: Some(mount_point.clone()),
                allow_fallback_direct: *allow_fallback_direct,
                uid_map_projection: self.uid_map_line.clone(),
                gid_map_projection: self.gid_map_line.clone(),
                mount_attr_mask_hex: format!("0x{:08x}", self.mount_attr_flags),
                mount_attr_flags: self.mount_attr_names.clone(),
                read_only_enforced: (self.mount_attr_flags & MOUNT_ATTR_RDONLY) != 0,
            },
            StoreViewMode::DirectUnprivileged { store_dir } => IdmapAuditReport {
                schema: IDMAP_STORE_AUDIT_SCHEMA_V1.to_string(),
                ownership_mode: "unprivileged-owner-direct".to_string(),
                store_uid: self.store_uid,
                store_gid: self.store_gid,
                backing_store: store_dir.clone(),
                mount_point: None,
                allow_fallback_direct: true,
                uid_map_projection: self.uid_map_line.clone(),
                gid_map_projection: self.gid_map_line.clone(),
                mount_attr_mask_hex: format!("0x{:08x}", self.mount_attr_flags),
                mount_attr_flags: self.mount_attr_names.clone(),
                read_only_enforced: (self.mount_attr_flags & MOUNT_ATTR_RDONLY) != 0,
            },
        }
    }

    /// Serializes [`IdmapAuditReport`] to canonical pretty-printed JSON.
    pub fn audit_report_json(&self) -> Result<String, IdmapStoreError> {
        serde_json::to_string_pretty(&self.audit_report()).map_err(|err| IdmapStoreError::SerializationFailed {
            detail: err.to_string(),
        })
    }
}

/// Host kernel, filesystem, and capability probe report for `MOUNT_ATTR_IDMAP`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdmapSupportReport {
    pub schema: String,
    pub probed_path: PathBuf,
    pub os_release: Option<String>,
    pub kernel_version: Option<KernelVersion>,
    pub kernel_supports_idmap: bool,
    pub kernel_supports_tmpfs_overlay_idmap: bool,
    pub filesystem_magic: Option<u64>,
    pub filesystem_name: String,
    pub filesystem_supports_idmap: bool,
    pub mountinfo_fstype: Option<String>,
    pub has_cap_sys_admin: bool,
    pub overall_supported: bool,
    pub diagnostics: Vec<String>,
}

/// Single step in the 3-syscall Linux idmapped mount sequence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdmapSyscallStep {
    pub name: String,
    pub syscall_nr: i64,
    pub flags_hex: String,
    pub flag_names: Vec<String>,
    pub source_path: Option<PathBuf>,
    pub target_path: Option<PathBuf>,
    pub attr_set_hex: Option<String>,
    pub attr_struct_size: Option<usize>,
}

/// Exact `open_tree` -> `mount_setattr` -> `move_mount` syscall plan for an idmapped store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdmapSyscallSequence {
    pub schema: String,
    pub backing_store: PathBuf,
    pub mount_point: PathBuf,
    pub uid_map_line: String,
    pub gid_map_line: String,
    pub steps: Vec<IdmapSyscallStep>,
}

#[cfg(target_os = "linux")]
const fn linux_syscall_numbers() -> (i64, i64, i64) {
    (libc::SYS_open_tree, libc::SYS_mount_setattr, libc::SYS_move_mount)
}

#[cfg(not(target_os = "linux"))]
const fn linux_syscall_numbers() -> (i64, i64, i64) {
    // Linux x86_64/generic UAPI numbers for portable plan inspection on non-Linux hosts.
    (428, 442, 429)
}

/// Encodes the exact 3-step modern Linux mount API sequence for `plan`:
/// 1. `open_tree(AT_FDCWD, backing_store, OPEN_TREE_CLONE | OPEN_TREE_CLOEXEC)`
/// 2. `mount_setattr(tree_fd, "", AT_EMPTY_PATH, MOUNT_ATTR_IDMAP | MOUNT_ATTR_RDONLY |
///    MOUNT_ATTR_NOSUID | MOUNT_ATTR_NODEV, 32)`
/// 3. `move_mount(tree_fd, "", AT_FDCWD, mount_point, MOVE_MOUNT_F_EMPTY_PATH)`
pub fn plan_idmap_mount_syscalls(plan: &IdmapMappingPlan) -> Result<IdmapSyscallSequence, IdmapStoreError> {
    let StoreViewMode::IdmappedRootReadOnly {
        mount_point,
        backing_store,
        ..
    } = &plan.view_mode
    else {
        return Err(IdmapStoreError::IdmapNotConfigured);
    };

    let (sys_open_tree, sys_mount_setattr, sys_move_mount) = linux_syscall_numbers();
    let open_tree_flags = OPEN_TREE_CLONE | OPEN_TREE_CLOEXEC;
    #[cfg(target_os = "linux")]
    let at_empty_path_flags = libc::AT_EMPTY_PATH as u32;
    #[cfg(not(target_os = "linux"))]
    let at_empty_path_flags: u32 = 0x1000;

    let steps = vec![
        IdmapSyscallStep {
            name: "open_tree".to_string(),
            syscall_nr: sys_open_tree,
            flags_hex: format!("0x{open_tree_flags:08x}"),
            flag_names: vec!["OPEN_TREE_CLONE".to_string(), "OPEN_TREE_CLOEXEC".to_string()],
            source_path: Some(backing_store.clone()),
            target_path: None,
            attr_set_hex: None,
            attr_struct_size: None,
        },
        IdmapSyscallStep {
            name: "mount_setattr".to_string(),
            syscall_nr: sys_mount_setattr,
            flags_hex: format!("0x{at_empty_path_flags:08x}"),
            flag_names: vec![
                "AT_EMPTY_PATH".to_string(),
                "MOUNT_ATTR_IDMAP".to_string(),
                "MOUNT_ATTR_RDONLY".to_string(),
                "MOUNT_ATTR_NOSUID".to_string(),
                "MOUNT_ATTR_NODEV".to_string(),
            ],
            source_path: None,
            target_path: None,
            attr_set_hex: Some(format!("0x{:08x}", plan.mount_attr_flags)),
            attr_struct_size: Some(std::mem::size_of::<LinuxMountAttr>()),
        },
        IdmapSyscallStep {
            name: "move_mount".to_string(),
            syscall_nr: sys_move_mount,
            flags_hex: format!("0x{MOVE_MOUNT_F_EMPTY_PATH:08x}"),
            flag_names: vec!["MOVE_MOUNT_F_EMPTY_PATH".to_string()],
            source_path: None,
            target_path: Some(mount_point.clone()),
            attr_set_hex: None,
            attr_struct_size: None,
        },
    ];

    Ok(IdmapSyscallSequence {
        schema: IDMAP_SYSCALL_SEQUENCE_SCHEMA_V1.to_string(),
        backing_store: backing_store.clone(),
        mount_point: mount_point.clone(),
        uid_map_line: plan.uid_map_line.clone(),
        gid_map_line: plan.gid_map_line.clone(),
        steps,
    })
}

/// Parses a Linux `/proc/sys/kernel/osrelease` string (e.g. `"6.18.60"` or `"5.19.17-nixos"`)
/// into a [`KernelVersion`].
pub fn parse_kernel_version(osrelease: &str) -> Option<KernelVersion> {
    let trimmed = osrelease.trim();
    let numeric_prefix = trimmed.split(['-', '+', ' ']).next()?;
    let mut parts = numeric_prefix.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    let patch = parts
        .next()
        .and_then(|segment| {
            let digits: String = segment.chars().take_while(|c| c.is_ascii_digit()).collect();
            if digits.is_empty() {
                None
            } else {
                digits.parse::<u32>().ok()
            }
        })
        .unwrap_or(0);
    Some(KernelVersion { major, minor, patch })
}

/// Parses `/proc/self/status` and returns `true` iff `CapEff` includes `CAP_SYS_ADMIN` (bit 21).
pub fn parse_cap_eff_has_sys_admin(proc_status: &str) -> bool {
    for line in proc_status.lines() {
        if let Some(rest) = line.strip_prefix("CapEff:") {
            let hex = rest.trim();
            if let Ok(mask) = u64::from_str_radix(hex, 16) {
                return (mask & (1u64 << CAP_SYS_ADMIN_BIT)) != 0;
            }
            return false;
        }
    }
    false
}

/// Finds the filesystem type from `/proc/self/mountinfo` for the longest matching mount point
/// prefix of `target_path`.
pub fn find_mountinfo_fstype(mountinfo: &str, target_path: &Path) -> Option<String> {
    let mut best_match: Option<(usize, String)> = None;

    for line in mountinfo.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let left_fields: Vec<&str> = left.split_whitespace().collect();
        if left_fields.len() < 5 {
            continue;
        }
        let mount_point_raw = unescape_mountinfo_path(left_fields[4]);
        let mount_point = Path::new(&mount_point_raw);

        let right_fields: Vec<&str> = right.split_whitespace().collect();
        let Some(&fstype) = right_fields.first() else {
            continue;
        };

        if target_path.starts_with(mount_point) {
            let len = mount_point_raw.len();
            let is_better = best_match.as_ref().is_none_or(|(best_len, _)| len > *best_len);
            if is_better {
                best_match = Some((len, fstype.to_string()));
            }
        }
    }

    best_match.map(|(_, fstype)| fstype)
}

fn unescape_mountinfo_path(raw: &str) -> String {
    raw.replace("\\040", " ").replace("\\011", "\t").replace("\\012", "\n").replace("\\134", "\\")
}

/// Classifies a Linux `statfs` `f_type` magic number against `kernel` for `MOUNT_ATTR_IDMAP`.
///
/// Returns `(filesystem_name, supported, optional_reason_when_unsupported)`.
pub fn classify_filesystem_idmap_support(
    fs_magic_val: u64,
    kernel: KernelVersion,
) -> (&'static str, bool, Option<&'static str>) {
    match fs_magic_val {
        fs_magic::EXT4_SUPER_MAGIC => {
            if kernel.supports_idmap() {
                ("ext4", true, None)
            } else {
                ("ext4", false, Some("ext4 idmapped mounts require Linux >= 5.12"))
            }
        }
        fs_magic::XFS_SUPER_MAGIC => {
            if kernel.supports_idmap() {
                ("xfs", true, None)
            } else {
                ("xfs", false, Some("xfs idmapped mounts require Linux >= 5.12"))
            }
        }
        fs_magic::BTRFS_SUPER_MAGIC => {
            let ok = kernel
                >= KernelVersion {
                    major: 5,
                    minor: 15,
                    patch: 0,
                };
            if ok {
                ("btrfs", true, None)
            } else {
                ("btrfs", false, Some("btrfs idmapped mounts require Linux >= 5.15"))
            }
        }
        fs_magic::F2FS_SUPER_MAGIC => {
            let ok = kernel
                >= KernelVersion {
                    major: 5,
                    minor: 18,
                    patch: 0,
                };
            if ok {
                ("f2fs", true, None)
            } else {
                ("f2fs", false, Some("f2fs idmapped mounts require Linux >= 5.18"))
            }
        }
        fs_magic::TMPFS_MAGIC => {
            if kernel.supports_tmpfs_overlay_idmap() {
                ("tmpfs", true, None)
            } else {
                ("tmpfs", false, Some("tmpfs idmapped mounts require Linux >= 5.19"))
            }
        }
        fs_magic::OVERLAYFS_SUPER_MAGIC => {
            if kernel.supports_tmpfs_overlay_idmap() {
                ("overlayfs", true, None)
            } else {
                ("overlayfs", false, Some("overlayfs idmapped mounts require Linux >= 5.19"))
            }
        }
        fs_magic::BCACHEFS_SUPER_MAGIC => {
            let ok = kernel
                >= KernelVersion {
                    major: 6,
                    minor: 7,
                    patch: 0,
                };
            if ok {
                ("bcachefs", true, None)
            } else {
                ("bcachefs", false, Some("bcachefs idmapped mounts require Linux >= 6.7"))
            }
        }
        fs_magic::ZFS_SUPER_MAGIC => {
            if kernel.supports_idmap() {
                ("zfs", true, None)
            } else {
                ("zfs", false, Some("zfs idmapped mounts require Linux >= 5.12 and OpenZFS >= 2.2"))
            }
        }
        fs_magic::EROFS_SUPER_MAGIC_V1 => {
            let ok = kernel
                >= KernelVersion {
                    major: 5,
                    minor: 19,
                    patch: 0,
                };
            if ok {
                ("erofs", true, None)
            } else {
                ("erofs", false, Some("erofs idmapped mounts require Linux >= 5.19"))
            }
        }
        fs_magic::NFS_SUPER_MAGIC => ("nfs", false, Some("NFS does not support local idmapped mounts")),
        fs_magic::FUSE_SUPER_MAGIC => ("fuse", false, Some("FUSE does not support kernel MOUNT_ATTR_IDMAP")),
        fs_magic::PROC_SUPER_MAGIC => ("proc", false, Some("procfs does not support MOUNT_ATTR_IDMAP")),
        fs_magic::SYSFS_MAGIC => ("sysfs", false, Some("sysfs does not support MOUNT_ATTR_IDMAP")),
        _ => ("unknown", false, Some("unrecognized filesystem magic; failing closed")),
    }
}

/// Probes the running Linux host for kernel, filesystem, and capability support required to
/// mount `path` with `MOUNT_ATTR_IDMAP`.
pub fn probe_idmap_mount_support(path: &Path) -> IdmapSupportReport {
    let mut diagnostics = Vec::new();
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());

    #[cfg(not(target_os = "linux"))]
    {
        diagnostics.push("idmapped mounts require Linux".to_string());
        return IdmapSupportReport {
            schema: IDMAP_SUPPORT_REPORT_SCHEMA_V1.to_string(),
            probed_path: canonical,
            os_release: None,
            kernel_version: None,
            kernel_supports_idmap: false,
            kernel_supports_tmpfs_overlay_idmap: false,
            filesystem_magic: None,
            filesystem_name: "unsupported-os".to_string(),
            filesystem_supports_idmap: false,
            mountinfo_fstype: None,
            has_cap_sys_admin: false,
            overall_supported: false,
            diagnostics,
        };
    }

    #[cfg(target_os = "linux")]
    {
        let os_release = std::fs::read_to_string("/proc/sys/kernel/osrelease").ok().map(|s| s.trim().to_string());
        let kernel_version = os_release.as_deref().and_then(parse_kernel_version);
        let kernel_supports_idmap = kernel_version.is_some_and(KernelVersion::supports_idmap);
        let kernel_supports_tmpfs_overlay_idmap =
            kernel_version.is_some_and(KernelVersion::supports_tmpfs_overlay_idmap);

        if !kernel_supports_idmap {
            diagnostics.push(format!(
                "kernel version '{}' is below minimum required {}",
                os_release.as_deref().unwrap_or("unknown"),
                MIN_IDMAP_KERNEL_VERSION
            ));
        }

        let mountinfo_fstype = std::fs::read_to_string("/proc/self/mountinfo")
            .ok()
            .and_then(|content| find_mountinfo_fstype(&content, &canonical));

        let has_cap_sys_admin = std::fs::read_to_string("/proc/self/status")
            .ok()
            .is_some_and(|status| parse_cap_eff_has_sys_admin(&status));
        if !has_cap_sys_admin {
            diagnostics.push("process lacks CAP_SYS_ADMIN in CapEff".to_string());
        }

        let filesystem_magic = linux_statfs_magic(&canonical);
        let (filesystem_name, filesystem_supports_idmap) = match (filesystem_magic, kernel_version) {
            (Some(magic), Some(kv)) => {
                let (name, supported, reason) = classify_filesystem_idmap_support(magic, kv);
                if let Some(msg) = reason {
                    diagnostics.push(msg.to_string());
                }
                (name.to_string(), supported)
            }
            (None, _) => {
                diagnostics.push(format!("statfs failed on '{}' (path missing or inaccessible)", canonical.display()));
                (mountinfo_fstype.clone().unwrap_or_else(|| "unknown".to_string()), false)
            }
            (Some(_), None) => {
                diagnostics
                    .push("could not determine Linux kernel version from /proc/sys/kernel/osrelease".to_string());
                (mountinfo_fstype.clone().unwrap_or_else(|| "unknown".to_string()), false)
            }
        };

        let overall_supported = kernel_supports_idmap && filesystem_supports_idmap && has_cap_sys_admin;

        IdmapSupportReport {
            schema: IDMAP_SUPPORT_REPORT_SCHEMA_V1.to_string(),
            probed_path: canonical,
            os_release,
            kernel_version,
            kernel_supports_idmap,
            kernel_supports_tmpfs_overlay_idmap,
            filesystem_magic,
            filesystem_name,
            filesystem_supports_idmap,
            mountinfo_fstype,
            has_cap_sys_admin,
            overall_supported,
            diagnostics,
        }
    }
}

/// Pure policy state evaluator: decides the resulting [`IdmapStoreState`] from a validated
/// [`IdmapMappingPlan`] and an [`IdmapSupportReport`] without executing any mount syscall.
pub fn resolve_store_state(
    plan: &IdmapMappingPlan,
    probe: &IdmapSupportReport,
) -> Result<IdmapStoreState, IdmapStoreError> {
    match &plan.view_mode {
        StoreViewMode::DirectUnprivileged { store_dir } => Ok(IdmapStoreState::FallbackDirectUnprivileged {
            store_dir: store_dir.clone(),
            reason: "configured for direct unprivileged store access".to_string(),
        }),
        StoreViewMode::IdmappedRootReadOnly {
            mount_point,
            backing_store,
            allow_fallback_direct,
        } => {
            if probe.overall_supported {
                return Ok(IdmapStoreState::Planned {
                    backing_store: backing_store.clone(),
                    mount_point: mount_point.clone(),
                });
            }
            let reason = if probe.diagnostics.is_empty() {
                "host does not support idmapped mounts".to_string()
            } else {
                probe.diagnostics.join("; ")
            };
            if *allow_fallback_direct {
                Ok(IdmapStoreState::FallbackDirectUnprivileged {
                    store_dir: backing_store.clone(),
                    reason,
                })
            } else {
                Ok(IdmapStoreState::FailedClosed { reason })
            }
        }
    }
}

/// Attempts to apply an idmapped read-only store view if the host kernel, filesystem, and
/// privileges support it; otherwise fails closed with a typed [`IdmapStoreError`]
/// (`KernelTooOld`, `UnsupportedFilesystem`, or `PermissionDenied`) rather than crashing.
///
/// For `StoreViewMode::DirectUnprivileged`, returns [`IdmapStoreState::FallbackDirectUnprivileged`]
/// immediately without invoking privileged mount syscalls.
pub fn apply_idmap_mount_if_capable(plan: &IdmapMappingPlan) -> Result<IdmapStoreState, IdmapStoreError> {
    let StoreViewMode::IdmappedRootReadOnly { backing_store, .. } = &plan.view_mode else {
        return Ok(plan.initial_state());
    };

    #[cfg(not(target_os = "linux"))]
    {
        let _ = backing_store;
        return Err(IdmapStoreError::UnsupportedPlatform);
    }

    #[cfg(target_os = "linux")]
    {
        let probe = probe_idmap_mount_support(backing_store);
        verify_probe_for_apply(backing_store, &probe)?;
        // All kernel, filesystem, and CAP_SYS_ADMIN checks passed; actually attaching
        // MOUNT_ATTR_IDMAP requires a prepared userns fd mapping store_uid->0 and store_gid->0.
        Err(IdmapStoreError::MissingUserNamespaceFd)
    }
}

/// Applies `plan` if capable, or falls back to [`IdmapStoreState::FallbackDirectUnprivileged`]
/// **only** when `allow_fallback_direct == true`. Fails closed otherwise.
pub fn apply_or_fallback_idmap_mount(plan: &IdmapMappingPlan) -> Result<IdmapStoreState, IdmapStoreError> {
    match apply_idmap_mount_if_capable(plan) {
        Ok(state) => Ok(state),
        Err(err) => match &plan.view_mode {
            StoreViewMode::IdmappedRootReadOnly {
                backing_store,
                allow_fallback_direct: true,
                ..
            } => Ok(IdmapStoreState::FallbackDirectUnprivileged {
                store_dir: backing_store.clone(),
                reason: err.to_string(),
            }),
            _ => Err(err),
        },
    }
}

#[cfg(target_os = "linux")]
fn verify_probe_for_apply(backing_store: &Path, probe: &IdmapSupportReport) -> Result<(), IdmapStoreError> {
    if !probe.kernel_supports_idmap {
        return Err(IdmapStoreError::KernelTooOld {
            found: probe.os_release.clone().unwrap_or_else(|| "unknown".to_string()),
            minimum_required: "5.12",
        });
    }
    if !probe.filesystem_supports_idmap {
        let reason = probe
            .diagnostics
            .iter()
            .find(|d| !d.contains("CAP_SYS_ADMIN"))
            .cloned()
            .unwrap_or_else(|| "filesystem does not support MOUNT_ATTR_IDMAP".to_string());
        return Err(IdmapStoreError::UnsupportedFilesystem {
            path: backing_store.to_path_buf(),
            filesystem: probe.filesystem_name.clone(),
            reason,
        });
    }
    if !probe.has_cap_sys_admin {
        return Err(IdmapStoreError::PermissionDenied {
            operation: "open_tree/mount_setattr/move_mount",
            detail: "CAP_SYS_ADMIN is required to attach MOUNT_ATTR_IDMAP".to_string(),
        });
    }
    Ok(())
}

/// Privileged Linux execution path for `open_tree` -> `mount_setattr(MOUNT_ATTR_IDMAP)` ->
/// `move_mount` using a caller-prepared user-namespace file descriptor.
///
/// Always fails closed with `KernelTooOld` / `UnsupportedFilesystem` / `PermissionDenied` when
/// the process lacks the required kernel, filesystem, or `CAP_SYS_ADMIN` prerequisites.
#[cfg(target_os = "linux")]
pub fn apply_idmap_mount_with_userns_fd(
    plan: &IdmapMappingPlan,
    userns_fd: std::os::fd::BorrowedFd<'_>,
) -> Result<IdmapStoreState, IdmapStoreError> {
    use std::ffi::CString;
    use std::os::fd::AsRawFd;
    use std::os::fd::FromRawFd;
    use std::os::fd::OwnedFd;
    use std::os::unix::ffi::OsStrExt;

    let StoreViewMode::IdmappedRootReadOnly {
        mount_point,
        backing_store,
        ..
    } = &plan.view_mode
    else {
        return Ok(plan.initial_state());
    };

    let probe = probe_idmap_mount_support(backing_store);
    verify_probe_for_apply(backing_store, &probe)?;

    let c_backing = CString::new(backing_store.as_os_str().as_bytes()).map_err(|_| IdmapStoreError::InvalidPath {
        role: "backing_store",
        path: backing_store.clone(),
        reason: "path contains interior NUL byte".to_string(),
    })?;
    let c_mount = CString::new(mount_point.as_os_str().as_bytes()).map_err(|_| IdmapStoreError::InvalidPath {
        role: "mount_point",
        path: mount_point.clone(),
        reason: "path contains interior NUL byte".to_string(),
    })?;
    let c_empty = CString::new("").expect("empty CString is valid");

    let open_flags = OPEN_TREE_CLONE | OPEN_TREE_CLOEXEC;
    // SAFETY: `c_backing` is a valid NUL-terminated path pointer and `open_tree(2)` takes
    // `(int dfd, const char *filename, unsigned int flags)`. Return value is checked for `< 0`
    // before wrapping in `OwnedFd` for deterministic RAII close.
    let tree_fd_raw = unsafe { libc::syscall(libc::SYS_open_tree, libc::AT_FDCWD, c_backing.as_ptr(), open_flags) };
    if tree_fd_raw < 0 {
        return Err(classify_linux_errno("open_tree", backing_store, &probe));
    }
    // SAFETY: `tree_fd_raw >= 0` is a freshly opened detached mount fd owned exclusively here.
    let tree_fd = unsafe { OwnedFd::from_raw_fd(tree_fd_raw as i32) };

    let mut attr = LinuxMountAttr::for_store_idmap(userns_fd.as_raw_fd() as u64);
    // SAFETY: `tree_fd` is an open detached mount fd, `c_empty` is a valid NUL-terminated empty
    // string matching `AT_EMPTY_PATH`, and `&mut attr` points to a valid `LinuxMountAttr` struct
    // whose exact byte size is passed as argument 5.
    let setattr_rc = unsafe {
        libc::syscall(
            libc::SYS_mount_setattr,
            tree_fd.as_raw_fd(),
            c_empty.as_ptr(),
            libc::AT_EMPTY_PATH,
            &mut attr as *mut LinuxMountAttr,
            std::mem::size_of::<LinuxMountAttr>(),
        )
    };
    if setattr_rc < 0 {
        return Err(classify_linux_errno("mount_setattr", backing_store, &probe));
    }

    // SAFETY: `tree_fd` is an open detached mount fd, `c_empty` matches `MOVE_MOUNT_F_EMPTY_PATH`,
    // and `c_mount` is a valid NUL-terminated target mount-point path.
    let move_rc = unsafe {
        libc::syscall(
            libc::SYS_move_mount,
            tree_fd.as_raw_fd(),
            c_empty.as_ptr(),
            libc::AT_FDCWD,
            c_mount.as_ptr(),
            MOVE_MOUNT_F_EMPTY_PATH,
        )
    };
    if move_rc < 0 {
        return Err(classify_linux_errno("move_mount", mount_point, &probe));
    }

    Ok(IdmapStoreState::MountedIdmappedReadOnly {
        backing_store: backing_store.clone(),
        mount_point: mount_point.clone(),
        mapped_owner_uid: plan.store_uid,
        mapped_owner_gid: plan.store_gid,
    })
}

#[cfg(target_os = "linux")]
fn classify_linux_errno(operation: &'static str, path: &Path, probe: &IdmapSupportReport) -> IdmapStoreError {
    let err = std::io::Error::last_os_error();
    match err.raw_os_error() {
        Some(libc::EPERM | libc::EACCES) => IdmapStoreError::PermissionDenied {
            operation,
            detail: err.to_string(),
        },
        Some(libc::ENOSYS) => IdmapStoreError::KernelTooOld {
            found: probe.os_release.clone().unwrap_or_else(|| "unknown".to_string()),
            minimum_required: "5.12",
        },
        Some(libc::EOPNOTSUPP | libc::EINVAL) => IdmapStoreError::UnsupportedFilesystem {
            path: path.to_path_buf(),
            filesystem: probe.filesystem_name.clone(),
            reason: err.to_string(),
        },
        _ => IdmapStoreError::SyscallFailed {
            operation,
            detail: err.to_string(),
        },
    }
}

#[cfg(target_os = "linux")]
fn linux_statfs_magic(path: &Path) -> Option<u64> {
    use std::ffi::CString;
    use std::mem::MaybeUninit;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat = MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: `c_path` is a valid NUL-terminated path and `stat.as_mut_ptr()` is a properly
    // aligned writable pointer to `libc::statfs`. We only read `stat.assume_init()` when
    // `libc::statfs` returns `0`.
    let rc = unsafe { libc::statfs(c_path.as_ptr(), stat.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    // SAFETY: `libc::statfs` succeeded (`rc == 0`), initializing `stat`.
    let initialized = unsafe { stat.assume_init() };
    Some(initialized.f_type as u64)
}

fn validate_store_path(path: &Path, role: &'static str) -> Result<(), IdmapStoreError> {
    if !path.is_absolute() {
        return Err(IdmapStoreError::InvalidPath {
            role,
            path: path.to_path_buf(),
            reason: "path must be absolute".to_string(),
        });
    }
    let mut normal_components = 0usize;
    for component in path.components() {
        match component {
            Component::ParentDir => {
                return Err(IdmapStoreError::InvalidPath {
                    role,
                    path: path.to_path_buf(),
                    reason: "path must not contain '..' parent directory traversal".to_string(),
                });
            }
            Component::Normal(_) => {
                normal_components += 1;
            }
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    if normal_components == 0 {
        return Err(IdmapStoreError::InvalidPath {
            role,
            path: path.to_path_buf(),
            reason: "path must not be filesystem root '/'".to_string(),
        });
    }
    Ok(())
}

fn normalize_lexical_components(path: &Path) -> Vec<&std::ffi::OsStr> {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(seg) => Some(seg),
            _ => None,
        })
        .collect()
}

/// Returns `true` if `a` and `b` are equal or either path is an ancestor of the other.
fn paths_overlap_lexically(a: &Path, b: &Path) -> bool {
    let ca = normalize_lexical_components(a);
    let cb = normalize_lexical_components(b);
    ca.starts_with(&cb) || cb.starts_with(&ca)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mount_attr_struct_matches_linux_uapi_size() {
        assert_eq!(std::mem::size_of::<LinuxMountAttr>(), 32);
        let attr = LinuxMountAttr::for_store_idmap(7);
        assert_eq!(attr.attr_set, STORE_IDMAP_MOUNT_ATTRS);
        assert_eq!(attr.userns_fd, 7);
    }

    #[test]
    fn kernel_version_parsing_and_thresholds() {
        let old = parse_kernel_version("5.11.22-generic").unwrap();
        assert!(!old.supports_idmap());
        assert!(!old.supports_tmpfs_overlay_idmap());

        let base = parse_kernel_version("5.12.0").unwrap();
        assert!(base.supports_idmap());
        assert!(!base.supports_tmpfs_overlay_idmap());

        let modern = parse_kernel_version("6.18.60-nixos+custom").unwrap();
        assert_eq!(modern, KernelVersion {
            major: 6,
            minor: 18,
            patch: 60,
        });
        assert!(modern.supports_idmap());
        assert!(modern.supports_tmpfs_overlay_idmap());
    }

    #[test]
    fn filesystem_idmap_support_matrix() {
        let k511 = KernelVersion {
            major: 5,
            minor: 11,
            patch: 0,
        };
        let k512 = KernelVersion {
            major: 5,
            minor: 12,
            patch: 0,
        };
        let k519 = KernelVersion {
            major: 5,
            minor: 19,
            patch: 0,
        };

        assert!(!classify_filesystem_idmap_support(fs_magic::EXT4_SUPER_MAGIC, k511).1);
        assert!(classify_filesystem_idmap_support(fs_magic::EXT4_SUPER_MAGIC, k512).1);
        assert!(!classify_filesystem_idmap_support(fs_magic::TMPFS_MAGIC, k512).1);
        assert!(classify_filesystem_idmap_support(fs_magic::TMPFS_MAGIC, k519).1);
        assert!(!classify_filesystem_idmap_support(fs_magic::OVERLAYFS_SUPER_MAGIC, k512).1);
        assert!(classify_filesystem_idmap_support(fs_magic::OVERLAYFS_SUPER_MAGIC, k519).1);
        assert!(!classify_filesystem_idmap_support(fs_magic::FUSE_SUPER_MAGIC, k519).1);
        assert!(!classify_filesystem_idmap_support(fs_magic::NFS_SUPER_MAGIC, k519).1);
    }

    #[test]
    fn cap_eff_and_mountinfo_parsers() {
        let unpriv = "Name:\ttest\nCapEff:\t0000000000000000\n";
        assert!(!parse_cap_eff_has_sys_admin(unpriv));

        let cap_admin = "Name:\ttest\nCapEff:\t0000000000200000\n";
        assert!(parse_cap_eff_has_sys_admin(cap_admin));

        let mountinfo = "\
22 1 0:20 / / rw,relatime shared:1 - ext4 /dev/nvme0n1p2 rw\n\
35 22 0:31 / /tmp rw,nosuid,nodev - tmpfs tmpfs rw\n\
41 22 0:40 / /mantle/store ro,nosuid,nodev - ext4 /dev/nvme0n1p2 rw\n";
        assert_eq!(find_mountinfo_fstype(mountinfo, Path::new("/tmp/build-123")).as_deref(), Some("tmpfs"));
        assert_eq!(find_mountinfo_fstype(mountinfo, Path::new("/mantle/store/abc")).as_deref(), Some("ext4"));
    }
}
