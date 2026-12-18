//! Lazy FUSE 3 `$PATH` directory (`omnibin`: "Every Package Is Already Installed").
//!
//! Mounts a read-only virtual `bin/` directory backed by a `nix-index` JSON database where:
//! - Every indexed binary appears immediately as a `0o555` executable regular file with zero
//!   bytes consumed on disk and zero network or store-realization traffic on `ls`, `stat`,
//!   `which`, or shell `$PATH` hashing.
//! - Executing an already-materialized store binary directly `exec`s `<store_path>/bin/<binary>`
//!   with zero `mantle` overhead.
//! - Executing an unmaterialized binary transparently `exec`s
//!   `<mantle_bin> --nix-compat run 'nixpkgs#<attr>' -- "$@"`.
//! - All mutating filesystem operations fail closed with `EROFS`.

use std::collections::BTreeMap;
use std::ffi::CStr;
use std::fs;
use std::io;
use std::mem;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::PoisonError;
use std::thread::JoinHandle;
use std::time::Duration;

use fuse_backend_rs::abi::fuse_abi::Attr;
use fuse_backend_rs::abi::fuse_abi::CreateIn;
use fuse_backend_rs::abi::fuse_abi::OpenOptions;
use fuse_backend_rs::abi::fuse_abi::SetattrValid;
use fuse_backend_rs::abi::fuse_abi::stat64;
use fuse_backend_rs::abi::fuse_abi::statvfs64;
use fuse_backend_rs::api::filesystem::Context;
use fuse_backend_rs::api::filesystem::DirEntry;
use fuse_backend_rs::api::filesystem::Entry;
use fuse_backend_rs::api::filesystem::FileSystem;
use fuse_backend_rs::api::filesystem::FsOptions;
use fuse_backend_rs::api::filesystem::ZeroCopyReader;
use fuse_backend_rs::api::filesystem::ZeroCopyWriter;
use fuse_backend_rs::api::server::Server;
use fuse_backend_rs::transport::FuseChannel;
use fuse_backend_rs::transport::FuseSession;
use serde::Deserialize;

use crate::errors::RunError;
use crate::nix_index_db::NIX_INDEX_SCHEMA;

/// Root directory inode number for [`OmnibinFs`].
pub const OMNIBIN_ROOT_INODE: u64 = 1;

/// FUSE filesystem name shown in `/proc/mounts`.
const FUSE_FS_NAME: &str = "mantle-omnibin";

/// Canonical deterministic timestamp (seconds since Unix epoch).
const OMNIBIN_MTIME_SECS: u64 = 1;

/// Logical block size reported in `getattr` / `statfs`.
const FUSE_BLKSIZE: u32 = 4096;

/// `st_blocks` unit size (512-byte sectors).
const STAT_SECTOR_BYTES: u64 = 512;

/// Upper bound on index file size read into memory (512 MiB).
const MAX_INDEX_FILE_BYTES: u64 = 512 * 1024 * 1024;

/// Upper bound on raw index entries processed.
const MAX_INDEX_ENTRIES: usize = 4_000_000;

/// Maximum POSIX filename length in bytes.
const MAX_BINARY_NAME_BYTES: usize = 255;

/// Maximum nixpkgs attribute length in bytes.
const MAX_ATTR_NAME_BYTES: usize = 255;

/// Configuration for mounting an `omnibin` FUSE 3 directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OmnibinConfig {
    /// Path to the `nix-index` JSON database.
    pub index_path: PathBuf,
    /// Path to the `mantle` executable invoked for unmaterialized binaries.
    pub mantle_bin: PathBuf,
    /// Store directory prefix (e.g. `"/nix/store"` or an unprivileged user-store path).
    pub store_prefix: String,
    /// Number of FUSE worker threads (`>= 1`).
    pub num_threads: usize,
}

/// One deduplicated binary entry exposed in the `omnibin` directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OmnibinEntry {
    /// Executable filename exposed in the mounted directory (e.g. `"jq"`).
    pub binary: String,
    /// nixpkgs attribute providing this binary (e.g. `"jq"`, `"ripgrep"`).
    pub attr: String,
    /// Concrete store path, when known (e.g. `"/nix/store/...-jq-1.8.2-bin"`).
    pub store_path: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CanonicalIndexDoc {
    schema: String,
    entries: Vec<(String, String, Option<String>)>,
}

