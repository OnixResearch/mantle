#![forbid(unsafe_code)]
//! Per-build subordinate UID/GID broker and ekabuild-style anchor-fd handoff contract
//! (`mantle.subuid-broker.v1`).
//!
//! Parses `/etc/subuid` and `/etc/subgid` tables strictly, validates disjointness from host
//! `root` (`0`) and the unprivileged store owner, and deterministically allocates lowest-free
//! `(uid_base, gid_base, width)` build slots protected by RAII [`SubuidLease`] guards.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;

use serde::Deserialize;
use serde::Serialize;

/// Canonical schema identifier for rendered user-namespace ID-map specifications.
pub const SUBUID_BROKER_SCHEMA_V1: &str = "mantle.subuid-broker.v1";

/// Canonical schema identifier for ekabuild-style anchor-fd spawn handoff contracts.
pub const SPAWN_ANCHOR_SCHEMA_V1: &str = "mantle.subuid-spawn-anchor.v1";

/// Default inside-namespace UID assigned to the isolated build process.
///
/// Inside UID `0` is reserved for the read-only store-owner projection (`0 -> store_owner_uid`),
/// while inside UID `1..1+width` maps the leased subordinate UID slice.
pub const DEFAULT_BUILD_UID_INSIDE: u32 = 1;

/// Default inside-namespace GID assigned to the isolated build process.
pub const DEFAULT_BUILD_GID_INSIDE: u32 = 1;

/// Minimum file descriptor number allowed for an inherited anchor dirfd (never clobber stdio).
pub const MIN_INHERITED_ANCHOR_FD: u32 = 3;

/// Fail-closed diagnostics for `/etc/subuid` / `/etc/subgid` parsing and slot brokering.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SubuidError {
    /// Configured subordinate ID ranges do not supply enough IDs for `max_concurrent_slots`.
    #[error("insufficient {kind} subordinate IDs: required {required_ids} IDs, only {available_ids} available")]
    InsufficientSubids {
        required_ids: u64,
        available_ids: u64,
        kind: &'static str,
    },

    /// Every configured concurrent build slot is currently leased.
    #[error("subuid slot pool exhausted: {active_slots}/{max_concurrent_slots} concurrent build slots active")]
    PoolExhausted {
        max_concurrent_slots: usize,
        active_slots: usize,
    },

    /// A subordinate ID range or mapping overlaps host root (`0`) or the unprivileged store owner.
    #[error("{kind} {id} overlaps forbidden host identity: {reason}")]
    OverlapWithRootOrOwner {
        id: u32,
        kind: &'static str,
        reason: String,
    },

    /// An entry in `/etc/subuid` or `/etc/subgid` is syntactically invalid or overflows `u32`.
    #[error("malformed subid entry on line {line}: {reason}")]
    MalformedSubidEntry { line: usize, reason: String },

    /// The subordinate UID and GID pools yield a different number of `slot_width` build slots.
    #[error(
        "mismatched subuid/subgid slot span for slot_width={slot_width}: subuid yields {uid_slots} slots, subgid yields {gid_slots} slots"
    )]
    MismatchedUidGidSpan {
        uid_slots: usize,
        gid_slots: usize,
        slot_width: u32,
    },

    /// Invalid broker or spawn-anchor configuration parameter.
    #[error("invalid subuid broker configuration: {reason}")]
    InvalidConfig { reason: String },
}

/// A validated `/etc/subuid` or `/etc/subgid` subordinate ID range (`owner:start:count`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubidRange {
    /// Owner username or numeric UID/GID string from column 1.
    pub owner: String,
    /// First subordinate host ID in this range (inclusive).
    pub start: u32,
    /// Number of contiguous subordinate host IDs in this range (`>= 1`).
    pub count: u32,
}

impl SubidRange {
    /// Constructs and validates a [`SubidRange`], rejecting empty owners, zero counts,
    /// and ranges that overflow `u32` (which also keeps `u32::MAX` / `INVALID_UID` unmapped).
    pub fn new(owner: impl Into<String>, start: u32, count: u32) -> Result<Self, SubuidError> {
        let owner = owner.into();
        validate_owner_token(&owner, 0)?;
        if count == 0 {
            return Err(SubuidError::MalformedSubidEntry {
                line: 0,
                reason: "subordinate ID count must be >= 1".to_string(),
            });
        }
        if start.checked_add(count).is_none() {
            return Err(SubuidError::MalformedSubidEntry {
                line: 0,
                reason: format!("subordinate ID range {start}+{count} overflows u32"),
            });
        }
        Ok(Self { owner, start, count })
    }

