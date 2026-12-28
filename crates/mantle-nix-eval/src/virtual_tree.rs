//! Virtual store objects and their Nix-exact NAR identities.
//!
//! Glue-created store objects (the flake's own `self` tree, filtered
//! `builtins.path` imports, `builtins.toFile` outputs) never exist on disk
//! under `/nix/store` during evaluation. [`VirtualNode`] represents both
//! synthetic in-memory files (`Regular`, `Symlink`, `Directory`) and lazy
//! host-backed files (`HostFile`) whose contents stream directly from disk
//! during NAR hashing, evaluation reads, and store materialization. Executable
//! bits and symlinks of host files are inspected and restored through
//! `nix-archive`, so no platform-specific permission API is needed here.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use nix_archive::nar;
use nix_archive::nar::Event;
use nix_archive::nar::Node;
use sha2::Digest;
use sha2::Sha256;

const MAX_NAR_DEPTH: usize = 64;
const NAR_ZEROS: [u8; 8] = [0; 8];
const NAR_HEADER_PROBE_BYTES: usize = 88;
const NAR_REGULAR_HEADER_PREFIX: [u8; 72] = [
    13, 0, 0, 0, 0, 0, 0, 0, b'n', b'i', b'x', b'-', b'a', b'r', b'c', b'h', b'i', b'v', b'e', b'-', b'1', 0, 0, 0, 1,
    0, 0, 0, 0, 0, 0, 0, b'(', 0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0, 0, 0, 0, 0, b't', b'y', b'p', b'e', 0, 0, 0, 0, 7, 0,
    0, 0, 0, 0, 0, 0, b'r', b'e', b'g', b'u', b'l', b'a', b'r', 0,
];
const NAR_EXECUTABLE_TAG_PREFIX: [u8; 16] = [10, 0, 0, 0, 0, 0, 0, 0, b'e', b'x', b'e', b'c', b'u', b't', b'a', b'b'];
const NAR_CONTENTS_TAG_PREFIX: [u8; 16] = [8, 0, 0, 0, 0, 0, 0, 0, b'c', b'o', b'n', b't', b'e', b'n', b't', b's'];

static STAGING_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Size and SHA-256 digest of a NAR serialisation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NarDigest {
    /// Length of the NAR serialisation in bytes.
    pub nar_size: u64,
    /// SHA-256 over the NAR serialisation.
    pub sha256: [u8; 32],
}

impl From<(u64, [u8; 32])> for NarDigest {
    fn from((nar_size, sha256): (u64, [u8; 32])) -> Self {
        Self { nar_size, sha256 }
    }
}

/// A file-system tree with NAR semantics (in-memory regular files, lazy
/// host-backed regular files, symlinks, and byte-ordered directories).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VirtualNode {
    /// An in-memory regular file (used for synthetic files such as `toFile`).
    Regular {
        /// Owner-execute bit as recorded in the NAR.
        executable: bool,
        /// File contents.
        contents: Vec<u8>,
    },
    /// A lazy host-backed regular file whose bytes stream directly from disk
    /// during NAR hashing, `open()`, and `materialize_into()`.
    HostFile {
        /// Host path to the backing regular file.
        path: PathBuf,
        /// Owner-execute bit as recorded in the NAR.
        executable: bool,
    },
    /// A symbolic link.
    Symlink {
        /// Raw link target.
        target: Vec<u8>,
    },
    /// A directory whose children are ordered by raw byte name.
    Directory(BTreeMap<Vec<u8>, VirtualNode>),
}

impl VirtualNode {
    /// An empty directory.
    pub const fn empty_directory() -> Self {
        Self::Directory(BTreeMap::new())
    }

    /// A non-executable regular file.
    pub const fn text(contents: Vec<u8>) -> Self {
        Self::Regular {
            executable: false,
            contents,
        }
    }

    /// Reads a host path (file, symlink, or directory) eagerly into memory,
    /// keeping executable bits and symlink targets exactly as Nix would
    /// archive them.
    pub fn from_host_path(path: &Path) -> Result<Self, nar::Error> {
        let mut archive = Vec::new();
        nar::encode_path(&mut archive, path)?;
        Self::from_nar(&archive)
    }