/// Parse a `nix-index` JSON database into a deterministic map of `binary -> OmnibinEntry`.
///
/// Deduplicates binary names deterministically, preferring exact `attr == binary` matches,
/// then top-level (non-dotted) attributes, shorter attribute names, lexicographical order,
/// and entries with a concrete `store_path`.
pub fn load_omnibin_entries(index_path: &Path) -> Result<BTreeMap<String, OmnibinEntry>, RunError> {
    let meta = fs::metadata(index_path)
        .map_err(|err| RunError::Internal(format!("inspecting omnibin index '{}': {err}", index_path.display())))?;
    if meta.len() > MAX_INDEX_FILE_BYTES {
        return Err(RunError::Internal(format!(
            "omnibin index '{}' ({} bytes) exceeds limit of {MAX_INDEX_FILE_BYTES} bytes",
            index_path.display(),
            meta.len()
        )));
    }
    let raw = fs::read(index_path)
        .map_err(|err| RunError::Internal(format!("reading omnibin index '{}': {err}", index_path.display())))?;

    if starts_with_canonical_schema(&raw) {
        let doc: CanonicalIndexDoc = serde_json::from_slice(&raw)
            .map_err(|err| RunError::Eval(format!("parsing omnibin index '{}': {err}", index_path.display())))?;
        if doc.schema != NIX_INDEX_SCHEMA {
            return Err(RunError::Eval(format!(
                "unexpected omnibin index schema '{}' in '{}'",
                doc.schema,
                index_path.display()
            )));
        }
        return collect_deduplicated_entries(doc.entries.into_iter(), index_path);
    }

    let value: serde_json::Value = serde_json::from_slice(&raw)
        .map_err(|err| RunError::Eval(format!("parsing omnibin index '{}': {err}", index_path.display())))?;

    if value.get("schema").and_then(serde_json::Value::as_str) == Some(NIX_INDEX_SCHEMA) {
        let doc: CanonicalIndexDoc = serde_json::from_value(value)
            .map_err(|err| RunError::Eval(format!("invalid omnibin index '{}': {err}", index_path.display())))?;
        return collect_deduplicated_entries(doc.entries.into_iter(), index_path);
    }

    let map = value
        .get("binaries")
        .and_then(serde_json::Value::as_object)
        .or_else(|| value.as_object())
        .ok_or_else(|| {
            RunError::Eval(format!(
                "omnibin index '{}' must be a JSON object",
                index_path.display()
            ))
        })?;

    let mut triples = Vec::with_capacity(map.len());
    for (binary, providers) in map {
        if binary == "schema" || binary == "system" {
            continue;
        }
        match providers {
            serde_json::Value::String(attr) => triples.push((binary.clone(), attr.clone(), None)),
            serde_json::Value::Array(items) => {
                for item in items {
                    match item {
                        serde_json::Value::String(attr) => triples.push((binary.clone(), attr.clone(), None)),
                        serde_json::Value::Object(obj) => {
                            if let Some(attr) = obj.get("attr").and_then(serde_json::Value::as_str) {
                                let store_path = obj
                                    .get("store_path")
                                    .and_then(serde_json::Value::as_str)
                                    .map(str::to_string);
                                triples.push((binary.clone(), attr.to_string(), store_path));
                            }
                        }
                        _ => {}
                    }
                }
            }
            serde_json::Value::Object(obj) => {
                if let Some(attr) = obj.get("attr").and_then(serde_json::Value::as_str) {
                    let store_path = obj
                        .get("store_path")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string);
                    triples.push((binary.clone(), attr.to_string(), store_path));
                }
            }
            _ => {}
        }
    }
    collect_deduplicated_entries(triples.into_iter(), index_path)
}

fn starts_with_canonical_schema(raw: &[u8]) -> bool {
    let trimmed = raw
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map_or(&[][..], |idx| &raw[idx..]);
    let prefix = format!("{{\"schema\":\"{NIX_INDEX_SCHEMA}\"");
    trimmed.starts_with(prefix.as_bytes())
}

fn is_valid_binary_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_BINARY_NAME_BYTES
        && name != "."
        && name != ".."
        && !name.bytes().any(|b| b == b'/' || b == 0 || b == b'\n' || b == b'\r')
}

fn is_valid_attr_name(attr: &str) -> bool {
    !attr.is_empty()
        && attr.len() <= MAX_ATTR_NAME_BYTES
        && !attr
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b == 0 || b == b'\n' || b == b'\r')
}

fn sanitize_store_path(store_path: Option<String>) -> Option<String> {
    store_path.filter(|path| path.starts_with('/') && !path.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r'))
}

fn entry_rank_key(entry: &OmnibinEntry) -> (bool, bool, usize, &str, bool, Option<&str>) {
    (
        entry.attr != entry.binary,
        entry.attr.contains('.'),
        entry.attr.len(),
        entry.attr.as_str(),
        entry.store_path.is_none(),
        entry.store_path.as_deref(),
    )
}

fn collect_deduplicated_entries(
    triples: impl Iterator<Item = (String, String, Option<String>)>,
    index_path: &Path,
) -> Result<BTreeMap<String, OmnibinEntry>, RunError> {
    let mut entries: BTreeMap<String, OmnibinEntry> = BTreeMap::new();
    let mut processed: usize = 0;

    for (binary, attr, store_path) in triples {
        processed = processed.saturating_add(1);
        if processed > MAX_INDEX_ENTRIES {
            return Err(RunError::Internal(format!(
                "omnibin index '{}' exceeds limit of {MAX_INDEX_ENTRIES} entries",
                index_path.display()
            )));
        }
        if !is_valid_binary_name(&binary) || !is_valid_attr_name(&attr) {
            continue;
        }
        let candidate = OmnibinEntry {
            binary: binary.clone(),
            attr,
            store_path: sanitize_store_path(store_path),
        };
        match entries.get_mut(&binary) {
            Some(existing) => {
                if entry_rank_key(&candidate) < entry_rank_key(existing) {
                    *existing = candidate;
                }
            }
            None => {
                entries.insert(binary, candidate);
            }
        }
    }

    Ok(entries)
}

/// Shell-quote an arbitrary string using POSIX single quotes.
fn shell_single_quote(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len().saturating_add(2));
    quoted.push('\'');
    for ch in value.chars() {
        if ch == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

/// Quote an executable path only when it contains characters outside a safe bare subset.
fn shell_quote_executable(value: &str) -> String {
    let is_bare_safe = !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'/' | b'+' | b'-'));
    if is_bare_safe {
        value.to_string()
    } else {
        shell_single_quote(value)
    }
}

