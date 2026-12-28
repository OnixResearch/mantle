//! [`MantleEvalIO`]: the `snix_eval::EvalIO` backend for pure flake evaluation.
//!
//! Every path the evaluator touches is resolved through a [`VirtualStore`]:
//!
//! 1. `/__corepkgs__/fetchurl.nix` → the embedded corepkgs source
//!    ([`crate::builtins::FETCHURL_NIX`]), so `import <nix/fetchurl.nix>` works.
//! 2. `/nix/store/<base>/<sub>` registered by the glue: materialized flake inputs, the flake's own
//!    `self` tree, `toFile` / `path` / `filterSource` results, and fetched files.
//! 3. The physical local store (`/nix/store`).
//! 4. The unprivileged Mantle user store (`<user-store>/<base>`).
//! 5. Anything else under the store is reported as missing (realising it would require
//!    import-from-derivation), and paths outside the store are refused, matching Nix's pure
//!    evaluation mode.
//!
//! Importing a path ([`EvalIO::import_path`]) NAR-hashes it with `nix-archive`
//! and computes the Nix-exact SHA-256 store path with `nix-derivation`; the
//! vendored `nix-compat` path helpers are BLAKE3-patched and never used here.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;

use nix_archive::nar;
use nix_derivation::CAHash;
use nix_derivation::NixHash;
use nix_derivation::StorePath;
use nix_derivation::store_path::STORE_DIR;
use snix_eval::EvalIO;
use snix_eval::FileType;

use crate::virtual_tree::NarDigest;
use crate::virtual_tree::VirtualNode;

/// Virtual directory that serves Nix's bundled corepkgs (`<nix/...>`).
pub const CORE_PKGS_DIR: &str = "/__corepkgs__";
/// `NIX_PATH` entry that points `<nix/...>` at [`CORE_PKGS_DIR`].
pub const CORE_PKGS_NIX_PATH: &str = "nix=/__corepkgs__";
const FETCHURL_FILE: &str = "fetchurl.nix";
const MAX_SYMLINK_HOPS: usize = 40;

/// Which environment variables `builtins.getEnv` may observe.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnvPolicy {
    /// Pure evaluation: every variable reads as unset (`""`).
    Pure,
    /// Like [`EnvPolicy::Pure`], but `PWD` reads as the given project
    /// directory. devenv needs this (Nix also only allows it with `--impure`).
    AllowDevenvPwd(PathBuf),
}

/// Why the glue registered a store object.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum VirtualSourceKind {
    /// The evaluated flake's own source tree (`self`).
    FlakeSelf,
    /// A locked flake input materialized outside the physical store.
    FlakeInput,
    /// A path copied by string coercion, `builtins.path`, or `filterSource`.
    PathImport,
    /// A `builtins.toFile` text file.
    TextFile,
    /// A `builtins.fetchurl` / `fetchTarball` / `fetchGit` download.
    Download,
}

/// Where the bytes of a registered store object live during evaluation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoreObjectSource {
    /// A host file or directory (copied verbatim when materialized).
    Host(PathBuf),
    /// An in-memory tree.
    Tree(Arc<VirtualNode>),
}

/// A store object created or mapped by the glue, which must be materialized
/// into a real store before anything references it at build or shell time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VirtualSourceEntry {
    /// Absolute store path (`/nix/store/<hash>-<name>`).
    pub store_path: String,
    /// Content of the object.
    pub source: StoreObjectSource,
    /// Store-path references (only `toFile` outputs have any).
    pub references: BTreeSet<String>,
    /// Why the object exists.
    pub kind: VirtualSourceKind,
}

impl VirtualSourceEntry {
    /// Store-path basename (`<hash>-<name>`).
    pub fn basename(&self) -> &str {
        self.store_path.rsplit('/').next().unwrap_or_default()
    }

    /// Writes this object to `<store_root>/<basename>` unless it already
    /// exists there, streaming host-backed files directly from disk. Returns
    /// the destination path.
    pub fn materialize_into(&self, store_root: &Path) -> io::Result<PathBuf> {
        let destination = store_root.join(self.basename());
        if destination.symlink_metadata().is_ok() {
            return Ok(destination);
        }
        match &self.source {
            StoreObjectSource::Host(path) => {
                let node = VirtualNode::from_host_path_lazy(path).map_err(io::Error::other)?;
                node.restore_atomically(&destination)?;
            }
            StoreObjectSource::Tree(node) => {
                node.restore_atomically(&destination)?;
            }
        }
        Ok(destination)
    }
}

/// Whether path resolution dereferences a symbolic link at the final component.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum FinalSymlink {
    Follow,
    NoFollow,
}

/// A path resolved to its backing location.
pub(crate) enum Resolved {
    Host(PathBuf),
    Tree {
        root: Arc<VirtualNode>,
        components: Vec<Vec<u8>>,
    },
    CorePkgsDir,
    CorePkgsFile(&'static str),
}

/// Store-path → content map shared by [`MantleEvalIO`] and the builtins.
#[derive(Debug)]
pub struct VirtualStore {
    objects: RefCell<BTreeMap<String, VirtualSourceEntry>>,
    imports: RefCell<BTreeMap<(PathBuf, String, FinalSymlink), StorePath>>,
    verified_host_dirs: RefCell<HashSet<PathBuf>>,
    local_store_dir: Option<PathBuf>,
    user_store_dir: Option<PathBuf>,
}

/// NAR-hashed (recursive) content-addressed store path with no references.
pub fn nar_store_path(name: &str, sha256: [u8; 32]) -> io::Result<StorePath> {
    ca_store_path(name, &CAHash::Nar(NixHash::Sha256(sha256)))
}

/// Content-addressed store path with no references.
pub fn ca_store_path(name: &str, content_address: &CAHash) -> io::Result<StorePath> {
    nix_derivation::store_path::build_ca_path(name, content_address, std::iter::empty(), false)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, format!("store path for {name:?}: {error}")))
}

/// Splits `/nix/store/<base>/<rest…>` into the basename and the rest.
/// Rejects relative paths and any `..` (`Component::ParentDir`) component.
pub(crate) fn split_store_path(path: &Path) -> Option<(String, Vec<Vec<u8>>)> {
    if !path.is_absolute() {
        return None;
    }
    let relative = path.strip_prefix(STORE_DIR).ok()?;
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(name) => parts.push(name.as_encoded_bytes().to_vec()),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    let mut iter = parts.into_iter();
    let base = String::from_utf8(iter.next()?).ok()?;
    Some((base, iter.collect()))
}