    /// Exclusive upper bound (`start + count`), checked against `u32` overflow.
    pub fn end_exclusive(&self) -> Result<u32, SubuidError> {
        self.start.checked_add(self.count).ok_or_else(|| SubuidError::MalformedSubidEntry {
            line: 0,
            reason: format!("subordinate ID range {}+{} overflows u32", self.start, self.count),
        })
    }

    /// Inclusive upper bound (`start + count - 1`), checked against zero count and overflow.
    pub fn end_inclusive(&self) -> Result<u32, SubuidError> {
        if self.count == 0 {
            return Err(SubuidError::MalformedSubidEntry {
                line: 0,
                reason: "subordinate ID count must be >= 1".to_string(),
            });
        }
        let end_excl = self.end_exclusive()?;
        Ok(end_excl - 1)
    }

    /// Returns `true` if `id` falls within `[start, start + count)`.
    pub fn contains(&self, id: u32) -> bool {
        let id64 = u64::from(id);
        let start64 = u64::from(self.start);
        let end64 = start64 + u64::from(self.count);
        id64 >= start64 && id64 < end64
    }

    /// Returns `true` if this range's owner matches `owner_user` or numeric `owner_uid`.
    pub fn matches_owner(&self, owner_user: &str, owner_uid: Option<u32>) -> bool {
        if self.owner == owner_user {
            return true;
        }
        match owner_uid {
            Some(uid) => self.owner.parse::<u32>().ok() == Some(uid),
            None => false,
        }
    }
}

fn validate_owner_token(owner: &str, line: usize) -> Result<(), SubuidError> {
    if owner.is_empty() {
        return Err(SubuidError::MalformedSubidEntry {
            line,
            reason: "owner field is empty".to_string(),
        });
    }
    if owner.bytes().any(|b| !b.is_ascii_graphic() || b == b':') {
        return Err(SubuidError::MalformedSubidEntry {
            line,
            reason: format!("owner field '{owner}' contains whitespace, control, or non-ASCII characters"),
        });
    }
    if owner.bytes().all(|b| b.is_ascii_digit()) && owner.parse::<u32>().is_err() {
        return Err(SubuidError::MalformedSubidEntry {
            line,
            reason: format!("numeric owner '{owner}' overflows u32"),
        });
    }
    Ok(())
}

fn parse_strict_u32(field: &str, field_name: &'static str, line: usize) -> Result<u32, SubuidError> {
    if field.is_empty() || !field.bytes().all(|b| b.is_ascii_digit()) {
        return Err(SubuidError::MalformedSubidEntry {
            line,
            reason: format!("{field_name} field '{field}' must be an unsigned base-10 integer"),
        });
    }
    field.parse::<u32>().map_err(|_| SubuidError::MalformedSubidEntry {
        line,
        reason: format!("{field_name} field '{field}' overflows u32"),
    })
}

/// Strictly parses `/etc/subuid` or `/etc/subgid` file contents.
///
/// Rules:
/// - Blank lines and `#` comment lines (after leading whitespace) are ignored.
/// - Every active line must contain strictly 3 colon-separated fields: `owner:start:count`.
/// - `owner` may be a username or a numeric `u32` UID/GID (no embedded whitespace).
/// - `count` must be non-zero, and `start.checked_add(count)` must not overflow `u32`.
pub fn parse_subid_table(content: &str) -> Result<Vec<SubidRange>, SubuidError> {
    let mut ranges = Vec::new();

    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        let mut parts = trimmed.split(':');
        let owner = parts.next().ok_or_else(|| SubuidError::MalformedSubidEntry {
            line: line_no,
            reason: "missing owner field".to_string(),
        })?;
        let start_str = parts.next().ok_or_else(|| SubuidError::MalformedSubidEntry {
            line: line_no,
            reason: "expected 3 colon-separated fields (owner:start:count)".to_string(),
        })?;
        let count_str = parts.next().ok_or_else(|| SubuidError::MalformedSubidEntry {
            line: line_no,
            reason: "expected 3 colon-separated fields (owner:start:count)".to_string(),
        })?;
        if parts.next().is_some() {
            return Err(SubuidError::MalformedSubidEntry {
                line: line_no,
                reason: "too many colon-separated fields (expected owner:start:count)".to_string(),
            });
        }

        validate_owner_token(owner, line_no)?;
        let start = parse_strict_u32(start_str, "start", line_no)?;
        let count = parse_strict_u32(count_str, "count", line_no)?;

        if count == 0 {
            return Err(SubuidError::MalformedSubidEntry {
                line: line_no,
                reason: "subordinate ID count must be >= 1".to_string(),
            });
        }
        if start.checked_add(count).is_none() {
            return Err(SubuidError::MalformedSubidEntry {
                line: line_no,
                reason: format!("subordinate ID range {start}+{count} overflows u32"),
            });
        }

        ranges.push(SubidRange {
            owner: owner.to_string(),
            start,
            count,
        });
    }

    Ok(ranges)
}