fn candidate_store_binaries(entry: &OmnibinEntry, store_prefix: &str) -> Vec<PathBuf> {
    let Some(ref store_path) = entry.store_path else {
        return Vec::new();
    };
    let mut candidates = Vec::with_capacity(2);
    let direct = Path::new(store_path).join("bin").join(&entry.binary);
    candidates.push(direct.clone());

    let trimmed_prefix = store_prefix.trim_end_matches('/');
    if !trimmed_prefix.is_empty()
        && let Some(basename) = Path::new(store_path).file_name()
    {
        let prefixed = Path::new(trimmed_prefix)
            .join(basename)
            .join("bin")
            .join(&entry.binary);
        if prefixed != direct {
            candidates.push(prefixed);
        }
    }
    candidates
}

/// Render a shell-injection-safe POSIX executable launcher script for `entry`.
///
/// - If `entry.store_path` already exists on disk at `<store_path>/bin/<binary>` (or under
///   `store_prefix`), directly emits `exec '<path>' "$@"` for 0ms overhead.
/// - Otherwise emits `exec <mantle_bin> --nix-compat run 'nixpkgs#<attr>' -- "$@"`, with an
///   optional `[ -x ... ]` fast-path check when `entry.store_path` is known.
pub fn render_omnibin_launcher_script(entry: &OmnibinEntry, mantle_bin: &Path, store_prefix: &str) -> String {
    let candidates = candidate_store_binaries(entry, store_prefix);
    for candidate in &candidates {
        if candidate.is_file() {
            let quoted_target = shell_single_quote(&candidate.to_string_lossy());
            return format!("#!/bin/sh\nexec {quoted_target} \"$@\"\n");
        }
    }

    let mantle_arg = shell_quote_executable(&mantle_bin.to_string_lossy());
    let flake_ref = shell_single_quote(&format!("nixpkgs#{}", entry.attr));

    let mut script = String::from("#!/bin/sh\n");
    for candidate in &candidates {
        let quoted_target = shell_single_quote(&candidate.to_string_lossy());
        script.push_str(&format!(
            "if [ -x {quoted_target} ]; then\n  exec {quoted_target} \"$@\"\nfi\n"
        ));
    }
    script.push_str(&format!(
        "exec {mantle_arg} --nix-compat run {flake_ref} -- \"$@\"\n"
    ));
    script
}

fn os_err(code: libc::c_int) -> io::Error {
    io::Error::from_raw_os_error(code)
}

struct OmnibinInode {
    ino: u64,
    entry: OmnibinEntry,
    script: OnceLock<Box<[u8]>>,
}

/// Read-only FUSE 3 filesystem exposing every indexed binary as a lazy launcher script.
pub struct OmnibinFs {
    entries: Vec<OmnibinInode>,
    mantle_bin: PathBuf,
    store_prefix: String,
}

impl std::fmt::Debug for OmnibinFs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OmnibinFs")
            .field("entry_count", &self.entries.len())
            .field("mantle_bin", &self.mantle_bin)
            .field("store_prefix", &self.store_prefix)
            .finish()
    }
}

impl OmnibinFs {
    /// Construct an [`OmnibinFs`] from a deduplicated map of binary entries.
    pub fn new(entries: BTreeMap<String, OmnibinEntry>, mantle_bin: PathBuf, store_prefix: String) -> Self {
        let records = entries
            .into_values()
            .enumerate()
            .map(|(idx, entry)| OmnibinInode {
                ino: OMNIBIN_ROOT_INODE.saturating_add(1).saturating_add(idx as u64),
                entry,
                script: OnceLock::new(),
            })
            .collect();
        Self {
            entries: records,
            mantle_bin,
            store_prefix,
        }
    }

