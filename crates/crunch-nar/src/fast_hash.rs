//! Pipelined parallel-prefetch + 64 KiB buffered filesystem NAR hasher.
//!
//! Produces 100% byte-identical NAR hashes and sizes to
//! `nix_archive::nar::hash_path_with_case_hack` and upstream `nix hash path`, while eliminating
//! redundant `statat`/`read` syscalls and overlapping multi-threaded file I/O with
//! hardware-accelerated (SHA-NI / BLAKE3) hashing.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Condvar;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::sync::mpsc;

use nix_archive::nar;
use nix_compat::nixhash::NixHash;

use crate::CaseHackPolicy;
use crate::DigestState;
use crate::FilesystemNarError;
use crate::FilesystemNarRequest;

const MAX_DEPTH: usize = 64;
const HASH_BUF_CAPACITY: usize = 256 * 1024;
const STREAM_READ_BUF_BYTES: usize = 256 * 1024;
const PREFETCH_FILE_MAX_BYTES: u64 = 512 * 1024;
const PARALLEL_LEAF_THRESHOLD: usize = 16;
const PARALLEL_BATCH_SIZE: usize = 96;
const PARALLEL_WALK_SPLIT_DEPTH: usize = 4;
const PARALLEL_WALK_MIN_SUBTREES: usize = 4;
const MAX_WORKERS: usize = 24;
const MAX_IN_FLIGHT_BATCHES: usize = 48;
const CASE_HACK_SUFFIX: &[u8] = b"~nix~case~hack~";
const ZERO_PAD: [u8; 8] = [0u8; 8];

// Pre-encoded canonical NAR wire framing tokens (8-byte LE length + payload + 8-byte zero pad).
const NAR_HEADER: &[u8] = b"\x0d\0\0\0\0\0\0\0nix-archive-1\0\0\0";
const NAR_OPEN_REGULAR: &[u8] = concat_tokens_open_regular();
const NAR_OPEN_REGULAR_EXEC: &[u8] = concat_tokens_open_regular_exec();
const NAR_OPEN_SYMLINK: &[u8] = concat_tokens_open_symlink();
const NAR_OPEN_DIR: &[u8] = concat_tokens_open_dir();
const NAR_ENTRY_OPEN: &[u8] = concat_tokens_entry_open();
const NAR_ENTRY_NODE: &[u8] = b"\x04\0\0\0\0\0\0\0node\0\0\0\0";
const NAR_CLOSE: &[u8] = b"\x01\0\0\0\0\0\0\0)\0\0\0\0\0\0\0";

const fn concat_tokens_open_regular() -> &'static [u8] {
    // "(" + "type" + "regular" + "contents"
    b"\x01\0\0\0\0\0\0\0(\0\0\0\0\0\0\0\
      \x04\0\0\0\0\0\0\0type\0\0\0\0\
      \x07\0\0\0\0\0\0\0regular\0\
      \x08\0\0\0\0\0\0\0contents"
}

const fn concat_tokens_open_regular_exec() -> &'static [u8] {
    // "(" + "type" + "regular" + "executable" + "" + "contents"
    b"\x01\0\0\0\0\0\0\0(\0\0\0\0\0\0\0\
      \x04\0\0\0\0\0\0\0type\0\0\0\0\
      \x07\0\0\0\0\0\0\0regular\0\
      \x0a\0\0\0\0\0\0\0executable\0\0\0\0\0\0\
      \x00\0\0\0\0\0\0\0\
      \x08\0\0\0\0\0\0\0contents"
}

const fn concat_tokens_open_symlink() -> &'static [u8] {
    // "(" + "type" + "symlink" + "target"
    b"\x01\0\0\0\0\0\0\0(\0\0\0\0\0\0\0\
      \x04\0\0\0\0\0\0\0type\0\0\0\0\
      \x07\0\0\0\0\0\0\0symlink\0\
      \x06\0\0\0\0\0\0\0target\0\0"
}

const fn concat_tokens_open_dir() -> &'static [u8] {
    // "(" + "type" + "directory"
    b"\x01\0\0\0\0\0\0\0(\0\0\0\0\0\0\0\
      \x04\0\0\0\0\0\0\0type\0\0\0\0\
      \x09\0\0\0\0\0\0\0directory\0\0\0\0\0\0\0"
}