/// Filters parsed `/etc/subuid` or `/etc/subgid` ranges to those belonging to `owner_user`
/// or matching numeric `owner_uid`.
pub fn filter_subid_ranges_for_owner(
    ranges: &[SubidRange],
    owner_user: &str,
    owner_uid: Option<u32>,
) -> Vec<SubidRange> {
    ranges.iter().filter(|range| range.matches_owner(owner_user, owner_uid)).cloned().collect()
}

/// Configuration for [`SubuidBroker`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubuidPoolConfig {
    /// Host user that owns the subordinate ID delegation (username or numeric UID string).
    pub owner_user: String,
    /// Optional numeric UID of the unprivileged store owner; must be disjoint from leased UIDs.
    pub store_owner_uid: Option<u32>,
    /// Optional numeric GID of the unprivileged store owner; must be disjoint from leased GIDs.
    pub store_owner_gid: Option<u32>,
    /// Subordinate UID ranges (either pre-filtered or parsed directly from `/etc/subuid`).
    pub subuid_ranges: Vec<SubidRange>,
    /// Subordinate GID ranges (either pre-filtered or parsed directly from `/etc/subgid`).
    pub subgid_ranges: Vec<SubidRange>,
    /// Contiguous host IDs per build slot (e.g. `1` for flat single-UID builds or `65536` for
    /// nested userns).
    pub slot_width: u32,
    /// Maximum concurrent build slots allowed to be leased simultaneously.
    pub max_concurrent_slots: usize,
    /// When `true`, rejects any subordinate range overlapping `store_owner_uid`/`store_owner_gid`.
    /// Note: host UID/GID `0` (root) is ALWAYS rejected unconditionally.
    pub require_disjoint_from_owner: bool,
}

/// A deterministic `(uid_base, gid_base, width)` build slot in the pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubuidSlot {
    /// Deterministic 0-based slot index within the broker.
    pub slot_index: usize,
    /// Base host UID assigned to this slot.
    pub uid_base: u32,
    /// Base host GID assigned to this slot.
    pub gid_base: u32,
    /// Number of contiguous IDs in this slot.
    pub width: u32,
}

impl SubuidSlot {
    /// Exclusive upper bound of the host UID range.
    pub const fn uid_end_exclusive(self) -> u32 {
        self.uid_base + self.width
    }

    /// Exclusive upper bound of the host GID range.
    pub const fn gid_end_exclusive(self) -> u32 {
        self.gid_base + self.width
    }
}

/// A single `(inside_id, outside_id, length)` user-namespace ID-map extent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdmapExtent {
    pub inside_id: u32,
    pub outside_id: u32,
    pub length: u32,
}

impl IdmapExtent {
    /// Formats this extent as a `/proc/<pid>/uid_map` or `gid_map` line.
    pub fn to_proc_line(self) -> String {
        format!("{} {} {}", self.inside_id, self.outside_id, self.length)
    }

    /// Appends the three `newuidmap`/`newgidmap` CLI arguments for this extent.
    pub fn extend_newidmap_args(self, out: &mut Vec<String>) {
        out.push(self.inside_id.to_string());
        out.push(self.outside_id.to_string());
        out.push(self.length.to_string());
    }
}

/// Pure rendered specification for `newuidmap`/`newgidmap` and `/proc/<pid>/{uid,gid}_map`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdmapRenderSpec {
    pub schema: String,
    pub slot_index: usize,
    pub store_owner_uid: u32,
    pub store_owner_gid: u32,
    pub build_uid_inside: u32,
    pub build_gid_inside: u32,
    pub uid_extents: Vec<IdmapExtent>,
    pub gid_extents: Vec<IdmapExtent>,
    pub proc_uid_map_lines: Vec<String>,
    pub proc_gid_map_lines: Vec<String>,
    pub newuidmap_extent_args: Vec<String>,
    pub newgidmap_extent_args: Vec<String>,
}