/// Lexically normalises `.` and `..` components of an absolute path.
pub(crate) fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::from("/");
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(name) => out.push(name),
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    out
}

fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
}

fn not_found(path: &Path, why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, format!("{}: {why}", path.display()))
}

fn permission_denied(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message.into())
}

fn snix_file_type(node: &VirtualNode) -> FileType {
    match node {
        VirtualNode::Regular { .. } | VirtualNode::HostFile { .. } => FileType::Regular,
        VirtualNode::Symlink { .. } => FileType::Symlink,
        VirtualNode::Directory(_) => FileType::Directory,
    }
}

impl VirtualStore {
    /// A store that falls back to `local_store_dir` (usually `/nix/store`)
    /// and then to `user_store_dir` for paths the glue did not register.
    pub fn new(local_store_dir: Option<PathBuf>, user_store_dir: Option<PathBuf>) -> Self {
        Self {
            objects: RefCell::new(BTreeMap::new()),
            imports: RefCell::new(BTreeMap::new()),
            verified_host_dirs: RefCell::new(HashSet::new()),
            local_store_dir,
            user_store_dir,
        }
    }

    /// Registers `source` as the content of `store_path` (first wins).
    pub fn register(
        &self,
        store_path: &StorePath,
        source: StoreObjectSource,
        references: BTreeSet<String>,
        kind: VirtualSourceKind,
    ) {
        let entry = VirtualSourceEntry {
            store_path: store_path.to_absolute_path(),
            source,
            references,
            kind,
        };
        self.objects.borrow_mut().entry(store_path.to_basename()).or_insert(entry);
    }

    /// Whether `store_path` is registered, or present in the local or user store.
    pub fn contains(&self, store_path: &StorePath) -> bool {
        let base = store_path.to_basename();
        self.objects.borrow().contains_key(&base) || self.fallback_root(&base).is_some()
    }

    /// Store-level references of a registered object (empty when unknown).
    pub fn references_of(&self, store_path: &StorePath) -> BTreeSet<String> {
        self.objects
            .borrow()
            .get(&store_path.to_basename())
            .map(|entry| entry.references.clone())
            .unwrap_or_default()
    }

    /// All registered objects that are not already present, byte for byte,
    /// at their own path in the local store.
    pub fn virtual_sources(&self) -> BTreeMap<String, VirtualSourceEntry> {
        let local = self.local_store_dir.as_deref();
        self.objects
            .borrow()
            .iter()
            .filter(|(base, entry)| match (&entry.source, local) {
                (StoreObjectSource::Host(path), Some(local)) => *path != local.join(base),
                _ => true,
            })
            .map(|(_, entry)| (entry.store_path.clone(), entry.clone()))
            .collect()
    }

    fn fallback_root(&self, base: &str) -> Option<PathBuf> {
        [self.local_store_dir.as_deref(), self.user_store_dir.as_deref()]
            .into_iter()
            .flatten()
            .map(|root| root.join(base))
            .find(|candidate| candidate.symlink_metadata().is_ok())
    }

    /// Resolves `path` to its backing location. Symlinks in both host-backed
    /// and in-memory store objects are confined to their store object root or
    /// `/nix/store`, followed for every intermediate component, and for the
    /// final component when `final_symlink` is [`FinalSymlink::Follow`].
    pub(crate) fn resolve(&self, path: &Path, final_symlink: FinalSymlink) -> io::Result<Resolved> {
        Ok(self.resolve_with_path(path, final_symlink)?.1)
    }

    /// Like [`Self::resolve`], also returning the canonical virtual store path
    /// reached after following symlinks.
    pub(crate) fn resolve_with_path(
        &self,
        path: &Path,
        final_symlink: FinalSymlink,
    ) -> io::Result<(PathBuf, Resolved)> {
        self.resolve_hops(&normalize(path), final_symlink, 0)
    }

    fn resolve_hops(&self, path: &Path, final_symlink: FinalSymlink, hops: usize) -> io::Result<(PathBuf, Resolved)> {
        if hops > MAX_SYMLINK_HOPS {
            return Err(io::Error::other(format!("{}: too many levels of symbolic links", path.display())));
        }
        if let Ok(rest) = path.strip_prefix(CORE_PKGS_DIR) {
            return match rest.to_str() {
                Some("") => Ok((path.to_path_buf(), Resolved::CorePkgsDir)),
                Some(FETCHURL_FILE) => Ok((path.to_path_buf(), Resolved::CorePkgsFile(crate::builtins::FETCHURL_NIX))),
                _ => Err(not_found(path, "not a bundled corepkgs file")),
            };
        }
        let Some((base, components)) = split_store_path(path) else {
            return Err(permission_denied(format!(
                "access to absolute path '{}' is forbidden in pure evaluation mode",
                path.display()
            )));
        };
        let registered = self.objects.borrow().get(&base).map(|entry| entry.source.clone());
        match registered {
            Some(StoreObjectSource::Host(root)) => self.walk_host(&base, root, components, final_symlink, hops),
            Some(StoreObjectSource::Tree(root)) => self.walk_tree(&base, root, components, final_symlink, hops),
            None => match self.fallback_root(&base) {
                Some(root) => self.walk_host(&base, root, components, final_symlink, hops),
                None => Err(not_found(
                    path,
                    "store path is neither registered nor present locally (realising it would need \
                     import-from-derivation)",
                )),
            },
        }
    }