const fn concat_tokens_entry_open() -> &'static [u8] {
    // "entry" + "(" + "name"
    b"\x05\0\0\0\0\0\0\0entry\0\0\0\
      \x01\0\0\0\0\0\0\0(\0\0\0\0\0\0\0\
      \x04\0\0\0\0\0\0\0name\0\0\0\0"
}

#[inline]
const fn pad_len(len: u64) -> usize {
    let rem = (len & 7) as usize;
    if rem == 0 { 0 } else { 8 - rem }
}

struct BufferedDigestWriter {
    state: DigestState,
    buf: Vec<u8>,
    bytes_written: u64,
    bytes_max: u64,
}

impl BufferedDigestWriter {
    fn new(request: FilesystemNarRequest) -> Self {
        assert!(request.nar_bytes_max > 0, "digest writer byte limit must be positive");
        Self {
            state: DigestState::new(request.algorithm),
            buf: Vec::with_capacity(HASH_BUF_CAPACITY),
            bytes_written: 0,
            bytes_max: request.nar_bytes_max,
        }
    }

    #[inline]
    fn write_bytes(&mut self, data: &[u8]) -> Result<(), FilesystemNarError> {
        let len = u64::try_from(data.len()).map_err(|_| FilesystemNarError::NarBytesLimitExceeded {
            limit_bytes: self.bytes_max,
        })?;
        let next = self.bytes_written.checked_add(len).ok_or(FilesystemNarError::NarBytesLimitExceeded {
            limit_bytes: self.bytes_max,
        })?;
        if next > self.bytes_max {
            return Err(FilesystemNarError::NarBytesLimitExceeded {
                limit_bytes: self.bytes_max,
            });
        }
        self.bytes_written = next;

        if self.buf.len() + data.len() <= HASH_BUF_CAPACITY {
            self.buf.extend_from_slice(data);
        } else {
            if !self.buf.is_empty() {
                self.state.update(&self.buf);
                self.buf.clear();
            }
            if data.len() >= HASH_BUF_CAPACITY {
                self.state.update(data);
            } else {
                self.buf.extend_from_slice(data);
            }
        }
        Ok(())
    }

    #[inline]
    fn write_token(&mut self, token: &[u8]) -> Result<(), FilesystemNarError> {
        let len = u64::try_from(token.len()).map_err(|_| FilesystemNarError::NarBytesLimitExceeded {
            limit_bytes: self.bytes_max,
        })?;
        self.write_bytes(&len.to_le_bytes())?;
        if !token.is_empty() {
            self.write_bytes(token)?;
        }
        let pad = pad_len(len);
        if pad > 0 {
            self.write_bytes(&ZERO_PAD[..pad])?;
        }
        Ok(())
    }

    fn finish(mut self) -> (u64, NixHash) {
        if !self.buf.is_empty() {
            self.state.update(&self.buf);
            self.buf.clear();
        }
        assert!(self.bytes_written <= self.bytes_max, "NAR writer must obey byte limit");
        (self.bytes_written, self.state.finish())
    }
}

enum NarPlanOp {
    OpenDir,
    EntryName(Box<[u8]>),
    Leaf(usize),
    CloseEntry,
    CloseDir,
}

enum TopPlanOp {
    Direct(NarPlanOp),
    SubtreeSlot(usize),
}

struct PendingSubtree {
    path: PathBuf,
    depth: usize,
}

type SubtreePlanResult = Result<(Vec<NarPlanOp>, Vec<LeafTask>), FilesystemNarError>;

enum LeafTask {
    Regular(PathBuf),
    Symlink(PathBuf),
}

enum PrefetchedLeaf {
    RegularBuffered {
        executable: bool,
        bytes: Vec<u8>,
    },
    RegularStreaming {
        path: PathBuf,
        file: File,
        expected_len: u64,
        executable: bool,
    },
    Symlink {
        target: Vec<u8>,
    },
}

struct DirEntrySortItem {
    disk: OsString,
    archive_len: usize,
    child_path: PathBuf,
    file_type: Option<fs::FileType>,
}

impl DirEntrySortItem {
    #[inline]
    fn archive_bytes(&self) -> &[u8] {
        &self.disk.as_bytes()[..self.archive_len]
    }
}

