//! In-memory store objects and their Nix-exact NAR identities.
//!
//! Glue-created store objects (the flake's own `self` tree, filtered
//! `builtins.path` imports, `builtins.toFile` outputs) never exist on disk
//! during evaluation. [`VirtualNode`] holds them as an owned tree, hashes them
//! with `nix-archive` (byte-identical to `nix-store --dump`), and restores them
//! into a store directory on demand. Executable bits and symlinks of host files
//! are read through `nix-archive`'s encoder, so no platform-specific
//! permission API is needed here.

use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

use nix_archive::nar;
use nix_archive::nar::Event;
use nix_archive::nar::NamedNode;
use nix_archive::nar::Node;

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

/// An owned file-system tree with NAR semantics (regular files, symlinks,
/// and byte-ordered directories).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VirtualNode {
    /// A regular file.
    Regular {
        /// Owner-execute bit as recorded in the NAR.
        executable: bool,
        /// File contents.
        contents: Vec<u8>,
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

    /// Reads a host path (file, symlink, or directory) into memory, keeping
    /// executable bits and symlink targets exactly as Nix would archive them.
    pub fn from_host_path(path: &Path) -> Result<Self, nar::Error> {
        let mut archive = Vec::new();
        nar::encode_path(&mut archive, path)?;
        Self::from_nar(&archive)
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

    /// NAR size and SHA-256 of this tree.
    pub fn nar_digest(&self) -> Result<NarDigest, nar::Error> {
        self.with_borrowed(|tree| nar::hash_tree(tree).map(NarDigest::from))
    }

    /// Full NAR serialisation of this tree.
    pub fn to_nar(&self) -> Result<Vec<u8>, nar::Error> {
        self.with_borrowed(|tree| {
            let mut archive = Vec::new();
            nar::encode_tree(&mut archive, tree)?;
            Ok(archive)
        })
    }

    /// Writes this tree to `destination`, which must not exist yet.
    pub fn restore_to(&self, destination: &Path) -> Result<(), nar::Error> {
        nar::restore_path(&self.to_nar()?, destination)
    }

    /// Follows `components` through directories without resolving symlinks.
    pub fn lookup(&self, components: &[Vec<u8>]) -> Option<&Self> {
        let mut current = self;
        for component in components {
            match current {
                Self::Directory(children) => current = children.get(component)?,
                Self::Regular { .. } | Self::Symlink { .. } => return None,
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
            Self::Regular { .. } | Self::Symlink { .. } => Err(io::Error::other("cannot insert below a non-directory")),
        }
    }

    fn directory_count(&self) -> usize {
        match self {
            Self::Directory(children) => 1 + children.values().map(Self::directory_count).sum::<usize>(),
            Self::Regular { .. } | Self::Symlink { .. } => 0,
        }
    }

    /// Lends a borrowed `nix-archive` view of this tree to `visit`.
    ///
    /// Directory child slices live in a pre-sized arena of `OnceCell`s that
    /// is filled bottom-up, so the borrowed tree needs no allocation tricks.
    fn with_borrowed<R>(&self, visit: impl FnOnce(&Node<'_>) -> Result<R, nar::Error>) -> Result<R, nar::Error> {
        let arena: Vec<OnceCell<Vec<NamedNode<'_>>>> =
            std::iter::repeat_with(OnceCell::new).take(self.directory_count()).collect();
        let mut next_slot = 0;
        let tree = borrow_node(self, &arena, &mut next_slot)?;
        visit(&tree)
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

fn borrow_node<'a>(
    node: &'a VirtualNode,
    arena: &'a [OnceCell<Vec<NamedNode<'a>>>],
    next_slot: &mut usize,
) -> Result<Node<'a>, nar::Error> {
    match node {
        VirtualNode::Regular { executable, contents } => Ok(Node::Regular {
            executable: *executable,
            contents,
        }),
        VirtualNode::Symlink { target } => Ok(Node::Symlink { target }),
        VirtualNode::Directory(children) => {
            let named = children
                .iter()
                .map(|(name, child)| {
                    Ok(NamedNode {
                        name,
                        node: borrow_node(child, arena, next_slot)?,
                    })
                })
                .collect::<Result<Vec<_>, nar::Error>>()?;
            let slot = arena.get(*next_slot).ok_or(nar::Error::InvalidRestoreState)?;
            *next_slot += 1;
            Ok(Node::Directory(slot.get_or_init(|| named)))
        }
    }
}

/// Restores a NAR into `destination` via a sibling staging path and an
/// atomic rename. An already-present destination is left untouched.
pub fn restore_atomically(archive: &[u8], destination: &Path) -> io::Result<bool> {
    if destination.symlink_metadata().is_ok() {
        return Ok(false);
    }
    let parent = destination.parent().ok_or_else(|| io::Error::other("store destination has no parent"))?;
    fs::create_dir_all(parent)?;
    let file_name = destination.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
    let staging = parent.join(format!(".{file_name}.mantle-staging-{}", std::process::id()));
    if staging.symlink_metadata().is_ok() {
        remove_any(&staging)?;
    }
    nar::restore_path(archive, &staging).map_err(io::Error::other)?;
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
}