    /// Validates that a final symlink chain does not escape confinement or
    /// exceed [`MAX_SYMLINK_HOPS`], while tolerating dangling in-store targets.
    fn verify_symlink_confinement(&self, next: &Path, hops: usize) -> io::Result<()> {
        match self.resolve_hops(next, FinalSymlink::Follow, hops) {
            Ok(_) => Ok(()),
            Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn walk_host(
        &self,
        base: &str,
        root: PathBuf,
        components: Vec<Vec<u8>>,
        final_symlink: FinalSymlink,
        hops: usize,
    ) -> io::Result<(PathBuf, Resolved)> {
        if components.is_empty() {
            if self.verified_host_dirs.borrow().contains(&root) {
                return Ok((virtual_path(base, &components), Resolved::Host(root)));
            }
            let root_meta = fs::symlink_metadata(&root)?;
            if root_meta.file_type().is_symlink() {
                let target = fs::read_link(&root)?;
                let next = confined_symlink_destination(base, None, &target, &components)?;
                if final_symlink == FinalSymlink::Follow {
                    return self.resolve_hops(&next, final_symlink, hops + 1);
                }
                self.verify_symlink_confinement(&next, hops + 1)?;
                return Ok((virtual_path(base, &components), Resolved::Host(root)));
            }
            if root_meta.is_dir() {
                self.verified_host_dirs.borrow_mut().insert(root.clone());
            }
            return Ok((virtual_path(base, &components), Resolved::Host(root)));
        }

        let full = join_components(&root, &components);
        if self.verified_host_dirs.borrow().contains(&full) {
            return Ok((virtual_path(base, &components), Resolved::Host(full)));
        }
        let parent_cached = full.parent().is_some_and(|parent| self.verified_host_dirs.borrow().contains(parent));
        let (mut current, start_index) = if parent_cached {
            let parent = full.parent().map(Path::to_path_buf).unwrap_or_else(|| root.clone());
            (parent, components.len() - 1)
        } else {
            if !self.verified_host_dirs.borrow().contains(&root) {
                let root_meta = fs::symlink_metadata(&root)?;
                if root_meta.file_type().is_symlink() {
                    let target = fs::read_link(&root)?;
                    let next = confined_symlink_destination(base, None, &target, &components)?;
                    return self.resolve_hops(&next, final_symlink, hops + 1);
                }
                if !root_meta.is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::NotADirectory,
                        format!("{}: not a directory", virtual_path(base, &components).display()),
                    ));
                }
                self.verified_host_dirs.borrow_mut().insert(root.clone());
            }
            (root, 0)
        };