    /// Captures a host path (file, symlink, or directory) lazily, recording
    /// only paths and executable bits for regular files without buffering
    /// their contents into RAM.
    pub fn from_host_path_lazy(path: &Path) -> Result<Self, nar::Error> {
        Self::from_host_path_lazy_depth(path, 0)
    }

    fn from_host_path_lazy_depth(path: &Path, depth: usize) -> Result<Self, nar::Error> {
        if depth >= MAX_NAR_DEPTH {
            return Err(nar::Error::MaxDepth(MAX_NAR_DEPTH));
        }
        let metadata = fs::symlink_metadata(path)?;
        if metadata.file_type().is_symlink() {
            let target = fs::read_link(path)?;
            return Ok(Self::Symlink {
                target: target.into_os_string().into_encoded_bytes(),
            });
        }
        if metadata.is_file() {
            let executable = probe_host_executable(path)?;
            return Ok(Self::HostFile {
                path: path.to_path_buf(),
                executable,
            });
        }
        if metadata.is_dir() {
            let mut children = BTreeMap::new();
            for entry in fs::read_dir(path)? {
                let entry = entry?;
                let name = entry.file_name().into_encoded_bytes();
                let child = Self::from_host_path_lazy_depth(&entry.path(), depth + 1)?;
                children.insert(name, child);
            }
            return Ok(Self::Directory(children));
        }
        Err(nar::Error::UnsupportedFileType(path.to_path_buf()))
    }

    /// Decodes one NAR archive into an owned tree.
    pub fn from_nar(archive: &[u8]) -> Result<Self, nar::Error> {
        let mut open_dirs: Vec<OpenDirectory> = Vec::new();
        let mut root: Option<VirtualNode> = None;
        nar::decode_events(archive, |event| {
            match event {
                Event::DirectoryStart { name } => open_dirs.push((owned_name(name), BTreeMap::new())),
                Event::DirectoryEnd { .. } => {
                    let (name, children) = open_dirs.pop().ok_or(nar::Error::InvalidRestoreState)?;
                    attach_child(&mut open_dirs, &mut root, name, Self::Directory(children));
                }
                Event::Regular {
                    name,
                    executable,
                    contents,
                } => {
                    let node = Self::Regular {
                        executable,
                        contents: contents.to_vec(),
                    };
                    attach_child(&mut open_dirs, &mut root, owned_name(name), node);
                }
                Event::Symlink { name, target } => {
                    let node = Self::Symlink {
                        target: target.to_vec(),
                    };
                    attach_child(&mut open_dirs, &mut root, owned_name(name), node);
                }
            }
            Ok(())
        })?;
        root.ok_or(nar::Error::UnexpectedEof)
    }

    /// Streams the Nix-exact NAR serialisation of this tree into `writer`,
    /// reading [`Self::HostFile`] payloads directly from disk without buffering
    /// whole files in memory.
    pub fn encode_nar(&self, writer: &mut impl Write) -> Result<(), nar::Error> {
        write_nar_token(writer, b"nix-archive-1")?;
        let mut copy_buf = vec![0u8; 64 * 1024];
        encode_node_streaming(writer, self, 0, &mut copy_buf)
    }

    /// NAR size and SHA-256 of this tree (streaming; never buffers host files
    /// into RAM).
    pub fn nar_digest(&self) -> Result<NarDigest, nar::Error> {
        let mut sink = NarHashSink::new();
        self.encode_nar(&mut sink)?;
        Ok(sink.finish())
    }

    /// Full NAR serialisation of this tree.
    pub fn to_nar(&self) -> Result<Vec<u8>, nar::Error> {
        let mut archive = Vec::new();
        self.encode_nar(&mut archive)?;
        Ok(archive)
    }

    /// Writes this tree to `destination`, which must not exist yet, streaming
    /// [`Self::HostFile`] payloads directly from disk to disk.
    pub fn restore_to(&self, destination: &Path) -> Result<(), nar::Error> {
        if self.has_non_utf8_name() {
            return nar::restore_path(&self.to_nar()?, destination);
        }
        restore_node_streaming(self, destination, 0)
    }

    /// Materializes this tree into `destination` via a sibling staging path
    /// and an atomic rename, streaming host-backed files directly from disk.
    /// An already-present destination is left untouched.
    pub fn restore_atomically(&self, destination: &Path) -> io::Result<bool> {
        restore_with_staging(destination, |staging| self.restore_to(staging).map_err(io::Error::other))
    }