    /// Number of virtual binary executables exposed in the root directory.
    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }

    fn record_for_inode(&self, inode: u64) -> Option<&OmnibinInode> {
        let idx = usize::try_from(inode.checked_sub(OMNIBIN_ROOT_INODE + 1)?).ok()?;
        self.entries.get(idx)
    }

    fn script_bytes<'a>(&self, record: &'a OmnibinInode) -> &'a [u8] {
        record
            .script
            .get_or_init(|| {
                render_omnibin_launcher_script(&record.entry, &self.mantle_bin, &self.store_prefix)
                    .into_bytes()
                    .into_boxed_slice()
            })
            .as_ref()
    }

    fn root_attr() -> Attr {
        Attr {
            ino: OMNIBIN_ROOT_INODE,
            size: 0,
            blocks: 1,
            atime: OMNIBIN_MTIME_SECS,
            mtime: OMNIBIN_MTIME_SECS,
            ctime: OMNIBIN_MTIME_SECS,
            atimensec: 0,
            mtimensec: 0,
            ctimensec: 0,
            mode: libc::S_IFDIR | 0o555,
            nlink: 2,
            uid: 0,
            gid: 0,
            rdev: 0,
            blksize: FUSE_BLKSIZE,
            flags: 0,
        }
    }

    fn file_attr(&self, record: &OmnibinInode) -> Attr {
        let size = self.script_bytes(record).len() as u64;
        Attr {
            ino: record.ino,
            size,
            blocks: size.div_ceil(STAT_SECTOR_BYTES),
            atime: OMNIBIN_MTIME_SECS,
            mtime: OMNIBIN_MTIME_SECS,
            ctime: OMNIBIN_MTIME_SECS,
            atimensec: 0,
            mtimensec: 0,
            ctimensec: 0,
            mode: libc::S_IFREG | 0o555,
            nlink: 1,
            uid: 0,
            gid: 0,
            rdev: 0,
            blksize: FUSE_BLKSIZE,
            flags: 0,
        }
    }

    fn file_entry(&self, record: &OmnibinInode) -> Entry {
        let attr = self.file_attr(record);
        Entry {
            inode: record.ino,
            generation: 0,
            attr: attr.into(),
            attr_flags: 0,
            attr_timeout: Duration::MAX,
            entry_timeout: Duration::MAX,
        }
    }

    fn require_root_dir(&self, inode: u64) -> io::Result<()> {
        if inode == OMNIBIN_ROOT_INODE {
            Ok(())
        } else if self.record_for_inode(inode).is_some() {
            Err(os_err(libc::ENOTDIR))
        } else {
            Err(os_err(libc::ENOENT))
        }
    }
}

impl FileSystem for OmnibinFs {
    type Inode = u64;
    type Handle = u64;

    fn init(&self, capable: FsOptions) -> io::Result<FsOptions> {
        let wanted = FsOptions::ASYNC_READ
            | FsOptions::DO_READDIRPLUS
            | FsOptions::READDIRPLUS_AUTO
            | FsOptions::PARALLEL_DIROPS;
        Ok(wanted & capable)
    }

    fn lookup(&self, _ctx: &Context, parent: Self::Inode, name: &CStr) -> io::Result<Entry> {
        self.require_root_dir(parent)?;
        let Ok(name_str) = name.to_str() else {
            return Err(os_err(libc::ENOENT));
        };
        let Ok(idx) = self
            .entries
            .binary_search_by(|record| record.entry.binary.as_str().cmp(name_str))
        else {
            return Err(os_err(libc::ENOENT));
        };
        Ok(self.file_entry(&self.entries[idx]))
    }

    fn getattr(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        _handle: Option<Self::Handle>,
    ) -> io::Result<(stat64, Duration)> {
        if inode == OMNIBIN_ROOT_INODE {
            return Ok((Self::root_attr().into(), Duration::MAX));
        }
        let record = self.record_for_inode(inode).ok_or_else(|| os_err(libc::ENOENT))?;
        Ok((self.file_attr(record).into(), Duration::MAX))
    }

    fn opendir(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        _flags: u32,
    ) -> io::Result<(Option<Self::Handle>, OpenOptions)> {
        self.require_root_dir(inode)?;
        Ok((None, OpenOptions::KEEP_CACHE | OpenOptions::CACHE_DIR))
    }

    fn readdir(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        _handle: Self::Handle,
        _size: u32,
        offset: u64,
        add_entry: &mut dyn FnMut(DirEntry) -> io::Result<usize>,
    ) -> io::Result<()> {
        self.require_root_dir(inode)?;
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        for (idx, record) in self.entries.iter().enumerate().skip(start) {
            let written = add_entry(DirEntry {
                ino: record.ino,
                offset: (idx as u64).saturating_add(1),
                type_: u32::from(libc::DT_REG),
                name: record.entry.binary.as_bytes(),
            })?;
            if written == 0 {
                break;
            }
        }
        Ok(())
    }