        for (index, component) in components.iter().enumerate().skip(start_index) {
            current.push(path_from_bytes(component));
            let is_last = index + 1 == components.len();
            if !is_last && self.verified_host_dirs.borrow().contains(&current) {
                continue;
            }
            let meta = fs::symlink_metadata(&current)?;
            if meta.file_type().is_symlink() {
                let target = fs::read_link(&current)?;
                let next =
                    confined_symlink_destination(base, Some(&components[..index]), &target, &components[index + 1..])?;
                if !is_last || final_symlink == FinalSymlink::Follow {
                    return self.resolve_hops(&next, final_symlink, hops + 1);
                }
                self.verify_symlink_confinement(&next, hops + 1)?;
                return Ok((virtual_path(base, &components), Resolved::Host(current)));
            }
            if meta.is_dir() {
                self.verified_host_dirs.borrow_mut().insert(current.clone());
            } else if !is_last {
                return Err(io::Error::new(
                    io::ErrorKind::NotADirectory,
                    format!("{}: not a directory", virtual_path(base, &components).display()),
                ));
            }
        }
        Ok((virtual_path(base, &components), Resolved::Host(current)))
    }

    fn walk_tree(
        &self,
        base: &str,
        root: Arc<VirtualNode>,
        components: Vec<Vec<u8>>,
        final_symlink: FinalSymlink,
        hops: usize,
    ) -> io::Result<(PathBuf, Resolved)> {
        if let VirtualNode::Symlink { target } = root.as_ref() {
            let target_path = path_from_bytes(target);
            let next = confined_symlink_destination(base, None, &target_path, &components)?;
            if !components.is_empty() || final_symlink == FinalSymlink::Follow {
                return self.resolve_hops(&next, final_symlink, hops + 1);
            }
            self.verify_symlink_confinement(&next, hops + 1)?;
            return Ok((virtual_path(base, &components), Resolved::Tree { root, components }));
        }
        let mut node: &VirtualNode = &root;
        for (index, component) in components.iter().enumerate() {
            let VirtualNode::Directory(children) = node else {
                return Err(io::Error::new(
                    io::ErrorKind::NotADirectory,
                    format!("{}: not a directory", virtual_path(base, &components).display()),
                ));
            };
            let Some(child) = children.get(component) else {
                return Err(not_found(&virtual_path(base, &components), "no such file in store object"));
            };
            let is_last = index + 1 == components.len();
            if let VirtualNode::Symlink { target } = child {
                let target_path = path_from_bytes(target);
                let next = confined_symlink_destination(
                    base,
                    Some(&components[..index]),
                    &target_path,
                    &components[index + 1..],
                )?;
                if !is_last || final_symlink == FinalSymlink::Follow {
                    return self.resolve_hops(&next, final_symlink, hops + 1);
                }
                self.verify_symlink_confinement(&next, hops + 1)?;
                return Ok((virtual_path(base, &components), Resolved::Tree { root, components }));
            }
            node = child;
        }
        Ok((virtual_path(base, &components), Resolved::Tree { root, components }))
    }

    /// Copies `path` into the store as Nix's string coercion does: recursive
    /// NAR hashing under `name` (default: the path's basename), preserving a
    /// top-level symlink as a symlink.
    pub fn import_path(&self, path: &Path, name: Option<&str>) -> io::Result<StorePath> {
        self.import_path_with_mode(path, name, FinalSymlink::NoFollow)
    }

    /// Like [`Self::import_path`], with explicit root-symlink handling
    /// (`FinalSymlink::Follow` for `builtins.path`, `NoFollow` for string
    /// coercion).
    pub(crate) fn import_path_with_mode(
        &self,
        path: &Path,
        name: Option<&str>,
        final_symlink: FinalSymlink,
    ) -> io::Result<StorePath> {
        let path = normalize(path);
        let name = match name {
            Some(name) => name.to_owned(),
            None => default_store_name(&path)?,
        };
        let key = (path.clone(), name.clone(), final_symlink);
        if let Some(hit) = self.imports.borrow().get(&key) {
            return Ok(hit.clone());
        }
        let (source, digest) = match self.resolve(&path, final_symlink)? {
            Resolved::Host(host) => {
                let digest = NarDigest::from(nar::hash_path(&host).map_err(io::Error::other)?);
                (StoreObjectSource::Host(host), digest)
            }
            Resolved::Tree { root, components } => {
                let node = match components.is_empty() {
                    true => root,
                    false => Arc::new(
                        root.lookup(&components).cloned().ok_or_else(|| not_found(&path, "vanished during import"))?,
                    ),
                };
                let digest = node.nar_digest().map_err(io::Error::other)?;
                (StoreObjectSource::Tree(node), digest)
            }
            Resolved::CorePkgsFile(text) => {
                let node = VirtualNode::text(text.as_bytes().to_vec());
                let digest = node.nar_digest().map_err(io::Error::other)?;
                (StoreObjectSource::Tree(Arc::new(node)), digest)
            }
            Resolved::CorePkgsDir => {
                return Err(io::Error::new(io::ErrorKind::Unsupported, "cannot import the corepkgs directory"));
            }
        };
        let store_path = nar_store_path(&name, digest.sha256)?;
        self.register(&store_path, source, BTreeSet::new(), VirtualSourceKind::PathImport);
        self.imports.borrow_mut().insert(key, store_path.clone());
        Ok(store_path)
    }

    /// Registers an in-memory tree produced by a filtered import (NAR-hashed).
    pub fn add_tree(&self, name: &str, node: VirtualNode) -> io::Result<StorePath> {
        let store_path = nar_store_path(name, node.nar_digest().map_err(io::Error::other)?.sha256)?;
        self.register(
            &store_path,
            StoreObjectSource::Tree(Arc::new(node)),
            BTreeSet::new(),
            VirtualSourceKind::PathImport,
        );
        Ok(store_path)
    }

    /// Registers a flat-hashed regular file (`builtins.path { recursive = false; }`).
    pub fn add_flat_file(&self, name: &str, node: VirtualNode) -> io::Result<StorePath> {
        let (digest, stored) = match node {
            VirtualNode::Regular { contents, .. } => (sha256_of(&contents), VirtualNode::text(contents)),
            VirtualNode::HostFile { path, .. } => (sha256_file(&path)?, VirtualNode::HostFile {
                path,
                executable: false,
            }),
            VirtualNode::Symlink { .. } | VirtualNode::Directory(_) => {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "flat ingestion requires a regular file"));
            }
        };
        let store_path = ca_store_path(name, &CAHash::Flat(NixHash::Sha256(digest)))?;
        self.register(
            &store_path,
            StoreObjectSource::Tree(Arc::new(stored)),
            BTreeSet::new(),
            VirtualSourceKind::PathImport,
        );
        Ok(store_path)
    }

    /// Registers a `builtins.toFile` text file.
    pub fn add_text(&self, name: &str, contents: &[u8], references: BTreeSet<String>) -> io::Result<StorePath> {
        let store_path =
            nix_derivation::store_path::build_text_path(name, contents, references.iter().map(String::as_str))
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, format!("toFile {name:?}: {error}")))?;
        let node = VirtualNode::text(contents.to_vec());
        self.register(&store_path, StoreObjectSource::Tree(Arc::new(node)), references, VirtualSourceKind::TextFile);
        Ok(store_path)
    }

    /// Lists a directory as `(name, type)` pairs.
    pub(crate) fn list_dir(&self, path: &Path) -> io::Result<Vec<(Vec<u8>, FileType)>> {
        match self.resolve(path, FinalSymlink::Follow)? {
            Resolved::Host(host) => fs::read_dir(&host)?
                .map(|entry| {
                    let entry = entry?;
                    Ok((entry.file_name().into_encoded_bytes(), FileType::from(entry.file_type()?)))
                })
                .collect(),
            Resolved::Tree { root, components } => match root.lookup(&components) {
                Some(VirtualNode::Directory(children)) => {
                    Ok(children.iter().map(|(name, child)| (name.clone(), snix_file_type(child))).collect())
                }
                Some(_) => {
                    Err(io::Error::new(io::ErrorKind::NotADirectory, format!("{}: not a directory", path.display())))
                }
                None => Err(not_found(path, "no such directory")),
            },
            Resolved::CorePkgsDir => Ok(vec![(FETCHURL_FILE.as_bytes().to_vec(), FileType::Regular)]),
            Resolved::CorePkgsFile(_) => {
                Err(io::Error::new(io::ErrorKind::NotADirectory, format!("{}: not a directory", path.display())))
            }
        }
    }

    /// The type of `path` without following a final symlink.
    pub(crate) fn type_of(&self, path: &Path) -> io::Result<FileType> {
        match self.resolve(path, FinalSymlink::NoFollow)? {
            Resolved::Host(host) => {
                if self.verified_host_dirs.borrow().contains(&host) {
                    return Ok(FileType::Directory);
                }
                Ok(FileType::from(host.symlink_metadata()?.file_type()))
            }
            Resolved::Tree { root, components } => {
                root.lookup(&components).map(snix_file_type).ok_or_else(|| not_found(path, "no such file"))
            }
            Resolved::CorePkgsDir => Ok(FileType::Directory),
            Resolved::CorePkgsFile(_) => Ok(FileType::Regular),
        }
    }

    /// Opens a streaming reader over a file's contents without buffering
    /// host-backed files into memory.
    pub(crate) fn open_reader(&self, path: &Path) -> io::Result<Box<dyn io::Read>> {
        match self.resolve(path, FinalSymlink::Follow)? {
            Resolved::Host(host) => {
                let file = fs::File::open(&host)?;
                if file.metadata()?.is_dir() {
                    return Err(io::Error::new(io::ErrorKind::IsADirectory, format!("{}: not a file", path.display())));
                }
                Ok(Box::new(file))
            }
            Resolved::Tree { root, components } => match root.lookup(&components) {
                Some(VirtualNode::Regular { contents, .. }) => Ok(Box::new(io::Cursor::new(contents.clone()))),
                Some(VirtualNode::HostFile { path: host, .. }) => {
                    if !fs::symlink_metadata(host)?.is_file() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!("{}: backing host path is not a regular file", path.display()),
                        ));
                    }
                    let file = fs::File::open(host)?;
                    if !file.metadata()?.is_file() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!("{}: backing host path is not a regular file", path.display()),
                        ));
                    }
                    Ok(Box::new(file))
                }
                Some(_) => Err(io::Error::new(io::ErrorKind::IsADirectory, format!("{}: not a file", path.display()))),
                None => Err(not_found(path, "no such file")),
            },
            Resolved::CorePkgsFile(text) => Ok(Box::new(io::Cursor::new(text.as_bytes()))),
            Resolved::CorePkgsDir => Err(io::Error::new(io::ErrorKind::IsADirectory, "corepkgs is a directory")),
        }
    }

    /// Reads one entry (file, symlink, or whole directory) as a virtual tree,
    /// keeping host files lazy rather than buffering their bytes into RAM.
    pub(crate) fn read_node_with_mode(&self, path: &Path, final_symlink: FinalSymlink) -> io::Result<VirtualNode> {
        match self.resolve(path, final_symlink)? {
            Resolved::Host(host) => VirtualNode::from_host_path_lazy(&host).map_err(io::Error::other),
            Resolved::Tree { root, components } => {
                root.lookup(&components).cloned().ok_or_else(|| not_found(path, "no such file"))
            }
            Resolved::CorePkgsFile(text) => Ok(VirtualNode::text(text.as_bytes().to_vec())),
            Resolved::CorePkgsDir => Err(io::Error::new(io::ErrorKind::Unsupported, "cannot read corepkgs as a tree")),
        }
    }

    pub(crate) fn exists(&self, path: &Path) -> io::Result<bool> {
        match self.resolve(path, FinalSymlink::Follow) {
            Ok(Resolved::Host(host)) => {
                Ok(self.verified_host_dirs.borrow().contains(&host) || host.symlink_metadata().is_ok())
            }
            Ok(Resolved::Tree { root, components }) => Ok(root.lookup(&components).is_some()),
            Ok(Resolved::CorePkgsDir | Resolved::CorePkgsFile(_)) => Ok(true),
            Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => Ok(false),
            // Nix's pure mode reports forbidden paths as absent to `pathExists`.
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => Ok(false),
            Err(error) => Err(error),
        }
    }
}