    /// Follows `components` through directories without resolving symlinks.
    pub fn lookup(&self, components: &[Vec<u8>]) -> Option<&Self> {
        let mut current = self;
        for component in components {
            match current {
                Self::Directory(children) => current = children.get(component)?,
                Self::Regular { .. } | Self::HostFile { .. } | Self::Symlink { .. } => return None,
            }
        }
        Some(current)
    }

    /// Inserts `node` at `components`, creating intermediate directories.
    /// Fails when a non-directory sits on the way.
    pub fn insert(&mut self, components: &[Vec<u8>], node: Self) -> io::Result<()> {
        let Some((last, parents)) = components.split_last() else {
            *self = node;
            return Ok(());
        };
        let mut current = self;
        for component in parents {
            let Self::Directory(children) = current else {
                return Err(io::Error::other("cannot insert below a non-directory"));
            };
            current = children.entry(component.clone()).or_insert_with(Self::empty_directory);
        }
        match current {
            Self::Directory(children) => {
                children.insert(last.clone(), node);
                Ok(())
            }
            Self::Regular { .. } | Self::HostFile { .. } | Self::Symlink { .. } => {
                Err(io::Error::other("cannot insert below a non-directory"))
            }
        }
    }

    fn has_non_utf8_name(&self) -> bool {
        match self {
            Self::Directory(children) => {
                children.iter().any(|(name, child)| std::str::from_utf8(name).is_err() || child.has_non_utf8_name())
            }
            Self::Regular { .. } | Self::HostFile { .. } | Self::Symlink { .. } => false,
        }
    }
}

/// A directory being decoded: its name and the children seen so far.
type OpenDirectory = (Vec<u8>, BTreeMap<Vec<u8>, VirtualNode>);

fn owned_name(name: Option<&[u8]>) -> Vec<u8> {
    name.map(<[u8]>::to_vec).unwrap_or_default()
}

fn attach_child(open_dirs: &mut [OpenDirectory], root: &mut Option<VirtualNode>, name: Vec<u8>, node: VirtualNode) {
    match open_dirs.last_mut() {
        Some((_, children)) => {
            children.insert(name, node);
        }
        None => *root = Some(node),
    }
}

#[derive(Default)]
struct NarHeaderSniffer {
    buf: Vec<u8>,
    stopped: bool,
}

impl Write for NarHeaderSniffer {
    fn write(&mut self, chunk: &[u8]) -> io::Result<usize> {
        if self.stopped {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "nar header probed"));
        }
        self.buf.extend_from_slice(chunk);
        if self.buf.len() >= NAR_HEADER_PROBE_BYTES {
            self.stopped = true;
            return Err(io::Error::new(io::ErrorKind::WriteZero, "nar header probed"));
        }
        Ok(chunk.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Reads the owner-execute bit of a regular host file via `nix-archive`'s NAR
/// header without reading any file payload bytes or calling platform-specific
/// permission APIs.
fn probe_host_executable(path: &Path) -> Result<bool, nar::Error> {
    let mut sniffer = NarHeaderSniffer {
        buf: Vec::with_capacity(128),
        stopped: false,
    };
    let outcome = nar::encode_path(&mut sniffer, path);
    if !sniffer.stopped {
        outcome?;
    }
    let header = sniffer
        .buf
        .get(..NAR_HEADER_PROBE_BYTES)
        .ok_or_else(|| nar::Error::UnsupportedFileType(path.to_path_buf()))?;
    if !header.starts_with(&NAR_REGULAR_HEADER_PREFIX) {
        return Err(nar::Error::UnsupportedFileType(path.to_path_buf()));
    }
    let tag = header
        .get(NAR_REGULAR_HEADER_PREFIX.len()..)
        .ok_or_else(|| nar::Error::UnsupportedFileType(path.to_path_buf()))?;
    if tag == NAR_EXECUTABLE_TAG_PREFIX {
        Ok(true)
    } else if tag == NAR_CONTENTS_TAG_PREFIX {
        Ok(false)
    } else {
        Err(nar::Error::UnsupportedFileType(path.to_path_buf()))
    }
}

struct NarHashSink {
    hasher: Sha256,
    nar_size: u64,
}

impl NarHashSink {
    fn new() -> Self {
        Self {
            hasher: Sha256::new(),
            nar_size: 0,
        }
    }

    fn finish(self) -> NarDigest {
        NarDigest {
            nar_size: self.nar_size,
            sha256: self.hasher.finalize().into(),
        }
    }
}

impl Write for NarHashSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.hasher.update(buf);
        self.nar_size = self.nar_size.saturating_add(u64::try_from(buf.len()).unwrap_or(u64::MAX));
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn nar_pad_len(len: u64) -> usize {
    let rem = usize::try_from(len % 8).unwrap_or(0);
    (8 - rem) % 8
}

fn write_nar_token(writer: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    let len = u64::try_from(bytes.len()).map_err(io::Error::other)?;
    writer.write_all(&len.to_le_bytes())?;
    writer.write_all(bytes)?;
    writer.write_all(&NAR_ZEROS[..nar_pad_len(len)])
}

fn validate_nar_name(name: &[u8]) -> Result<(), nar::Error> {
    if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') || name.contains(&0) {
        return Err(nar::Error::InvalidName(String::from_utf8_lossy(name).into_owned()));
    }
    Ok(())
}