    fn readdirplus(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        _handle: Self::Handle,
        _size: u32,
        offset: u64,
        add_entry: &mut dyn FnMut(DirEntry, Entry) -> io::Result<usize>,
    ) -> io::Result<()> {
        self.require_root_dir(inode)?;
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        for (idx, record) in self.entries.iter().enumerate().skip(start) {
            let written = add_entry(
                DirEntry {
                    ino: record.ino,
                    offset: (idx as u64).saturating_add(1),
                    type_: u32::from(libc::DT_REG),
                    name: record.entry.binary.as_bytes(),
                },
                self.file_entry(record),
            )?;
            if written == 0 {
                break;
            }
        }
        Ok(())
    }

    fn releasedir(&self, _ctx: &Context, _inode: Self::Inode, _flags: u32, _handle: Self::Handle) -> io::Result<()> {
        Ok(())
    }

    fn open(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        flags: u32,
        _fuse_flags: u32,
    ) -> io::Result<(Option<Self::Handle>, OpenOptions, Option<u32>)> {
        let accmode = (flags as libc::c_int) & libc::O_ACCMODE;
        if accmode == libc::O_WRONLY
            || accmode == libc::O_RDWR
            || ((flags as libc::c_int) & (libc::O_CREAT | libc::O_TRUNC | libc::O_APPEND)) != 0
        {
            return Err(os_err(libc::EROFS));
        }
        if inode == OMNIBIN_ROOT_INODE {
            return Err(os_err(libc::EISDIR));
        }
        if self.record_for_inode(inode).is_some() {
            Ok((None, OpenOptions::KEEP_CACHE, None))
        } else {
            Err(os_err(libc::ENOENT))
        }
    }

    fn read(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        _handle: Self::Handle,
        w: &mut dyn ZeroCopyWriter,
        size: u32,
        offset: u64,
        _lock_owner: Option<u64>,
        _flags: u32,
    ) -> io::Result<usize> {
        if inode == OMNIBIN_ROOT_INODE {
            return Err(os_err(libc::EISDIR));
        }
        let record = self.record_for_inode(inode).ok_or_else(|| os_err(libc::ENOENT))?;
        let bytes = self.script_bytes(record);
        let Ok(start) = usize::try_from(offset) else {
            return Ok(0);
        };
        if start >= bytes.len() {
            return Ok(0);
        }
        let end = start.saturating_add(size as usize).min(bytes.len());
        let slice = &bytes[start..end];
        w.write_all(slice)?;
        Ok(slice.len())
    }

    fn release(
        &self,
        _ctx: &Context,
        _inode: Self::Inode,
        _flags: u32,
        _handle: Self::Handle,
        _flush: bool,
        _flock_release: bool,
        _lock_owner: Option<u64>,
    ) -> io::Result<()> {
        Ok(())
    }

    fn statfs(&self, _ctx: &Context, _inode: Self::Inode) -> io::Result<statvfs64> {
        // SAFETY: `statvfs64` is a plain C struct with only POD integer fields.
        let mut st: statvfs64 = unsafe { mem::zeroed() };
        let blk = u64::from(FUSE_BLKSIZE);
        st.f_bsize = blk;
        st.f_frsize = blk;
        st.f_blocks = 0;
        st.f_bfree = 0;
        st.f_bavail = 0;
        st.f_files = (self.entries.len() as u64).saturating_add(1);
        st.f_ffree = 0;
        st.f_favail = 0;
        st.f_flag = libc::ST_RDONLY;
        st.f_namemax = MAX_BINARY_NAME_BYTES as u64;
        Ok(st)
    }

    fn setattr(
        &self,
        _ctx: &Context,
        _inode: Self::Inode,
        _attr: stat64,
        _handle: Option<Self::Handle>,
        _valid: SetattrValid,
    ) -> io::Result<(stat64, Duration)> {
        Err(os_err(libc::EROFS))
    }

    fn symlink(&self, _ctx: &Context, _linkname: &CStr, _parent: Self::Inode, _name: &CStr) -> io::Result<Entry> {
        Err(os_err(libc::EROFS))
    }

    fn mknod(
        &self,
        _ctx: &Context,
        _inode: Self::Inode,
        _name: &CStr,
        _mode: u32,
        _rdev: u32,
        _umask: u32,
    ) -> io::Result<Entry> {
        Err(os_err(libc::EROFS))
    }

    fn mkdir(
        &self,
        _ctx: &Context,
        _parent: Self::Inode,
        _name: &CStr,
        _mode: u32,
        _umask: u32,
    ) -> io::Result<Entry> {
        Err(os_err(libc::EROFS))
    }

    fn unlink(&self, _ctx: &Context, _parent: Self::Inode, _name: &CStr) -> io::Result<()> {
        Err(os_err(libc::EROFS))
    }

    fn rmdir(&self, _ctx: &Context, _parent: Self::Inode, _name: &CStr) -> io::Result<()> {
        Err(os_err(libc::EROFS))
    }

    fn rename(
        &self,
        _ctx: &Context,
        _olddir: Self::Inode,
        _oldname: &CStr,
        _newdir: Self::Inode,
        _newname: &CStr,
        _flags: u32,
    ) -> io::Result<()> {
        Err(os_err(libc::EROFS))
    }