fn join_components(root: &Path, components: &[Vec<u8>]) -> PathBuf {
    components.iter().fold(root.to_path_buf(), |acc, component| acc.join(path_from_bytes(component)))
}

fn virtual_path(base: &str, components: &[Vec<u8>]) -> PathBuf {
    join_components(&Path::new(STORE_DIR).join(base), components)
}

fn confined_symlink_destination(
    base: &str,
    parent: Option<&[Vec<u8>]>,
    target: &Path,
    rest: &[Vec<u8>],
) -> io::Result<PathBuf> {
    if target.is_absolute() {
        let normalized_target = normalize(target);
        if split_store_path(&normalized_target).is_none() {
            return Err(permission_denied(format!("symlink target '{}' escapes the Nix store", target.display())));
        }
        let next = normalize(&join_components(&normalized_target, rest));
        if split_store_path(&next).is_none() {
            return Err(permission_denied(format!("symlink target '{}' escapes the Nix store", target.display())));
        }
        return Ok(next);
    }
    let Some(parent_components) = parent else {
        return Err(permission_denied(format!(
            "relative symlink target '{}' escapes store object '{base}'",
            target.display()
        )));
    };
    let mut resolved: Vec<Vec<u8>> = parent_components.to_vec();
    for component in target.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(name) => resolved.push(name.as_encoded_bytes().to_vec()),
            Component::ParentDir => {
                if resolved.pop().is_none() {
                    return Err(permission_denied(format!(
                        "symlink target '{}' escapes store object '{base}'",
                        target.display()
                    )));
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(permission_denied(format!(
                    "symlink target '{}' escapes store object '{base}'",
                    target.display()
                )));
            }
        }
    }
    resolved.extend(rest.iter().cloned());
    Ok(virtual_path(base, &resolved))
}

fn default_store_name(path: &Path) -> io::Result<String> {
    path.file_name()
        .and_then(OsStr::to_str)
        .map(str::to_owned)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, format!("{}: no valid store name", path.display())))
}

/// SHA-256 of a byte slice.
pub fn sha256_of(bytes: &[u8]) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(bytes).into()
}

/// Streaming SHA-256 of a host regular file without buffering it in RAM.
fn sha256_file(path: &Path) -> io::Result<[u8; 32]> {
    use std::io::Read;

    use sha2::Digest;

    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{}: flat ingestion requires a regular file", path.display()),
        ));
    }
    let mut file = fs::File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{}: flat ingestion requires a regular file", path.display()),
        ));
    }
    let mut hasher = sha2::Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(hasher.finalize().into())
}

/// The `snix_eval::EvalIO` implementation used for flake evaluation.
#[derive(Debug)]
pub struct MantleEvalIO {
    store: Rc<VirtualStore>,
    env: EnvPolicy,
}

impl MantleEvalIO {
    /// Wraps a shared [`VirtualStore`] with the given environment policy.
    pub const fn new(store: Rc<VirtualStore>, env: EnvPolicy) -> Self {
        Self { store, env }
    }

    /// The backing store.
    pub fn store(&self) -> &Rc<VirtualStore> {
        &self.store
    }
}

impl EvalIO for MantleEvalIO {
    fn path_exists(&self, path: &Path) -> io::Result<bool> {
        self.store.exists(path)
    }

    fn open(&self, path: &Path) -> io::Result<Box<dyn io::Read>> {
        self.store.open_reader(path)
    }

    fn file_type(&self, path: &Path) -> io::Result<FileType> {
        self.store.type_of(path)
    }

    fn read_dir(&self, path: &Path) -> io::Result<Vec<(bytes::Bytes, FileType)>> {
        Ok(self
            .store
            .list_dir(path)?
            .into_iter()
            .map(|(name, kind)| (bytes::Bytes::from(name), kind))
            .collect())
    }

    fn import_path(&self, path: &Path) -> io::Result<PathBuf> {
        Ok(PathBuf::from(self.store.import_path(path, None)?.to_absolute_path()))
    }

    fn store_dir(&self) -> Option<String> {
        Some(STORE_DIR.to_owned())
    }