fn encode_node_streaming(
    writer: &mut impl Write,
    node: &VirtualNode,
    depth: usize,
    copy_buf: &mut [u8],
) -> Result<(), nar::Error> {
    if depth >= MAX_NAR_DEPTH {
        return Err(nar::Error::MaxDepth(MAX_NAR_DEPTH));
    }
    write_nar_token(writer, b"(")?;
    write_nar_token(writer, b"type")?;
    match node {
        VirtualNode::Regular { executable, contents } => {
            write_nar_token(writer, b"regular")?;
            if *executable {
                write_nar_token(writer, b"executable")?;
                write_nar_token(writer, b"")?;
            }
            write_nar_token(writer, b"contents")?;
            write_nar_token(writer, contents)?;
        }
        VirtualNode::HostFile { path, executable } => {
            let link_meta = fs::symlink_metadata(path)?;
            if !link_meta.is_file() {
                return Err(nar::Error::UnsupportedFileType(path.clone()));
            }
            let mut file = fs::File::open(path)?;
            let metadata = file.metadata()?;
            if !metadata.is_file() {
                return Err(nar::Error::UnsupportedFileType(path.clone()));
            }
            write_nar_token(writer, b"regular")?;
            if *executable {
                write_nar_token(writer, b"executable")?;
                write_nar_token(writer, b"")?;
            }
            write_nar_token(writer, b"contents")?;
            let len = metadata.len();
            writer.write_all(&len.to_le_bytes())?;
            let mut copied = 0u64;
            loop {
                let read = match file.read(copy_buf) {
                    Ok(0) => break,
                    Ok(read) => read,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error.into()),
                };
                let read_u64 = u64::try_from(read).unwrap_or(u64::MAX);
                let next = copied.saturating_add(read_u64);
                if next > len {
                    return Err(nar::Error::FileChanged(path.clone()));
                }
                writer.write_all(&copy_buf[..read])?;
                copied = next;
            }
            if copied != len {
                return Err(nar::Error::FileChanged(path.clone()));
            }
            writer.write_all(&NAR_ZEROS[..nar_pad_len(len)])?;
        }
        VirtualNode::Symlink { target } => {
            write_nar_token(writer, b"symlink")?;
            write_nar_token(writer, b"target")?;
            write_nar_token(writer, target)?;
        }
        VirtualNode::Directory(children) => {
            write_nar_token(writer, b"directory")?;
            for (name, child) in children {
                validate_nar_name(name)?;
                write_nar_token(writer, b"entry")?;
                write_nar_token(writer, b"(")?;
                write_nar_token(writer, b"name")?;
                write_nar_token(writer, name)?;
                write_nar_token(writer, b"node")?;
                encode_node_streaming(writer, child, depth + 1, copy_buf)?;
                write_nar_token(writer, b")")?;
            }
        }
    }
    write_nar_token(writer, b")")?;
    Ok(())
}

#[derive(Clone, Copy)]
enum FileExecMode {
    Regular,
    Executable,
}

impl FileExecMode {
    const fn from_flag(executable: bool) -> Self {
        if executable { Self::Executable } else { Self::Regular }
    }
}