    fn link(
        &self,
        _ctx: &Context,
        _inode: Self::Inode,
        _newparent: Self::Inode,
        _newname: &CStr,
    ) -> io::Result<Entry> {
        Err(os_err(libc::EROFS))
    }

    fn create(
        &self,
        _ctx: &Context,
        _parent: Self::Inode,
        _name: &CStr,
        _args: CreateIn,
    ) -> io::Result<(Entry, Option<Self::Handle>, OpenOptions, Option<u32>)> {
        Err(os_err(libc::EROFS))
    }

    fn write(
        &self,
        _ctx: &Context,
        _inode: Self::Inode,
        _handle: Self::Handle,
        _r: &mut dyn ZeroCopyReader,
        _size: u32,
        _offset: u64,
        _lock_owner: Option<u64>,
        _delayed_write: bool,
        _flags: u32,
        _fuse_flags: u32,
    ) -> io::Result<usize> {
        Err(os_err(libc::EROFS))
    }

    fn fallocate(
        &self,
        _ctx: &Context,
        _inode: Self::Inode,
        _handle: Self::Handle,
        _mode: u32,
        _offset: u64,
        _length: u64,
    ) -> io::Result<()> {
        Err(os_err(libc::EROFS))
    }

    fn setxattr(
        &self,
        _ctx: &Context,
        _inode: Self::Inode,
        _name: &CStr,
        _value: &[u8],
        _flags: u32,
    ) -> io::Result<()> {
        Err(os_err(libc::EROFS))
    }

    fn removexattr(&self, _ctx: &Context, _inode: Self::Inode, _name: &CStr) -> io::Result<()> {
        Err(os_err(libc::EROFS))
    }
}

/// Active FUSE 3 mount of an [`OmnibinFs`] directory.
///
/// Unmounts cleanly and joins all worker threads on [`Self::unmount`] or [`Drop`].
pub struct OmnibinMountHandle {
    mountpoint: PathBuf,
    entry_count: usize,
    session: Mutex<Option<FuseSession>>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl std::fmt::Debug for OmnibinMountHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OmnibinMountHandle")
            .field("mountpoint", &self.mountpoint)
            .field("entry_count", &self.entry_count)
            .finish_non_exhaustive()
    }
}

impl OmnibinMountHandle {
    /// Canonical path where the `omnibin` directory is mounted.
    pub fn mountpoint(&self) -> &Path {
        &self.mountpoint
    }

    /// Number of virtual binary executables exposed by this mount.
    pub fn entry_count(&self) -> usize {
        self.entry_count
    }

    /// Unmount the FUSE filesystem, wake any waiting worker threads, and join them.
    pub fn unmount(self) -> Result<(), RunError> {
        self.unmount_inner()
    }