    fn get_env(&self, key: &OsStr) -> Option<OsString> {
        match &self.env {
            EnvPolicy::AllowDevenvPwd(pwd) if key == "PWD" => Some(pwd.clone().into_os_string()),
            EnvPolicy::Pure | EnvPolicy::AllowDevenvPwd(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store_with_tree() -> (VirtualStore, StorePath) {
        let store = VirtualStore::new(None, None);
        let mut tree = VirtualNode::empty_directory();
        tree.insert(&[b"default.nix".to_vec()], VirtualNode::text(b"42".to_vec())).expect("insert");
        tree.insert(&[b"alias".to_vec()], VirtualNode::Symlink {
            target: b"default.nix".to_vec(),
        })
        .expect("insert");
        let path = nar_store_path("source", tree.nar_digest().expect("digest").sha256).expect("path");
        store.register(&path, StoreObjectSource::Tree(Arc::new(tree)), BTreeSet::new(), VirtualSourceKind::FlakeSelf);
        (store, path)
    }

    #[test]
    fn registered_tree_is_readable_and_symlinks_resolve() {
        let (store, path) = store_with_tree();
        let io = MantleEvalIO::new(Rc::new(store), EnvPolicy::Pure);
        let root = PathBuf::from(path.to_absolute_path());
        assert!(io.path_exists(&root.join("default.nix")).expect("exists"));
        let mut text = String::new();
        io.open(&root.join("alias")).expect("open").read_to_string(&mut text).expect("read");
        assert_eq!(text, "42");
        assert!(matches!(io.file_type(&root.join("alias")).expect("type"), FileType::Symlink));
        assert!(!io.path_exists(&root.join("missing")).expect("exists"));
    }

    #[test]
    fn paths_outside_the_store_are_refused_but_absent_for_path_exists() {
        let io = MantleEvalIO::new(Rc::new(VirtualStore::new(None, None)), EnvPolicy::Pure);
        assert!(!io.path_exists(Path::new("/etc/passwd")).expect("pathExists is total"));
        assert!(io.open(Path::new("/etc/passwd")).is_err());
    }

    #[test]
    fn corepkgs_fetchurl_is_embedded() {
        let io = MantleEvalIO::new(Rc::new(VirtualStore::new(None, None)), EnvPolicy::Pure);
        assert!(io.path_exists(Path::new("/__corepkgs__/fetchurl.nix")).expect("exists"));
    }

    #[test]
    fn env_is_pure_unless_devenv_pwd_is_allowed() {
        let pure = MantleEvalIO::new(Rc::new(VirtualStore::new(None, None)), EnvPolicy::Pure);
        assert_eq!(pure.get_env(OsStr::new("HOME")), None);
        assert_eq!(pure.get_env(OsStr::new("PWD")), None);
        let devenv = MantleEvalIO::new(
            Rc::new(VirtualStore::new(None, None)),
            EnvPolicy::AllowDevenvPwd(PathBuf::from("/work/project")),
        );
        assert_eq!(devenv.get_env(OsStr::new("PWD")), Some(OsString::from("/work/project")));
        assert_eq!(devenv.get_env(OsStr::new("HOME")), None);
    }

    #[test]
    fn importing_a_tree_file_uses_nix_double_hash_naming() {
        let (store, path) = store_with_tree();
        let file = PathBuf::from(path.to_absolute_path()).join("default.nix");
        let imported = store.import_path(&file, None).expect("import");
        assert_eq!(imported.name(), "default.nix");
        let expected = nar_store_path("default.nix", nar::hash_regular(b"42", false).1).expect("path");
        assert_eq!(imported, expected);
        let whole = store.import_path(Path::new(&path.to_absolute_path()), None).expect("import root");
        assert_eq!(whole.name(), path.to_basename());
    }

    use std::io::Read;
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;

    static SCRATCH_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn fresh_scratch_dir(label: &str) -> PathBuf {
        let seq = SCRATCH_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("mantle-eval-io-{label}-{}-{seq}", std::process::id()));
        if dir.symlink_metadata().is_ok() {
            let _ = fs::remove_dir_all(&dir);
        }
        fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    fn assert_escape_fails_closed(io: &MantleEvalIO, path: &Path) {
        let open_err = io.open(path).err().expect("open must fail closed");
        assert_eq!(open_err.kind(), io::ErrorKind::PermissionDenied, "open {}", path.display());
        let dir_err = io.read_dir(path).expect_err("read_dir must fail closed");
        assert_eq!(dir_err.kind(), io::ErrorKind::PermissionDenied, "read_dir {}", path.display());
        let type_err = io.file_type(path).expect_err("file_type must fail closed");
        assert_eq!(type_err.kind(), io::ErrorKind::PermissionDenied, "file_type {}", path.display());
        assert!(!io.path_exists(path).expect("path_exists is total"), "path_exists {}", path.display());
    }

    #[test]
    fn host_symlinks_escaping_store_object_fail_closed() {
        let scratch = fresh_scratch_dir("host-escape");
        fs::write(scratch.join("outside.txt"), b"secret").expect("write outside");

        let mut tree = VirtualNode::empty_directory();
        tree.insert(&[b"default.nix".to_vec()], VirtualNode::text(b"ok".to_vec()))
            .expect("insert default.nix");
        tree.insert(&[b"sub".to_vec(), b"inside".to_vec()], VirtualNode::Symlink {
            target: b"../default.nix".to_vec(),
        })
        .expect("insert inside");
        tree.insert(&[b"leak".to_vec()], VirtualNode::Symlink {
            target: b"/etc/passwd".to_vec(),
        })
        .expect("insert leak");
        tree.insert(&[b"leak_dir".to_vec()], VirtualNode::Symlink {
            target: b"/etc".to_vec(),
        })
        .expect("insert leak_dir");
        tree.insert(&[b"escape".to_vec()], VirtualNode::Symlink {
            target: b"../../../../etc/passwd".to_vec(),
        })
        .expect("insert escape");
        tree.insert(&[b"sub".to_vec(), b"escape_one".to_vec()], VirtualNode::Symlink {
            target: b"../../outside.txt".to_vec(),
        })
        .expect("insert escape_one");
        tree.insert(&[b"chain".to_vec()], VirtualNode::Symlink {
            target: b"leak".to_vec(),
        })
        .expect("insert chain");
        tree.insert(&[b"loop_a".to_vec()], VirtualNode::Symlink {
            target: b"loop_b".to_vec(),
        })
        .expect("insert loop_a");
        tree.insert(&[b"loop_b".to_vec()], VirtualNode::Symlink {
            target: b"loop_a".to_vec(),
        })
        .expect("insert loop_b");

        let host_root = scratch.join("input");
        tree.restore_to(&host_root).expect("restore host tree");

        let digest = nar::hash_path(&host_root).expect("hash host");
        let store_path = nar_store_path("source", digest.1).expect("store path");
        let store = VirtualStore::new(None, None);
        store.register(&store_path, StoreObjectSource::Host(host_root), BTreeSet::new(), VirtualSourceKind::FlakeInput);
        let io = MantleEvalIO::new(Rc::new(store), EnvPolicy::Pure);
        let root = PathBuf::from(store_path.to_absolute_path());

        let mut ok_text = String::new();
        io.open(&root.join("sub/inside")).expect("open inside").read_to_string(&mut ok_text).expect("read");
        assert_eq!(ok_text, "ok");
        assert!(io.path_exists(&root.join("sub/inside")).expect("exists inside"));
        assert!(matches!(io.file_type(&root.join("sub/inside")).expect("type inside"), FileType::Symlink));

        for escaped in [
            root.join("leak"),
            root.join("leak_dir"),
            root.join("leak_dir/passwd"),
            root.join("escape"),
            root.join("sub/escape_one"),
            root.join("chain"),
        ] {
            assert_escape_fails_closed(&io, &escaped);
        }

        assert!(io.open(&root.join("loop_a")).is_err(), "symlink loop must fail");
        assert!(io.read_dir(&root.join("loop_a")).is_err(), "symlink loop read_dir must fail");
        assert!(io.file_type(&root.join("loop_a")).is_err(), "symlink loop file_type must fail");

        let _ = fs::remove_dir_all(&scratch);
    }

    #[test]
    fn host_and_fallback_symlinks_to_other_store_objects_route_through_virtual_store() {
        let scratch = fresh_scratch_dir("host-cross-store");
        let user_store = scratch.join("user-store");
        fs::create_dir_all(&user_store).expect("user store");

        let mut target_tree = VirtualNode::empty_directory();
        target_tree
            .insert(&[b"hello.txt".to_vec()], VirtualNode::text(b"from-virtual".to_vec()))
            .expect("insert hello");
        target_tree
            .insert(&[b"dir".to_vec(), b"item.txt".to_vec()], VirtualNode::text(b"item".to_vec()))
            .expect("insert dir item");
        let target_path =
            nar_store_path("target", target_tree.nar_digest().expect("digest").sha256).expect("target path");

        let mut host_tree = VirtualNode::empty_directory();
        host_tree
            .insert(&[b"to_file".to_vec()], VirtualNode::Symlink {
                target: format!("{}/hello.txt", target_path.to_absolute_path()).into_bytes(),
            })
            .expect("insert to_file");
        host_tree
            .insert(&[b"to_dir".to_vec()], VirtualNode::Symlink {
                target: format!("{}/dir", target_path.to_absolute_path()).into_bytes(),
            })
            .expect("insert to_dir");
        let host_root = scratch.join("host-input");
        host_tree.restore_to(&host_root).expect("restore host");
        let host_path = nar_store_path("host-input", nar::hash_path(&host_root).expect("hash").1).expect("host path");

        let mut fallback_tree = VirtualNode::empty_directory();
        fallback_tree
            .insert(&[b"to_virtual".to_vec()], VirtualNode::Symlink {
                target: format!("{}/hello.txt", target_path.to_absolute_path()).into_bytes(),
            })
            .expect("insert to_virtual");
        fallback_tree
            .insert(&[b"leak".to_vec()], VirtualNode::Symlink {
                target: b"/etc/passwd".to_vec(),
            })
            .expect("insert fallback leak");
        let fallback_path =
            nar_store_path("fallback", fallback_tree.nar_digest().expect("digest").sha256).expect("fallback path");
        fallback_tree.restore_to(&user_store.join(fallback_path.to_basename())).expect("restore fallback");

        let store = VirtualStore::new(None, Some(user_store));
        store.register(
            &target_path,
            StoreObjectSource::Tree(Arc::new(target_tree)),
            BTreeSet::new(),
            VirtualSourceKind::FlakeInput,
        );
        store.register(&host_path, StoreObjectSource::Host(host_root), BTreeSet::new(), VirtualSourceKind::FlakeInput);
        let io = MantleEvalIO::new(Rc::new(store), EnvPolicy::Pure);

        let host_vroot = PathBuf::from(host_path.to_absolute_path());
        let mut text = String::new();
        io.open(&host_vroot.join("to_file"))
            .expect("open cross-store")
            .read_to_string(&mut text)
            .expect("read");
        assert_eq!(text, "from-virtual");
        let entries = io.read_dir(&host_vroot.join("to_dir")).expect("read_dir cross-store");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0.as_ref(), b"item.txt");

        let fallback_vroot = PathBuf::from(fallback_path.to_absolute_path());
        let mut fallback_text = String::new();
        io.open(&fallback_vroot.join("to_virtual"))
            .expect("open fallback cross-store")
            .read_to_string(&mut fallback_text)
            .expect("read");
        assert_eq!(fallback_text, "from-virtual");
        assert_escape_fails_closed(&io, &fallback_vroot.join("leak"));

        let _ = fs::remove_dir_all(&scratch);
    }

    #[test]
    fn materialize_into_skips_encoding_when_destination_exists() {
        let scratch = fresh_scratch_dir("warm-skip");
        let store_root = scratch.join("store");
        fs::create_dir_all(&store_root).expect("store root");

        let store_path = nar_store_path("warm", [0x11; 32]).expect("store path");
        let destination = store_root.join(store_path.to_basename());
        fs::write(&destination, b"already-materialized").expect("seed destination");

        let entry = VirtualSourceEntry {
            store_path: store_path.to_absolute_path(),
            source: StoreObjectSource::Host(scratch.join("nonexistent-host-source")),
            references: BTreeSet::new(),
            kind: VirtualSourceKind::FlakeInput,
        };
        let returned = entry.materialize_into(&store_root).expect("warm skip must not read source");
        assert_eq!(returned, destination);
        assert_eq!(fs::read(&destination).expect("read destination"), b"already-materialized");

        let _ = fs::remove_dir_all(&scratch);
    }

    #[test]
    fn host_file_tree_streams_open_flat_import_and_materialize() {
        let scratch = fresh_scratch_dir("host-file-stream");
        let backing = scratch.join("backing.txt");
        fs::write(&backing, b"streamed-payload\n").expect("write backing");

        let mut tree = VirtualNode::empty_directory();
        tree.insert(&[b"data.txt".to_vec()], VirtualNode::from_host_path_lazy(&backing).expect("lazy"))
            .expect("insert");
        let digest = tree.nar_digest().expect("digest");
        let store_path = nar_store_path("lazy-src", digest.sha256).expect("store path");

        let store = Rc::new(VirtualStore::new(None, None));
        store.register(
            &store_path,
            StoreObjectSource::Tree(Arc::new(tree)),
            BTreeSet::new(),
            VirtualSourceKind::FlakeSelf,
        );
        let io = MantleEvalIO::new(Rc::clone(&store), EnvPolicy::Pure);
        let vfile = PathBuf::from(store_path.to_absolute_path()).join("data.txt");

        assert!(matches!(io.file_type(&vfile).expect("type"), FileType::Regular));
        let mut text = String::new();
        io.open(&vfile).expect("open host file").read_to_string(&mut text).expect("read");
        assert_eq!(text, "streamed-payload\n");

        let flat_path = store
            .add_flat_file("data.txt", store.read_node_with_mode(&vfile, FinalSymlink::NoFollow).expect("read_node"))
            .expect("flat");
        let expected_flat = ca_store_path("data.txt", &CAHash::Flat(NixHash::Sha256(sha256_of(b"streamed-payload\n"))))
            .expect("expected flat");
        assert_eq!(flat_path, expected_flat);

        let dest_store = scratch.join("dest-store");
        fs::create_dir_all(&dest_store).expect("dest store");
        let entries = store.virtual_sources();
        let self_entry = entries.get(&store_path.to_absolute_path()).expect("self entry");
        let materialized = self_entry.materialize_into(&dest_store).expect("materialize");
        assert_eq!(fs::read(materialized.join("data.txt")).expect("read materialized"), b"streamed-payload\n");

        let _ = fs::remove_dir_all(&scratch);
    }

    #[test]
    fn read_dir_handles_mixed_host_virtual_directories_and_host_files() {
        let scratch = fresh_scratch_dir("mixed-readdir");
        let host_obj_dir = scratch.join("host-obj");
        fs::create_dir_all(host_obj_dir.join("nested")).expect("host nested");
        fs::write(host_obj_dir.join("host.txt"), b"from-host").expect("host.txt");
        fs::write(host_obj_dir.join("nested/deep.txt"), b"deep").expect("deep.txt");
        let host_path = nar_store_path("host-obj", nar::hash_path(&host_obj_dir).expect("hash host").1).expect("path");

        let backing_plain = scratch.join("plain.txt");
        fs::write(&backing_plain, b"plain-host-file").expect("plain");
        let backing_exec = scratch.join("exec.sh");
        let mut exec_stub = Vec::new();
        nar::encode_regular(&mut exec_stub, b"#!/bin/sh\n", true).expect("encode exec");
        nar::restore_path(&exec_stub, &backing_exec).expect("restore exec");

        let mut vtree = VirtualNode::empty_directory();
        vtree
            .insert(&[b"in_mem.txt".to_vec()], VirtualNode::text(b"memory".to_vec()))
            .expect("insert regular");
        vtree
            .insert(&[b"host_plain.txt".to_vec()], VirtualNode::from_host_path_lazy(&backing_plain).expect("lazy"))
            .expect("insert host plain");
        vtree
            .insert(&[b"host_exec.sh".to_vec()], VirtualNode::from_host_path_lazy(&backing_exec).expect("lazy exec"))
            .expect("insert host exec");
        vtree
            .insert(&[b"sub".to_vec(), b"inner.txt".to_vec()], VirtualNode::text(b"inner".to_vec()))
            .expect("insert sub");
        vtree
            .insert(&[b"to_host_dir".to_vec()], VirtualNode::Symlink {
                target: host_path.to_absolute_path().into_bytes(),
            })
            .expect("insert link to host");
        let vpath = nar_store_path("vtree", vtree.nar_digest().expect("vtree digest").sha256).expect("vpath");

        let store = Rc::new(VirtualStore::new(None, None));
        store.register(
            &host_path,
            StoreObjectSource::Host(host_obj_dir),
            BTreeSet::new(),
            VirtualSourceKind::FlakeInput,
        );
        store.register(&vpath, StoreObjectSource::Tree(Arc::new(vtree)), BTreeSet::new(), VirtualSourceKind::FlakeSelf);
        let io = MantleEvalIO::new(Rc::clone(&store), EnvPolicy::Pure);

        let vroot = PathBuf::from(vpath.to_absolute_path());
        let listed: BTreeMap<Vec<u8>, String> = io
            .read_dir(&vroot)
            .expect("read_dir virtual")
            .into_iter()
            .map(|(k, v)| (k.to_vec(), v.to_string()))
            .collect();
        assert_eq!(listed.get(b"in_mem.txt".as_slice()).map(String::as_str), Some("regular"));
        assert_eq!(listed.get(b"host_plain.txt".as_slice()).map(String::as_str), Some("regular"));
        assert_eq!(listed.get(b"host_exec.sh".as_slice()).map(String::as_str), Some("regular"));
        assert_eq!(listed.get(b"sub".as_slice()).map(String::as_str), Some("directory"));
        assert_eq!(listed.get(b"to_host_dir".as_slice()).map(String::as_str), Some("symlink"));

        // Following cross-store symlink from virtual tree into host-backed store object.
        let host_via_link: BTreeMap<Vec<u8>, String> = io
            .read_dir(&vroot.join("to_host_dir"))
            .expect("read_dir host via virtual symlink")
            .into_iter()
            .map(|(k, v)| (k.to_vec(), v.to_string()))
            .collect();
        assert_eq!(host_via_link.get(b"host.txt".as_slice()).map(String::as_str), Some("regular"));
        assert_eq!(host_via_link.get(b"nested".as_slice()).map(String::as_str), Some("directory"));

        // Second lookup exercises `verified_host_dirs` fast path.
        let nested_via_link: BTreeMap<Vec<u8>, String> = io
            .read_dir(&vroot.join("to_host_dir/nested"))
            .expect("read_dir nested host")
            .into_iter()
            .map(|(k, v)| (k.to_vec(), v.to_string()))
            .collect();
        assert_eq!(nested_via_link.get(b"deep.txt".as_slice()).map(String::as_str), Some("regular"));

        // `read_dir` on a `VirtualNode::HostFile` must fail with NotADirectory.
        let err = io.read_dir(&vroot.join("host_plain.txt")).expect_err("HostFile is not a directory");
        assert_eq!(err.kind(), io::ErrorKind::NotADirectory);

        let _ = fs::remove_dir_all(&scratch);
    }
}