struct WindowState {
    next_to_claim: usize,
    next_needed: usize,
    aborted: bool,
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn open_regular_nofollow(path: &Path) -> Result<File, FilesystemNarError> {
    let mut opts = OpenOptions::new();
    opts.read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    Ok(opts.open(path)?)
}

fn prefetch_leaf(task: &LeafTask) -> Result<PrefetchedLeaf, FilesystemNarError> {
    match task {
        LeafTask::Symlink(path) => {
            let target = fs::read_link(path)?;
            Ok(PrefetchedLeaf::Symlink {
                target: target.into_os_string().into_vec(),
            })
        }
        LeafTask::Regular(path) => {
            let file = open_regular_nofollow(path)?;
            let meta = file.metadata()?;
            if !meta.is_file() {
                return Err(FilesystemNarError::Upstream(nar::Error::UnsupportedFileType(path.clone())));
            }
            let expected_len = meta.len();
            let executable = (meta.mode() & 0o100) != 0;
            if expected_len <= PREFETCH_FILE_MAX_BYTES {
                let expected_usize = usize::try_from(expected_len).unwrap_or(0);
                let mut file = file;
                let mut bytes = if path.as_os_str().as_bytes().starts_with(b"/nix/store/") {
                    let mut buf = vec![0u8; expected_usize];
                    if expected_usize > 0 {
                        file.read_exact(&mut buf).map_err(|err| {
                            if err.kind() == std::io::ErrorKind::UnexpectedEof {
                                FilesystemNarError::Upstream(nar::Error::FileChanged(path.clone()))
                            } else {
                                FilesystemNarError::Io(err)
                            }
                        })?;
                    }
                    buf
                } else {
                    let mut buf = Vec::with_capacity(expected_usize.saturating_add(1));
                    file.take(expected_len.saturating_add(1)).read_to_end(&mut buf)?;
                    buf
                };
                let observed_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
                if observed_len != expected_len {
                    return Err(FilesystemNarError::Upstream(nar::Error::FileChanged(path.clone())));
                }
                bytes.truncate(expected_usize);
                Ok(PrefetchedLeaf::RegularBuffered { executable, bytes })
            } else {
                Ok(PrefetchedLeaf::RegularStreaming {
                    path: path.clone(),
                    file,
                    expected_len,
                    executable,
                })
            }
        }
    }
}

fn write_prefetched_leaf(
    writer: &mut BufferedDigestWriter,
    leaf: PrefetchedLeaf,
    stream_buf: &mut Vec<u8>,
) -> Result<(), FilesystemNarError> {
    match leaf {
        PrefetchedLeaf::Symlink { target } => {
            writer.write_bytes(NAR_OPEN_SYMLINK)?;
            writer.write_token(&target)?;
            writer.write_bytes(NAR_CLOSE)?;
        }
        PrefetchedLeaf::RegularBuffered { executable, bytes } => {
            writer.write_bytes(if executable {
                NAR_OPEN_REGULAR_EXEC
            } else {
                NAR_OPEN_REGULAR
            })?;
            writer.write_token(&bytes)?;
            writer.write_bytes(NAR_CLOSE)?;
        }
        PrefetchedLeaf::RegularStreaming {
            path,
            mut file,
            expected_len,
            executable,
        } => {
            if stream_buf.len() < STREAM_READ_BUF_BYTES {
                stream_buf.resize(STREAM_READ_BUF_BYTES, 0);
            }
            writer.write_bytes(if executable {
                NAR_OPEN_REGULAR_EXEC
            } else {
                NAR_OPEN_REGULAR
            })?;
            writer.write_bytes(&expected_len.to_le_bytes())?;
            let mut copied: u64 = 0;
            loop {
                let n = file.read(stream_buf)?;
                if n == 0 {
                    break;
                }
                let chunk_u64 = u64::try_from(n).unwrap_or(u64::MAX);
                copied = copied.saturating_add(chunk_u64);
                if copied > expected_len {
                    return Err(FilesystemNarError::Upstream(nar::Error::FileChanged(path)));
                }
                writer.write_bytes(&stream_buf[..n])?;
            }
            if copied != expected_len {
                return Err(FilesystemNarError::Upstream(nar::Error::FileChanged(path)));
            }
            let pad = pad_len(expected_len);
            if pad > 0 {
                writer.write_bytes(&ZERO_PAD[..pad])?;
            }
            writer.write_bytes(NAR_CLOSE)?;
        }
    }
    Ok(())
}

fn build_dir_plan_shallow(
    dir_path: &Path,
    case_hack: CaseHackPolicy,
    depth: usize,
    top_ops: &mut Vec<TopPlanOp>,
    top_leaves: &mut Vec<LeafTask>,
    pending: &mut Vec<PendingSubtree>,
) -> Result<(), FilesystemNarError> {
    if depth >= MAX_DEPTH {
        return Err(FilesystemNarError::Upstream(nar::Error::MaxDepth(MAX_DEPTH)));
    }
    top_ops.push(TopPlanOp::Direct(NarPlanOp::OpenDir));

    let mut entries: Vec<DirEntrySortItem> = Vec::new();
    for entry in fs::read_dir(dir_path)? {
        let entry = entry?;
        let disk = entry.file_name();
        let bytes = disk.as_bytes();
        let archive_len = if case_hack == CaseHackPolicy::Enabled {
            find_subslice(bytes, CASE_HACK_SUFFIX).unwrap_or(bytes.len())
        } else {
            bytes.len()
        };
        let file_type = entry.file_type().ok();
        entries.push(DirEntrySortItem {
            disk,
            archive_len,
            child_path: entry.path(),
            file_type,
        });
    }
    entries.sort_by(|a, b| a.archive_bytes().cmp(b.archive_bytes()));

    if case_hack == CaseHackPolicy::Enabled {
        for pair in entries.windows(2) {
            if pair[0].archive_bytes() == pair[1].archive_bytes() {
                return Err(FilesystemNarError::Upstream(nar::Error::CaseHackEncodeCollision(
                    pair[0].child_path.clone(),
                    pair[1].child_path.clone(),
                )));
            }
        }
    }

    for item in entries {
        let archive_name: Box<[u8]> = item.archive_bytes().into();
        let ft = match item.file_type {
            Some(ft) => ft,
            None => fs::symlink_metadata(&item.child_path)?.file_type(),
        };
        top_ops.push(TopPlanOp::Direct(NarPlanOp::EntryName(archive_name)));
        if ft.is_symlink() {
            if depth + 1 >= MAX_DEPTH {
                return Err(FilesystemNarError::Upstream(nar::Error::MaxDepth(MAX_DEPTH)));
            }
            let idx = top_leaves.len();
            top_leaves.push(LeafTask::Symlink(item.child_path));
            top_ops.push(TopPlanOp::Direct(NarPlanOp::Leaf(idx)));
        } else if ft.is_file() {
            if depth + 1 >= MAX_DEPTH {
                return Err(FilesystemNarError::Upstream(nar::Error::MaxDepth(MAX_DEPTH)));
            }
            let idx = top_leaves.len();
            top_leaves.push(LeafTask::Regular(item.child_path));
            top_ops.push(TopPlanOp::Direct(NarPlanOp::Leaf(idx)));
        } else if ft.is_dir() {
            if depth + 1 >= PARALLEL_WALK_SPLIT_DEPTH {
                let slot = pending.len();
                pending.push(PendingSubtree {
                    path: item.child_path,
                    depth: depth + 1,
                });
                top_ops.push(TopPlanOp::SubtreeSlot(slot));
            } else {
                build_dir_plan_shallow(&item.child_path, case_hack, depth + 1, top_ops, top_leaves, pending)?;
            }
        } else {
            return Err(FilesystemNarError::Upstream(nar::Error::UnsupportedFileType(item.child_path)));
        }
        top_ops.push(TopPlanOp::Direct(NarPlanOp::CloseEntry));
    }

    top_ops.push(TopPlanOp::Direct(NarPlanOp::CloseDir));
    Ok(())
}

fn build_root_dir_plan(
    root_path: &Path,
    case_hack: CaseHackPolicy,
) -> Result<(Vec<NarPlanOp>, Vec<LeafTask>), FilesystemNarError> {
    let mut top_ops = Vec::with_capacity(256);
    let mut top_leaves = Vec::with_capacity(128);
    let mut pending = Vec::new();
    build_dir_plan_shallow(root_path, case_hack, 0, &mut top_ops, &mut top_leaves, &mut pending)?;

    if pending.is_empty() {
        let ops = top_ops
            .into_iter()
            .map(|op| match op {
                TopPlanOp::Direct(inner) => inner,
                TopPlanOp::SubtreeSlot(_) => unreachable!("pending is empty"),
            })
            .collect();
        return Ok((ops, top_leaves));
    }

    let mut completed: Vec<Option<SubtreePlanResult>> = (0..pending.len()).map(|_| None).collect();
    if pending.len() < PARALLEL_WALK_MIN_SUBTREES {
        for (slot, sub) in pending.iter().enumerate() {
            let mut sub_ops = Vec::new();
            let mut sub_leaves = Vec::new();
            let res = build_dir_plan(&sub.path, case_hack, sub.depth, &mut sub_ops, &mut sub_leaves)
                .map(|()| (sub_ops, sub_leaves));
            completed[slot] = Some(res);
        }
    } else {
        let worker_count = std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(MAX_WORKERS)
            .min(pending.len())
            .max(1);
        let next_idx = AtomicUsize::new(0);
        let slots: Vec<Mutex<Option<SubtreePlanResult>>> = (0..pending.len()).map(|_| Mutex::new(None)).collect();
        std::thread::scope(|scope| {
            for _ in 0..worker_count {
                let next_ref = &next_idx;
                let pending_ref = &pending;
                let slots_ref = &slots;
                scope.spawn(move || {
                    loop {
                        let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                        if idx >= pending_ref.len() {
                            return;
                        }
                        let sub = &pending_ref[idx];
                        let mut sub_ops = Vec::with_capacity(64);
                        let mut sub_leaves = Vec::with_capacity(32);
                        let res = build_dir_plan(&sub.path, case_hack, sub.depth, &mut sub_ops, &mut sub_leaves)
                            .map(|()| (sub_ops, sub_leaves));
                        if let Ok(mut guard) = slots_ref[idx].lock() {
                            *guard = Some(res);
                        }
                    }
                });
            }
        });
        for (idx, cell) in slots.into_iter().enumerate() {
            completed[idx] = cell.into_inner().ok().flatten();
        }
    }

    // Stitch subtrees back in exact canonical order with contiguous leaf indices.
    let mut top_leaf_slots: Vec<Option<LeafTask>> = top_leaves.into_iter().map(Some).collect();
    let mut ops = Vec::with_capacity(top_ops.len());
    let mut leaves = Vec::with_capacity(top_leaf_slots.len());
    for op in top_ops {
        match op {
            TopPlanOp::Direct(NarPlanOp::Leaf(orig_idx)) => {
                if let Some(task) = top_leaf_slots[orig_idx].take() {
                    let new_idx = leaves.len();
                    leaves.push(task);
                    ops.push(NarPlanOp::Leaf(new_idx));
                }
            }
            TopPlanOp::Direct(other) => ops.push(other),
            TopPlanOp::SubtreeSlot(slot) => {
                let res = completed[slot]
                    .take()
                    .ok_or_else(|| FilesystemNarError::Worker(format!("missing subtree plan slot {slot}")))?;
                let (sub_ops, sub_leaves) = res?;
                let base = leaves.len();
                leaves.extend(sub_leaves);
                ops.reserve(sub_ops.len());
                for sub_op in sub_ops {
                    match sub_op {
                        NarPlanOp::Leaf(i) => ops.push(NarPlanOp::Leaf(base + i)),
                        other => ops.push(other),
                    }
                }
            }
        }
    }
    Ok((ops, leaves))
}

fn build_dir_plan(
    dir_path: &Path,
    case_hack: CaseHackPolicy,
    depth: usize,
    ops: &mut Vec<NarPlanOp>,
    leaves: &mut Vec<LeafTask>,
) -> Result<(), FilesystemNarError> {
    if depth >= MAX_DEPTH {
        return Err(FilesystemNarError::Upstream(nar::Error::MaxDepth(MAX_DEPTH)));
    }
    ops.push(NarPlanOp::OpenDir);

    let mut entries: Vec<DirEntrySortItem> = Vec::new();
    for entry in fs::read_dir(dir_path)? {
        let entry = entry?;
        let disk = entry.file_name();
        let bytes = disk.as_bytes();
        let archive_len = if case_hack == CaseHackPolicy::Enabled {
            find_subslice(bytes, CASE_HACK_SUFFIX).unwrap_or(bytes.len())
        } else {
            bytes.len()
        };
        let file_type = entry.file_type().ok();
        entries.push(DirEntrySortItem {
            disk,
            archive_len,
            child_path: entry.path(),
            file_type,
        });
    }
    entries.sort_by(|a, b| a.archive_bytes().cmp(b.archive_bytes()));

    if case_hack == CaseHackPolicy::Enabled {
        for pair in entries.windows(2) {
            if pair[0].archive_bytes() == pair[1].archive_bytes() {
                return Err(FilesystemNarError::Upstream(nar::Error::CaseHackEncodeCollision(
                    pair[0].child_path.clone(),
                    pair[1].child_path.clone(),
                )));
            }
        }
    }

    for item in entries {
        let archive_name: Box<[u8]> = item.archive_bytes().into();
        let ft = match item.file_type {
            Some(ft) => ft,
            None => fs::symlink_metadata(&item.child_path)?.file_type(),
        };
        ops.push(NarPlanOp::EntryName(archive_name));
        if ft.is_symlink() {
            if depth + 1 >= MAX_DEPTH {
                return Err(FilesystemNarError::Upstream(nar::Error::MaxDepth(MAX_DEPTH)));
            }
            let idx = leaves.len();
            leaves.push(LeafTask::Symlink(item.child_path));
            ops.push(NarPlanOp::Leaf(idx));
        } else if ft.is_file() {
            if depth + 1 >= MAX_DEPTH {
                return Err(FilesystemNarError::Upstream(nar::Error::MaxDepth(MAX_DEPTH)));
            }
            let idx = leaves.len();
            leaves.push(LeafTask::Regular(item.child_path));
            ops.push(NarPlanOp::Leaf(idx));
        } else if ft.is_dir() {
            build_dir_plan(&item.child_path, case_hack, depth + 1, ops, leaves)?;
        } else {
            return Err(FilesystemNarError::Upstream(nar::Error::UnsupportedFileType(item.child_path)));
        }
        ops.push(NarPlanOp::CloseEntry);
    }

    ops.push(NarPlanOp::CloseDir);
    Ok(())
}

fn hash_planned_tree_sequential(
    writer: &mut BufferedDigestWriter,
    ops: &[NarPlanOp],
    leaves: &[LeafTask],
) -> Result<(), FilesystemNarError> {
    let mut stream_buf = Vec::new();
    for op in ops {
        match op {
            NarPlanOp::OpenDir => writer.write_bytes(NAR_OPEN_DIR)?,
            NarPlanOp::EntryName(name) => {
                writer.write_bytes(NAR_ENTRY_OPEN)?;
                writer.write_token(name)?;
                writer.write_bytes(NAR_ENTRY_NODE)?;
            }
            NarPlanOp::Leaf(idx) => {
                let leaf = prefetch_leaf(&leaves[*idx])?;
                write_prefetched_leaf(writer, leaf, &mut stream_buf)?;
            }
            NarPlanOp::CloseEntry | NarPlanOp::CloseDir => writer.write_bytes(NAR_CLOSE)?,
        }
    }
    Ok(())
}

fn hash_planned_tree_parallel(
    writer: &mut BufferedDigestWriter,
    ops: &[NarPlanOp],
    leaves: &[LeafTask],
) -> Result<(), FilesystemNarError> {
    let num_chunks = leaves.len().div_ceil(PARALLEL_BATCH_SIZE);
    let worker_count =
        std::thread::available_parallelism().map_or(1, usize::from).min(MAX_WORKERS).min(num_chunks).max(1);
    if worker_count <= 1 {
        return hash_planned_tree_sequential(writer, ops, leaves);
    }

    let window = (
        Mutex::new(WindowState {
            next_to_claim: 0,
            next_needed: 0,
            aborted: false,
        }),
        Condvar::new(),
    );
    let (tx, rx) = mpsc::channel::<(usize, Vec<Result<PrefetchedLeaf, FilesystemNarError>>)>();

    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            let tx_worker = tx.clone();
            let window_ref = &window;
            scope.spawn(move || {
                let (lock, cvar) = window_ref;
                loop {
                    let chunk_idx = {
                        let mut guard = match lock.lock() {
                            Ok(g) => g,
                            Err(_) => return,
                        };
                        while !guard.aborted
                            && guard.next_to_claim < num_chunks
                            && guard.next_to_claim >= guard.next_needed.saturating_add(MAX_IN_FLIGHT_BATCHES)
                        {
                            guard = match cvar.wait(guard) {
                                Ok(g) => g,
                                Err(_) => return,
                            };
                        }
                        if guard.aborted || guard.next_to_claim >= num_chunks {
                            return;
                        }
                        let claimed = guard.next_to_claim;
                        guard.next_to_claim = claimed + 1;
                        claimed
                    };

                    let start = chunk_idx * PARALLEL_BATCH_SIZE;
                    let end = (start + PARALLEL_BATCH_SIZE).min(leaves.len());
                    let mut batch = Vec::with_capacity(end - start);
                    for task in &leaves[start..end] {
                        batch.push(prefetch_leaf(task));
                    }
                    if tx_worker.send((chunk_idx, batch)).is_err() {
                        return;
                    }
                }
            });
        }
        drop(tx);