impl IdmapRenderSpec {
    /// Builds the full argument vector for `newuidmap <pid> <extents...>`.
    pub fn newuidmap_argv(&self, pid: u32) -> Vec<String> {
        let mut argv = Vec::with_capacity(2 + self.newuidmap_extent_args.len());
        argv.push("newuidmap".to_string());
        argv.push(pid.to_string());
        argv.extend(self.newuidmap_extent_args.iter().cloned());
        argv
    }

    /// Builds the full argument vector for `newgidmap <pid> <extents...>`.
    pub fn newgidmap_argv(&self, pid: u32) -> Vec<String> {
        let mut argv = Vec::with_capacity(2 + self.newgidmap_extent_args.len());
        argv.push("newgidmap".to_string());
        argv.push(pid.to_string());
        argv.extend(self.newgidmap_extent_args.iter().cloned());
        argv
    }

    /// Renders `/proc/<pid>/uid_map` file content (newline-terminated).
    pub fn render_proc_uid_map(&self) -> String {
        let mut out = self.proc_uid_map_lines.join("\n");
        out.push('\n');
        out
    }

    /// Renders `/proc/<pid>/gid_map` file content (newline-terminated).
    pub fn render_proc_gid_map(&self) -> String {
        let mut out = self.proc_gid_map_lines.join("\n");
        out.push('\n');
        out
    }
}

/// Ekabuild-style anchor-fd (`O_PATH` / dirfd) handoff contract for build launches.
///
/// By keeping an `O_PATH | O_DIRECTORY | O_NOFOLLOW` anchor directory descriptor open across
/// launches and reusing a prepared user-namespace mapping, hot-path build spawns avoid
/// re-entering `unshare` or privileged `newuidmap` helpers per action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpawnAnchorSpec {
    pub schema: String,
    pub slot_index: usize,
    pub build_uid_outside: u32,
    pub build_gid_outside: u32,
    pub build_uid_inside: u32,
    pub build_gid_inside: u32,
    pub id_width: u32,
    pub anchor_open_flags: Vec<String>,
    pub anchor_dir_path: PathBuf,
    pub inherited_anchor_fd: u32,
    pub store_view_mount: PathBuf,
    pub reuse_persistent_userns: bool,
    pub idmap_spec: IdmapRenderSpec,
}

#[derive(Debug)]
struct SubuidBrokerState {
    owner_user: String,
    slot_width: u32,
    slots: Vec<SubuidSlot>,
    free_slots: Mutex<BTreeSet<usize>>,
}

/// Thread-safe, deterministic lowest-free-slot subordinate UID/GID broker.
#[derive(Debug, Clone)]
pub struct SubuidBroker {
    state: Arc<SubuidBrokerState>,
}

/// RAII lease guard holding an exclusive `(uid_base, gid_base, width)` build slot.
///
/// Automatically returns its slot to the broker's free set on [`Drop`], including during
/// stack unwinding from a panic. Intentionally non-`Clone` and non-`Copy` to enforce linear
/// ownership of the leased host UID/GID range.
#[derive(Debug)]
pub struct SubuidLease {
    state: Arc<SubuidBrokerState>,
    slot: SubuidSlot,
}

impl Drop for SubuidLease {
    fn drop(&mut self) {
        let mut free = self.state.free_slots.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        free.insert(self.slot.slot_index);
    }
}

impl SubuidLease {
    /// Returns the full leased slot descriptor.
    pub const fn slot(&self) -> SubuidSlot {
        self.slot
    }

    /// Returns the deterministic 0-based slot index.
    pub const fn slot_index(&self) -> usize {
        self.slot.slot_index
    }

    /// Returns the leased base host UID.
    pub const fn uid_base(&self) -> u32 {
        self.slot.uid_base
    }

    /// Returns the leased base host GID.
    pub const fn gid_base(&self) -> u32 {
        self.slot.gid_base
    }

    /// Returns the contiguous ID width of this lease.
    pub const fn width(&self) -> u32 {
        self.slot.width
    }

    /// Returns the exclusive upper bound of the leased host UID range.
    pub const fn uid_end_exclusive(&self) -> u32 {
        self.slot.uid_end_exclusive()
    }