fn create_empty_regular(destination: &Path, mode: FileExecMode) -> Result<(), nar::Error> {
    let mut stub = Vec::with_capacity(144);
    nar::encode_regular(&mut stub, &[], matches!(mode, FileExecMode::Executable))?;
    nar::restore_path(&stub, destination)
}

fn restore_node_streaming(node: &VirtualNode, destination: &Path, depth: usize) -> Result<(), nar::Error> {
    if depth >= MAX_NAR_DEPTH {
        return Err(nar::Error::MaxDepth(MAX_NAR_DEPTH));
    }
    match node {
        VirtualNode::Regular { executable, contents } => {
            create_empty_regular(destination, FileExecMode::from_flag(*executable))?;
            if !contents.is_empty() {
                let mut dst = fs::OpenOptions::new().write(true).open(destination)?;
                dst.write_all(contents)?;
            }
        }
        VirtualNode::HostFile { path, executable } => {
            let link_meta = fs::symlink_metadata(path)?;
            if !link_meta.is_file() {
                return Err(nar::Error::UnsupportedFileType(path.clone()));
            }
            let mut src = fs::File::open(path)?;
            if !src.metadata()?.is_file() {
                return Err(nar::Error::UnsupportedFileType(path.clone()));
            }
            create_empty_regular(destination, FileExecMode::from_flag(*executable))?;
            let mut dst = fs::OpenOptions::new().write(true).open(destination)?;
            io::copy(&mut src, &mut dst)?;
        }
        VirtualNode::Symlink { target } => {
            let mut stub = Vec::with_capacity(96 + target.len());
            nar::encode_tree(&mut stub, &Node::Symlink { target })?;
            nar::restore_path(&stub, destination)?;
        }
        VirtualNode::Directory(children) => {
            fs::create_dir(destination)?;
            for (name, child) in children {
                validate_nar_name(name)?;
                let name_str = std::str::from_utf8(name)
                    .map_err(|_| nar::Error::InvalidName(String::from_utf8_lossy(name).into_owned()))?;
                restore_node_streaming(child, &destination.join(name_str), depth + 1)?;
            }
        }
    }
    Ok(())
}

/// Restores a NAR into `destination` via a sibling staging path and an
/// atomic rename. An already-present destination is left untouched.
pub fn restore_atomically(archive: &[u8], destination: &Path) -> io::Result<bool> {
    restore_with_staging(destination, |staging| nar::restore_path(archive, staging).map_err(io::Error::other))
}