        let mut ready: BTreeMap<usize, std::vec::IntoIter<Result<PrefetchedLeaf, FilesystemNarError>>> =
            BTreeMap::new();
        let mut current_chunk_idx: usize = 0;
        let mut current_batch: Option<std::vec::IntoIter<Result<PrefetchedLeaf, FilesystemNarError>>> = None;
        let mut stream_buf = Vec::new();
        let mut leaf_cursor: usize = 0;

        let run_result = (|| -> Result<(), FilesystemNarError> {
            for op in ops {
                match op {
                    NarPlanOp::OpenDir => writer.write_bytes(NAR_OPEN_DIR)?,
                    NarPlanOp::EntryName(name) => {
                        writer.write_bytes(NAR_ENTRY_OPEN)?;
                        writer.write_token(name)?;
                        writer.write_bytes(NAR_ENTRY_NODE)?;
                    }
                    NarPlanOp::Leaf(idx) => {
                        debug_assert_eq!(*idx, leaf_cursor);
                        leaf_cursor += 1;
                        let item = loop {
                            if let Some(batch) = current_batch.as_mut()
                                && let Some(next_item) = batch.next()
                            {
                                break next_item;
                            }
                            if current_batch.is_some() {
                                current_batch = None;
                                current_chunk_idx += 1;
                                let (lock, cvar) = &window;
                                if let Ok(mut guard) = lock.lock() {
                                    guard.next_needed = current_chunk_idx;
                                    cvar.notify_all();
                                }
                            }
                            if let Some(batch) = ready.remove(&current_chunk_idx) {
                                current_batch = Some(batch);
                                continue;
                            }
                            match rx.recv() {
                                Ok((cid, batch)) => {
                                    ready.insert(cid, batch.into_iter());
                                }
                                Err(_) => {
                                    return Err(FilesystemNarError::Worker(
                                        "NAR prefetch worker terminated unexpectedly".to_string(),
                                    ));
                                }
                            }
                        };
                        let prefetched = item?;
                        write_prefetched_leaf(writer, prefetched, &mut stream_buf)?;
                    }
                    NarPlanOp::CloseEntry | NarPlanOp::CloseDir => writer.write_bytes(NAR_CLOSE)?,
                }
            }
            Ok(())
        })();