    /// Returns the exclusive upper bound of the leased host GID range.
    pub const fn gid_end_exclusive(&self) -> u32 {
        self.slot.gid_end_exclusive()
    }

    /// Renders exact `newuidmap` / `newgidmap` arguments and `/proc/<pid>/{uid,gid}_map` lines
    /// projecting `store_owner_uid:store_owner_gid` to namespace `0:0` and this lease to
    /// inside IDs `1..1+width`.
    ///
    /// Fails closed if `store_owner_uid` or `store_owner_gid` is `0` (host root) or overlaps
    /// the leased subordinate ID range.
    pub fn render_idmap_spec(
        &self,
        store_owner_uid: u32,
        store_owner_gid: u32,
    ) -> Result<IdmapRenderSpec, SubuidError> {
        if store_owner_uid == 0 {
            return Err(SubuidError::OverlapWithRootOrOwner {
                id: 0,
                kind: "uid",
                reason: "store_owner_uid must be non-zero for unprivileged store ownership".to_string(),
            });
        }
        if store_owner_gid == 0 {
            return Err(SubuidError::OverlapWithRootOrOwner {
                id: 0,
                kind: "gid",
                reason: "store_owner_gid must be non-zero for unprivileged store ownership".to_string(),
            });
        }
        if DEFAULT_BUILD_UID_INSIDE.checked_add(self.slot.width).is_none() {
            return Err(SubuidError::InvalidConfig {
                reason: format!("inside UID mapping {}+{} overflows u32", DEFAULT_BUILD_UID_INSIDE, self.slot.width),
            });
        }
        if id_in_half_open_range(store_owner_uid, self.slot.uid_base, self.slot.width) {
            return Err(SubuidError::OverlapWithRootOrOwner {
                id: store_owner_uid,
                kind: "uid",
                reason: format!(
                    "store_owner_uid {store_owner_uid} falls inside leased subuid slot [{}, {})",
                    self.slot.uid_base,
                    self.slot.uid_end_exclusive()
                ),
            });
        }
        if id_in_half_open_range(store_owner_gid, self.slot.gid_base, self.slot.width) {
            return Err(SubuidError::OverlapWithRootOrOwner {
                id: store_owner_gid,
                kind: "gid",
                reason: format!(
                    "store_owner_gid {store_owner_gid} falls inside leased subgid slot [{}, {})",
                    self.slot.gid_base,
                    self.slot.gid_end_exclusive()
                ),
            });
        }

        let uid_extents = vec![
            IdmapExtent {
                inside_id: 0,
                outside_id: store_owner_uid,
                length: 1,
            },
            IdmapExtent {
                inside_id: DEFAULT_BUILD_UID_INSIDE,
                outside_id: self.slot.uid_base,
                length: self.slot.width,
            },
        ];
        let gid_extents = vec![
            IdmapExtent {
                inside_id: 0,
                outside_id: store_owner_gid,
                length: 1,
            },
            IdmapExtent {
                inside_id: DEFAULT_BUILD_GID_INSIDE,
                outside_id: self.slot.gid_base,
                length: self.slot.width,
            },
        ];

        let proc_uid_map_lines = uid_extents.iter().map(|e| e.to_proc_line()).collect();
        let proc_gid_map_lines = gid_extents.iter().map(|e| e.to_proc_line()).collect();

        let mut newuidmap_extent_args = Vec::with_capacity(uid_extents.len() * 3);
        for extent in &uid_extents {
            extent.extend_newidmap_args(&mut newuidmap_extent_args);
        }
        let mut newgidmap_extent_args = Vec::with_capacity(gid_extents.len() * 3);
        for extent in &gid_extents {
            extent.extend_newidmap_args(&mut newgidmap_extent_args);
        }

        Ok(IdmapRenderSpec {
            schema: SUBUID_BROKER_SCHEMA_V1.to_string(),
            slot_index: self.slot.slot_index,
            store_owner_uid,
            store_owner_gid,
            build_uid_inside: DEFAULT_BUILD_UID_INSIDE,
            build_gid_inside: DEFAULT_BUILD_GID_INSIDE,
            uid_extents,
            gid_extents,
            proc_uid_map_lines,
            proc_gid_map_lines,
            newuidmap_extent_args,
            newgidmap_extent_args,
        })
    }