fn restore_with_staging(destination: &Path, populate: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<bool> {
    if destination.symlink_metadata().is_ok() {
        return Ok(false);
    }
    let parent = destination.parent().ok_or_else(|| io::Error::other("store destination has no parent"))?;
    fs::create_dir_all(parent)?;
    let file_name = destination.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    let seq = STAGING_COUNTER.fetch_add(1, Ordering::Relaxed);
    let staging = parent.join(format!(".{file_name}.mantle-staging-{}-{seq}", std::process::id()));
    if staging.symlink_metadata().is_ok() {
        remove_any(&staging)?;
    }
    if let Err(error) = populate(&staging) {
        let _cleanup = remove_any(&staging);
        return Err(error);
    }
    match fs::rename(&staging, destination) {
        Ok(()) => Ok(true),
        Err(error) => {
            let _cleanup = remove_any(&staging);
            if destination.symlink_metadata().is_ok() {
                Ok(false)
            } else {
                Err(error)
            }
        }
    }
}

fn remove_any(path: &Path) -> io::Result<()> {
    if path.symlink_metadata()?.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static VT_TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn scratch_dir(label: &str) -> PathBuf {
        let seq = VT_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("mantle-vtree-{label}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create scratch");
        dir
    }

    fn sample_tree() -> VirtualNode {
        let mut root = VirtualNode::empty_directory();
        root.insert(&[b"bin".to_vec(), b"run".to_vec()], VirtualNode::Regular {
            executable: true,
            contents: b"#!/bin/sh\n".to_vec(),
        })
        .expect("insert executable");
        root.insert(&[b"README".to_vec()], VirtualNode::text(b"hello\n".to_vec())).expect("insert text");
        root.insert(&[b"link".to_vec()], VirtualNode::Symlink {
            target: b"README".to_vec(),
        })
        .expect("insert symlink");
        root
    }

    #[test]
    fn nar_round_trip_preserves_tree() {
        let tree = sample_tree();
        let archive = tree.to_nar().expect("encode");
        assert_eq!(VirtualNode::from_nar(&archive).expect("decode"), tree);
        let digest = tree.nar_digest().expect("hash");
        assert_eq!(digest.nar_size, archive.len() as u64);
    }

    #[test]
    fn single_file_digest_matches_hash_regular() {
        let node = VirtualNode::text(b"hello\n".to_vec());
        let expected = nar::hash_regular(b"hello\n", false);
        assert_eq!(node.nar_digest().expect("hash"), NarDigest::from(expected));
    }

    #[test]
    fn lookup_walks_directories_only() {
        let tree = sample_tree();
        assert!(tree.lookup(&[b"bin".to_vec(), b"run".to_vec()]).is_some());
        assert!(tree.lookup(&[b"README".to_vec(), b"x".to_vec()]).is_none());
    }

    #[test]
    fn lazy_host_file_nar_digest_and_restore_match_eager_tree_byte_for_byte() {
        let root = scratch_dir("lazy-parity");
        let seed_dir = root.join("seed");
        let restored_dir = root.join("restored");

        // Build a tree with empty, unaligned, aligned, multi-chunk (>64 KiB),
        // executable, empty-dir, and symlink entries, then materialize it on disk.
        let mut eager = sample_tree();
        eager.insert(&[b"empty.txt".to_vec()], VirtualNode::text(Vec::new())).expect("insert empty");
        eager
            .insert(&[b"empty-exec.sh".to_vec()], VirtualNode::Regular {
                executable: true,
                contents: Vec::new(),
            })
            .expect("insert empty exec");
        eager
            .insert(&[b"aligned8.bin".to_vec()], VirtualNode::text(b"01234567".to_vec()))
            .expect("insert 8b");
        eager
            .insert(&[b"large.bin".to_vec()], VirtualNode::text(vec![0x5a; 131_075]))
            .expect("insert >64 KiB file");
        eager.insert(&[b"empty-dir".to_vec()], VirtualNode::empty_directory()).expect("insert empty dir");

        let eager_archive = eager.to_nar().expect("eager to_nar");
        nar::restore_path(&eager_archive, &seed_dir).expect("seed host tree");

        let lazy = VirtualNode::from_host_path_lazy(&seed_dir).expect("lazy capture");
        assert!(matches!(
            lazy.lookup(&[b"bin".to_vec(), b"run".to_vec()]),
            Some(VirtualNode::HostFile { executable: true, .. })
        ));
        assert!(matches!(
            lazy.lookup(&[b"empty-exec.sh".to_vec()]),
            Some(VirtualNode::HostFile { executable: true, .. })
        ));
        assert!(matches!(lazy.lookup(&[b"README".to_vec()]), Some(VirtualNode::HostFile { executable: false, .. })));
        assert!(matches!(
            lazy.lookup(&[b"empty.txt".to_vec()]),
            Some(VirtualNode::HostFile { executable: false, .. })
        ));
        assert!(
            matches!(lazy.lookup(&[b"link".to_vec()]), Some(VirtualNode::Symlink { target }) if target == b"README")
        );

        let eager_digest = eager.nar_digest().expect("eager digest");
        let lazy_digest = lazy.nar_digest().expect("lazy digest");
        let disk_digest = NarDigest::from(nar::hash_path(&seed_dir).expect("hash_path"));
        assert_eq!(lazy_digest, eager_digest, "lazy HostFile digest must match eager Regular digest");
        assert_eq!(lazy_digest, disk_digest, "lazy HostFile digest must match nix-archive hash_path");
        assert_eq!(lazy.to_nar().expect("lazy to_nar"), eager_archive, "NAR bytes must match byte-for-byte");

        let materialized = lazy.restore_atomically(&restored_dir).expect("restore_atomically");
        assert!(materialized);
        let restored_digest = NarDigest::from(nar::hash_path(&restored_dir).expect("hash restored"));
        assert_eq!(restored_digest, eager_digest, "streaming restore must preserve contents, exec bits, and symlinks");
        assert!(!lazy.restore_atomically(&restored_dir).expect("second restore is warm no-op"));

        let _ = fs::remove_dir_all(&root);
    }
}