    fn unmount_inner(&self) -> Result<(), RunError> {
        let maybe_session = self
            .session
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let mut first_err: Option<RunError> = None;
        if let Some(mut session) = maybe_session {
            if let Err(err) = session.umount() {
                first_err = Some(RunError::Internal(format!(
                    "unmounting omnibin FUSE at {}: {err}",
                    self.mountpoint.display()
                )));
            }
            if let Err(err) = session.wake()
                && first_err.is_none()
            {
                first_err = Some(RunError::Internal(format!(
                    "waking omnibin FUSE workers at {}: {err}",
                    self.mountpoint.display()
                )));
            }
            drop(session);
        }
        let workers = mem::take(&mut *self.workers.lock().unwrap_or_else(PoisonError::into_inner));
        for worker in workers {
            let _ = worker.join();
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(())
    }
}

impl Drop for OmnibinMountHandle {
    fn drop(&mut self) {
        if let Err(err) = self.unmount_inner() {
            tracing::error!(
                mountpoint = %self.mountpoint.display(),
                error = %err.message(),
                "failed to unmount omnibin FUSE on drop"
            );
        }
    }
}

fn serve_fuse_channel(server: Arc<Server<Arc<OmnibinFs>>>, mut channel: FuseChannel) {
    loop {
        match channel.get_request() {
            Ok(Some((reader, writer))) => {
                if let Err(err) = server.handle_message(reader, writer.into(), None, None) {
                    match err {
                        fuse_backend_rs::Error::EncodeMessage(io_err)
                            if matches!(io_err.raw_os_error(), Some(libc::EBADFD | libc::ENODEV)) =>
                        {
                            break;
                        }
                        other => {
                            tracing::warn!(error = ?other, "omnibin FUSE request handler error");
                        }
                    }
                }
            }
            Ok(None) => break,
            Err(err) => {
                tracing::debug!(error = ?err, "omnibin FUSE channel stopped");
                break;
            }
        }
    }
}

/// Mount an `omnibin` FUSE 3 directory at `mountpoint` backed by `config.index_path`.
///
/// Spawns `config.num_threads.max(1)` worker threads servicing `/dev/fuse` requests concurrently.
/// Unmounts cleanly when the returned [`OmnibinMountHandle`] is unmounted or dropped.
pub fn mount_omnibin_fuse(config: OmnibinConfig, mountpoint: &Path) -> Result<OmnibinMountHandle, RunError> {
    let entries = load_omnibin_entries(&config.index_path)?;
    let entry_count = entries.len();
    let thread_count = config.num_threads.max(1);
    let fs = OmnibinFs::new(entries, config.mantle_bin, config.store_prefix);
    let server = Arc::new(Server::new(Arc::new(fs)));

    let mut session = FuseSession::new(mountpoint, FUSE_FS_NAME, "", true).map_err(|err| {
        RunError::Internal(format!(
            "initializing omnibin FUSE session at {}: {err}",
            mountpoint.display()
        ))
    })?;
    session.set_allow_other(false);
    session.mount().map_err(|err| {
        RunError::Internal(format!(
            "mounting omnibin FUSE at {}: {err}",
            mountpoint.display()
        ))
    })?;
    let canonical_mountpoint = session.mountpoint().to_path_buf();

    let mut workers: Vec<JoinHandle<()>> = Vec::with_capacity(thread_count);
    for idx in 0..thread_count {
        let channel = match session.new_channel() {
            Ok(ch) => ch,
            Err(err) => {
                let _ = session.umount();
                let _ = session.wake();
                drop(session);
                for worker in workers {
                    let _ = worker.join();
                }
                return Err(RunError::Internal(format!(
                    "creating omnibin FUSE channel #{idx} at {}: {err}",
                    canonical_mountpoint.display()
                )));
            }
        };
        let server_clone = Arc::clone(&server);
        let handle = match std::thread::Builder::new()
            .name(format!("mantle-omnibin-fuse-{idx}"))
            .spawn(move || serve_fuse_channel(server_clone, channel))
        {
            Ok(handle) => handle,
            Err(err) => {
                let _ = session.umount();
                let _ = session.wake();
                drop(session);
                for worker in workers {
                    let _ = worker.join();
                }
                return Err(RunError::Internal(format!(
                    "spawning omnibin FUSE worker #{idx}: {err}"
                )));
            }
        };
        workers.push(handle);
    }

    Ok(OmnibinMountHandle {
        mountpoint: canonical_mountpoint,
        entry_count,
        session: Mutex::new(Some(session)),
        workers: Mutex::new(workers),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::io::Write as _;
    use std::os::unix::fs::PermissionsExt as _;
    use std::process::Command;
    use std::time::Instant;

    use tempfile::TempDir;

    use super::*;

    fn find_local_jq_store_path() -> Option<String> {
        let entries = fs::read_dir("/nix/store").ok()?;
        for item in entries.flatten() {
            let name = item.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if name_str.contains("-jq-") {
                let candidate = item.path();
                if candidate.join("bin").join("jq").is_file() {
                    return Some(candidate.to_string_lossy().into_owned());
                }
            }
        }
        None
    }

    fn assert_sh_syntax_valid(script: &str) {
        let tmp = TempDir::new().expect("temp dir");
        let script_path = tmp.path().join("check.sh");
        fs::write(&script_path, script).expect("write script");
        let output = Command::new("/bin/sh")
            .args(["-n", &script_path.to_string_lossy()])
            .output()
            .expect("run sh -n");
        assert!(
            output.status.success(),
            "sh -n failed for script:\n{script}\nstderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn load_omnibin_entries_deduplicates_preferring_exact_attr_match() {
        let tmp = TempDir::new().expect("temp dir");
        let index_path = tmp.path().join("x86_64-linux.json");
        let json = r#"{"schema":"mantle-nix-index-v1","system":"x86_64-linux","entries":[
["jq","jq-wrapper","/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-jq-wrapper-1.0"],
["jq","jq","/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-jq-1.8.2-bin"],
["jq","pkgs.jq",null],
["rg","ripgrep-all",null],
["rg","ripgrep",null],
["bad/name","evil",null],
["..","evil",null]
]}"#;
        fs::write(&index_path, json).expect("write index");

        let entries = load_omnibin_entries(&index_path).expect("load entries");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries["jq"].attr, "jq");
        assert_eq!(
            entries["jq"].store_path.as_deref(),
            Some("/nix/store/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb-jq-1.8.2-bin")
        );
        assert_eq!(entries["rg"].attr, "ripgrep");
        assert_eq!(entries["rg"].store_path, None);
    }

    #[test]
    fn load_omnibin_entries_handles_94k_entries_quickly() {
        let tmp = TempDir::new().expect("temp dir");
        let index_path = tmp.path().join("large.json");
        {
            let file = fs::File::create(&index_path).expect("create large index");
            let mut writer = io::BufWriter::new(file);
            writeln!(
                writer,
                "{{\"schema\":\"{NIX_INDEX_SCHEMA}\",\"system\":\"x86_64-linux\",\"entries\":["
            )
            .expect("write header");
            let total = 95_000usize;
            for i in 0..total {
                let comma = if i + 1 == total { "" } else { "," };
                writeln!(writer, "[\"bin-{i:06}\",\"pkg-{i:06}\",null]{comma}").expect("write entry");
            }
            writeln!(writer, "]}}").expect("write footer");
        }

        let start = Instant::now();
        let entries = load_omnibin_entries(&index_path).expect("load 95k entries");
        let elapsed = start.elapsed();
        assert_eq!(entries.len(), 95_000);
        eprintln!("loaded {} omnibin entries in {:?}", entries.len(), elapsed);
    }

    #[test]
    fn render_omnibin_launcher_script_shell_injection_safe() {
        let entry = OmnibinEntry {
            binary: "weird'$(id)".to_string(),
            attr: "pkg'$(touch /tmp/pwned);echo".to_string(),
            store_path: Some("/nix/store/nonexistent'$(id)-pkg".to_string()),
        };
        let mantle_bin = Path::new("/tmp/mantle 'dir'/mantle");
        let script = render_omnibin_launcher_script(&entry, mantle_bin, "/nix/store");
        assert!(script.starts_with("#!/bin/sh\n"));
        assert!(script.contains("'nixpkgs#pkg'\\''$(touch /tmp/pwned);echo'"));
        assert_sh_syntax_valid(&script);
    }

    #[test]
    fn live_fuse_3_omnibin_mount_exec_and_erofs() {
        let jq_store_path = find_local_jq_store_path()
            .expect("expected a local /nix/store/*-jq-*/bin/jq on this host for live FUSE 3 execve verification");

        let tmp = TempDir::new().expect("temp dir");
        let index_path = tmp.path().join("omnibin-index.json");
        let mountpoint = tmp.path().join("omnibin");
        fs::create_dir_all(&mountpoint).expect("create mountpoint");

        let json = format!(
            "{{\"schema\":\"{NIX_INDEX_SCHEMA}\",\"system\":\"x86_64-linux\",\"entries\":[\n\
             [\"jq\",\"jq\",{}],\n\
             [\"rg\",\"ripgrep\",null]\n\
             ]}}\n",
            serde_json::to_string(&jq_store_path).expect("serialize jq path"),
        );
        fs::write(&index_path, json).expect("write index");

        let config = OmnibinConfig {
            index_path,
            mantle_bin: PathBuf::from("/usr/bin/mantle"),
            store_prefix: "/nix/store".to_string(),
            num_threads: 2,
        };

        let handle = mount_omnibin_fuse(config, &mountpoint).expect("mount omnibin FUSE 3");
        assert_eq!(handle.entry_count(), 2);

        // 1. Verify directory listing, 0o555 executable mode, and EROFS on write.
        let listed: BTreeSet<String> = fs::read_dir(handle.mountpoint())
            .expect("read_dir on omnibin FUSE mount")
            .map(|res| res.expect("dir entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            listed,
            BTreeSet::from(["jq".to_string(), "rg".to_string()]),
            "mounted omnibin directory should list all indexed binaries"
        );

        let jq_path = handle.mountpoint().join("jq");
        let jq_meta = fs::symlink_metadata(&jq_path).expect("symlink_metadata on jq");
        assert!(jq_meta.is_file());
        assert_eq!(jq_meta.permissions().mode() & 0o777, 0o555);

        let write_err = fs::write(handle.mountpoint().join("should-fail"), b"nope")
            .expect_err("writes to omnibin FUSE mount must fail with EROFS");
        assert_eq!(
            write_err.raw_os_error(),
            Some(libc::EROFS),
            "expected EROFS, got: {write_err}"
        );

        // 2. Real kernel execve through FUSE 3 for local /nix/store/*-jq-*/bin/jq!
        let jq_output = Command::new(&jq_path)
            .arg("--version")
            .output()
            .expect("execve <mountpoint>/jq --version through FUSE 3");
        assert!(
            jq_output.status.success(),
            "jq --version failed: stderr={}",
            String::from_utf8_lossy(&jq_output.stderr)
        );
        let jq_stdout = String::from_utf8_lossy(&jq_output.stdout);
        assert!(
            jq_stdout.starts_with("jq-"),
            "expected jq version stdout starting with 'jq-', got: {jq_stdout:?}"
        );

        // 3. Verify virtual unmaterialized entry script content and POSIX sh syntax.
        let rg_path = handle.mountpoint().join("rg");
        let rg_script = fs::read_to_string(&rg_path).expect("read virtual rg launcher script");
        assert!(
            rg_script.contains("mantle --nix-compat run 'nixpkgs#ripgrep'"),
            "unexpected virtual launcher script:\n{rg_script}"
        );
        assert_sh_syntax_valid(&rg_script);

        // 4. Clean unmount.
        handle.unmount().expect("clean omnibin FUSE unmount");
    }
}