    /// Constructs the ekabuild-style [`SpawnAnchorSpec`] describing the `O_PATH`/dirfd handoff
    /// contract for launching a build in this leased slot without re-entering `unshare` or
    /// privileged helpers on hot paths.
    pub fn build_spawn_anchor_spec(
        &self,
        store_owner_uid: u32,
        store_owner_gid: u32,
        anchor_dir_path: PathBuf,
        store_view_mount: PathBuf,
        inherited_anchor_fd: u32,
    ) -> Result<SpawnAnchorSpec, SubuidError> {
        if inherited_anchor_fd < MIN_INHERITED_ANCHOR_FD {
            return Err(SubuidError::InvalidConfig {
                reason: format!(
                    "inherited_anchor_fd {inherited_anchor_fd} must be >= {MIN_INHERITED_ANCHOR_FD} (stdio descriptors 0..2 are reserved)"
                ),
            });
        }
        if !anchor_dir_path.is_absolute() {
            return Err(SubuidError::InvalidConfig {
                reason: format!("anchor_dir_path '{}' must be an absolute path", anchor_dir_path.display()),
            });
        }
        if !store_view_mount.is_absolute() {
            return Err(SubuidError::InvalidConfig {
                reason: format!("store_view_mount '{}' must be an absolute path", store_view_mount.display()),
            });
        }

        let idmap_spec = self.render_idmap_spec(store_owner_uid, store_owner_gid)?;
        Ok(SpawnAnchorSpec {
            schema: SPAWN_ANCHOR_SCHEMA_V1.to_string(),
            slot_index: self.slot.slot_index,
            build_uid_outside: self.slot.uid_base,
            build_gid_outside: self.slot.gid_base,
            build_uid_inside: DEFAULT_BUILD_UID_INSIDE,
            build_gid_inside: DEFAULT_BUILD_GID_INSIDE,
            id_width: self.slot.width,
            anchor_open_flags: vec![
                "O_PATH".to_string(),
                "O_DIRECTORY".to_string(),
                "O_NOFOLLOW".to_string(),
                "O_CLOEXEC".to_string(),
            ],
            anchor_dir_path,
            inherited_anchor_fd,
            store_view_mount,
            reuse_persistent_userns: true,
            idmap_spec,
        })
    }
}

impl SubuidBroker {
    /// Validates `config` and constructs a deterministic [`SubuidBroker`].
    pub fn new(config: SubuidPoolConfig) -> Result<Self, SubuidError> {
        validate_owner_token(&config.owner_user, 0).map_err(|_| SubuidError::InvalidConfig {
            reason: format!("invalid owner_user '{}'", config.owner_user),
        })?;
        if config.slot_width == 0 {
            return Err(SubuidError::InvalidConfig {
                reason: "slot_width must be >= 1".to_string(),
            });
        }
        if config.max_concurrent_slots == 0 {
            return Err(SubuidError::InvalidConfig {
                reason: "max_concurrent_slots must be >= 1".to_string(),
            });
        }
        if DEFAULT_BUILD_UID_INSIDE.checked_add(config.slot_width).is_none() {
            return Err(SubuidError::InvalidConfig {
                reason: format!("slot_width {} overflows inside ID space", config.slot_width),
            });
        }

        let owner_uids =
            filter_subid_ranges_for_owner(&config.subuid_ranges, &config.owner_user, config.store_owner_uid);
        let owner_gids =
            filter_subid_ranges_for_owner(&config.subgid_ranges, &config.owner_user, config.store_owner_gid);

        let uid_spans = normalize_and_validate_spans(
            &owner_uids,
            "uid",
            config.store_owner_uid,
            config.require_disjoint_from_owner,
        )?;
        let gid_spans = normalize_and_validate_spans(
            &owner_gids,
            "gid",
            config.store_owner_gid,
            config.require_disjoint_from_owner,
        )?;

        let uid_bases = slice_spans_into_slots(&uid_spans, config.slot_width);
        let gid_bases = slice_spans_into_slots(&gid_spans, config.slot_width);

        if uid_bases.len() != gid_bases.len() {
            return Err(SubuidError::MismatchedUidGidSpan {
                uid_slots: uid_bases.len(),
                gid_slots: gid_bases.len(),
                slot_width: config.slot_width,
            });
        }

        if uid_bases.len() < config.max_concurrent_slots {
            let required_ids = (config.max_concurrent_slots as u64).saturating_mul(u64::from(config.slot_width));
            let available_ids = (uid_bases.len() as u64).saturating_mul(u64::from(config.slot_width));
            return Err(SubuidError::InsufficientSubids {
                required_ids,
                available_ids,
                kind: "subuid/subgid",
            });
        }

        let slots: Vec<SubuidSlot> = uid_bases
            .into_iter()
            .zip(gid_bases)
            .take(config.max_concurrent_slots)
            .enumerate()
            .map(|(slot_index, (uid_base, gid_base))| SubuidSlot {
                slot_index,
                uid_base,
                gid_base,
                width: config.slot_width,
            })
            .collect();

        let free_slots: BTreeSet<usize> = (0..slots.len()).collect();

        Ok(Self {
            state: Arc::new(SubuidBrokerState {
                owner_user: config.owner_user,
                slot_width: config.slot_width,
                slots,
                free_slots: Mutex::new(free_slots),
            }),
        })
    }