        if run_result.is_err() {
            let (lock, cvar) = &window;
            if let Ok(mut guard) = lock.lock() {
                guard.aborted = true;
                cvar.notify_all();
            }
            drop(rx);
        }
        run_result
    })
}

/// Fast, bit-identical NAR hasher with 64 KiB digest buffering and bounded parallel file prefetch.
pub(crate) fn observe_path_fast(
    path: &Path,
    request: FilesystemNarRequest,
) -> Result<(u64, NixHash), FilesystemNarError> {
    debug_assert!(request.nar_bytes_max > 0);
    debug_assert!(path.is_absolute());

    let root_meta = fs::symlink_metadata(path)?;
    let ft = root_meta.file_type();
    let mut writer = BufferedDigestWriter::new(request);
    writer.write_bytes(NAR_HEADER)?;

    if ft.is_symlink() {
        let leaf = prefetch_leaf(&LeafTask::Symlink(path.to_path_buf()))?;
        let mut stream_buf = Vec::new();
        write_prefetched_leaf(&mut writer, leaf, &mut stream_buf)?;
        return Ok(writer.finish());
    }
    if ft.is_file() {
        let leaf = prefetch_leaf(&LeafTask::Regular(path.to_path_buf()))?;
        let mut stream_buf = Vec::new();
        write_prefetched_leaf(&mut writer, leaf, &mut stream_buf)?;
        return Ok(writer.finish());
    }
    if !ft.is_dir() {
        return Err(FilesystemNarError::Upstream(nar::Error::UnsupportedFileType(path.to_path_buf())));
    }

    let (ops, leaves) = build_root_dir_plan(path, request.case_hack)?;

    if leaves.len() >= PARALLEL_LEAF_THRESHOLD {
        hash_planned_tree_parallel(&mut writer, &ops, &leaves)?;
    } else {
        hash_planned_tree_sequential(&mut writer, &ops, &leaves)?;
    }
    Ok(writer.finish())
}