    /// Deterministically acquires the lowest-indexed free build slot.
    ///
    /// Returns [`SubuidError::PoolExhausted`] if all configured slots are currently leased.
    pub fn acquire(&self) -> Result<SubuidLease, SubuidError> {
        let mut free = self.state.free_slots.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(slot_index) = free.pop_first() else {
            let cap = self.state.slots.len();
            return Err(SubuidError::PoolExhausted {
                max_concurrent_slots: cap,
                active_slots: cap,
            });
        };
        let slot = self.state.slots[slot_index];
        Ok(SubuidLease {
            state: Arc::clone(&self.state),
            slot,
        })
    }

    /// Total configured concurrent slot capacity.
    pub fn capacity(&self) -> usize {
        self.state.slots.len()
    }

    /// Number of currently unleased slots available for immediate acquisition.
    pub fn available_slots(&self) -> usize {
        let free = self.state.free_slots.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        free.len()
    }

    /// Number of currently active (leased) slots.
    pub fn active_slots(&self) -> usize {
        self.capacity().saturating_sub(self.available_slots())
    }

    /// Configured contiguous ID width per slot.
    pub fn slot_width(&self) -> u32 {
        self.state.slot_width
    }

    /// Configured owner username/UID string.
    pub fn owner_user(&self) -> &str {
        &self.state.owner_user
    }

    /// Immutable slice of all pre-validated slots managed by this broker.
    pub fn all_slots(&self) -> &[SubuidSlot] {
        &self.state.slots
    }
}

fn id_in_half_open_range(id: u32, start: u32, count: u32) -> bool {
    let id64 = u64::from(id);
    let start64 = u64::from(start);
    let end64 = start64 + u64::from(count);
    id64 >= start64 && id64 < end64
}

/// Validates every subordinate range, rejects host root (`0`) and (when requested) the store owner,
/// rejects internal overlaps between configured ranges, and coalesces adjacent spans.
fn normalize_and_validate_spans(
    ranges: &[SubidRange],
    kind: &'static str,
    store_owner_id: Option<u32>,
    require_disjoint_from_owner: bool,
) -> Result<Vec<(u32, u32)>, SubuidError> {
    let mut intervals: Vec<(u32, u32)> = Vec::with_capacity(ranges.len());

    for range in ranges {
        if range.count == 0 {
            return Err(SubuidError::MalformedSubidEntry {
                line: 0,
                reason: format!("{kind} range starting at {} has zero count", range.start),
            });
        }
        let end_excl = range.end_exclusive()?;

        // Host UID/GID 0 (root) must NEVER be handed out under any configuration.
        if range.contains(0) {
            return Err(SubuidError::OverlapWithRootOrOwner {
                id: 0,
                kind,
                reason: format!("host root {kind} 0 overlaps subordinate range [{}, {end_excl})", range.start),
            });
        }

        if require_disjoint_from_owner
            && let Some(owner_id) = store_owner_id
            && range.contains(owner_id)
        {
            return Err(SubuidError::OverlapWithRootOrOwner {
                id: owner_id,
                kind,
                reason: format!(
                    "store owner {kind} {owner_id} overlaps subordinate range [{}, {end_excl})",
                    range.start
                ),
            });
        }

        intervals.push((range.start, end_excl));
    }

    intervals.sort_unstable_by_key(|&(start, _)| start);

    let mut coalesced: Vec<(u32, u32)> = Vec::with_capacity(intervals.len());
    for (start, end) in intervals {
        if let Some(&mut (_, ref mut prev_end)) = coalesced.last_mut() {
            if start < *prev_end {
                return Err(SubuidError::InvalidConfig {
                    reason: format!(
                        "overlapping {kind} ranges: new range [{start}, {end}) overlaps previous end {prev_end}"
                    ),
                });
            }
            if start == *prev_end {
                *prev_end = end;
                continue;
            }
        }
        coalesced.push((start, end));
    }

    Ok(coalesced)
}

/// Slices each contiguous half-open `[start, end)` span into aligned `slot_width` chunks
/// without ever bridging across gaps between disjoint spans.
fn slice_spans_into_slots(spans: &[(u32, u32)], slot_width: u32) -> Vec<u32> {
    let mut bases = Vec::new();
    for &(start, end) in spans {
        let len = end - start;
        let count = len / slot_width;
        for idx in 0..count {
            bases.push(start + idx * slot_width);
        }
    }
    bases
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_subid_table_handles_comments_blanks_and_numeric_owners() {
        let table = "\n  # comment line\nmantle:100000:65536\n\n1555:200000:1024\n# trailing\n";
        let parsed = parse_subid_table(table).expect("valid subid table");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0], SubidRange {
            owner: "mantle".to_string(),
            start: 100_000,
            count: 65_536,
        });
        assert_eq!(parsed[1], SubidRange {
            owner: "1555".to_string(),
            start: 200_000,
            count: 1_024,
        });
        assert!(parsed[1].matches_owner("other", Some(1555)));
    }

    #[test]
    fn parse_subid_table_rejects_overflow_and_zero_count() {
        let err_zero = parse_subid_table("mantle:100000:0").unwrap_err();
        assert!(matches!(err_zero, SubuidError::MalformedSubidEntry { line: 1, .. }));

        let err_overflow = parse_subid_table("mantle:4294967290:10").unwrap_err();
        assert!(matches!(err_overflow, SubuidError::MalformedSubidEntry { line: 1, .. }));
    }

    #[test]
    fn coalesces_adjacent_spans_and_rejects_overlapping_spans() {
        let config_adj = SubuidPoolConfig {
            owner_user: "mantle".to_string(),
            store_owner_uid: Some(1555),
            store_owner_gid: Some(998),
            subuid_ranges: vec![
                SubidRange::new("mantle", 100_000, 4).unwrap(),
                SubidRange::new("mantle", 100_004, 4).unwrap(),
            ],
            subgid_ranges: vec![SubidRange::new("mantle", 200_000, 8).unwrap()],
            slot_width: 4,
            max_concurrent_slots: 2,
            require_disjoint_from_owner: true,
        };
        let broker = SubuidBroker::new(config_adj).expect("adjacent ranges coalesce");
        assert_eq!(broker.capacity(), 2);

        let config_overlap = SubuidPoolConfig {
            owner_user: "mantle".to_string(),
            store_owner_uid: Some(1555),
            store_owner_gid: Some(998),
            subuid_ranges: vec![
                SubidRange::new("mantle", 100_000, 10).unwrap(),
                SubidRange::new("mantle", 100_005, 10).unwrap(),
            ],
            subgid_ranges: vec![SubidRange::new("mantle", 200_000, 15).unwrap()],
            slot_width: 1,
            max_concurrent_slots: 4,
            require_disjoint_from_owner: true,
        };
        assert!(matches!(SubuidBroker::new(config_overlap).unwrap_err(), SubuidError::InvalidConfig { .. }));
    }

    #[test]
    fn deterministic_lowest_free_slot_reuse() {
        let config = SubuidPoolConfig {
            owner_user: "mantle".to_string(),
            store_owner_uid: Some(1555),
            store_owner_gid: Some(998),
            subuid_ranges: vec![SubidRange::new("mantle", 100_000, 3).unwrap()],
            subgid_ranges: vec![SubidRange::new("mantle", 200_000, 3).unwrap()],
            slot_width: 1,
            max_concurrent_slots: 3,
            require_disjoint_from_owner: true,
        };
        let broker = SubuidBroker::new(config).unwrap();
        let l0 = broker.acquire().unwrap();
        let l1 = broker.acquire().unwrap();
        let l2 = broker.acquire().unwrap();
        assert_eq!((l0.slot_index(), l1.slot_index(), l2.slot_index()), (0, 1, 2));
        assert!(matches!(broker.acquire().unwrap_err(), SubuidError::PoolExhausted { .. }));

        drop(l1);
        let reacquired = broker.acquire().unwrap();
        assert_eq!(reacquired.slot_index(), 1);
        assert_eq!(reacquired.uid_base(), 100_001);
        assert_eq!(reacquired.gid_base(), 200_001);
    }
}
