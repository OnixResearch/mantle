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
use crate::virtual_tree::restore_atomically;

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
    /// A `builtins.fetchurl` / `fetchTarball` download.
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
    /// exists there. Returns the destination path.
    pub fn materialize_into(&self, store_root: &Path) -> io::Result<PathBuf> {
        let destination = store_root.join(self.basename());
        let archive = match &self.source {
            StoreObjectSource::Host(path) => {
                let mut archive = Vec::new();
                nar::encode_path(&mut archive, path).map_err(io::Error::other)?;
                archive
            }
            StoreObjectSource::Tree(node) => node.to_nar().map_err(io::Error::other)?,
        };
        restore_atomically(&archive, &destination)?;
        Ok(destination)
    }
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
    imports: RefCell<BTreeMap<(PathBuf, String), StorePath>>,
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
pub(crate) fn split_store_path(path: &Path) -> Option<(String, Vec<Vec<u8>>)> {
    let relative = path.strip_prefix(STORE_DIR).ok()?;
    let mut components = relative.components().filter_map(|component| match component {
        Component::Normal(name) => Some(name.as_encoded_bytes().to_vec()),
        _ => None,
    });
    let base = String::from_utf8(components.next()?).ok()?;
    Some((base, components.collect()))
}

/// Lexically normalises `.` and `..` components of an absolute path.
fn normalize(path: &Path) -> PathBuf {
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

fn snix_file_type(node: &VirtualNode) -> FileType {
    match node {
        VirtualNode::Regular { .. } => FileType::Regular,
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

    /// Resolves `path` to its backing location. Symlinks inside in-memory
    /// trees are followed for every component, and for the final one only
    /// when `follow_final` is set.
    pub(crate) fn resolve(&self, path: &Path, follow_final: bool) -> io::Result<Resolved> {
        self.resolve_hops(&normalize(path), follow_final, 0)
    }

    fn resolve_hops(&self, path: &Path, follow_final: bool, hops: usize) -> io::Result<Resolved> {
        if hops > MAX_SYMLINK_HOPS {
            return Err(io::Error::other(format!("{}: too many levels of symbolic links", path.display())));
        }
        if let Ok(rest) = path.strip_prefix(CORE_PKGS_DIR) {
            return match rest.to_str() {
                Some("") => Ok(Resolved::CorePkgsDir),
                Some(FETCHURL_FILE) => Ok(Resolved::CorePkgsFile(crate::builtins::FETCHURL_NIX)),
                _ => Err(not_found(path, "not a bundled corepkgs file")),
            };
        }
        let Some((base, components)) = split_store_path(path) else {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("access to absolute path '{}' is forbidden in pure evaluation mode", path.display()),
            ));
        };
        let registered = self.objects.borrow().get(&base).map(|entry| entry.source.clone());
        match registered {
            Some(StoreObjectSource::Host(root)) => Ok(Resolved::Host(join_components(&root, &components))),
            Some(StoreObjectSource::Tree(root)) => self.walk_tree(&base, root, components, follow_final, hops),
            None => match self.fallback_root(&base) {
                Some(root) => Ok(Resolved::Host(join_components(&root, &components))),
                None => Err(not_found(
                    path,
                    "store path is neither registered nor present locally (realising it would need \
                     import-from-derivation)",
                )),
            },
        }
    }

    fn walk_tree(
        &self,
        base: &str,
        root: Arc<VirtualNode>,
        components: Vec<Vec<u8>>,
        follow_final: bool,
        hops: usize,
    ) -> io::Result<Resolved> {
        let mut node: &VirtualNode = &root;
        for (index, component) in components.iter().enumerate() {
            match node {
                VirtualNode::Directory(children) => match children.get(component) {
                    Some(child) => node = child,
                    None => return Err(not_found(&virtual_path(base, &components), "no such file in store object")),
                },
                VirtualNode::Symlink { target } => {
                    let next = symlink_destination(base, &components[..index], target, &components[index..]);
                    return self.resolve_hops(&next, follow_final, hops + 1);
                }
                VirtualNode::Regular { .. } => {
                    return Err(io::Error::new(
                        io::ErrorKind::NotADirectory,
                        format!("{}: not a directory", virtual_path(base, &components).display()),
                    ));
                }
            }
        }
        if let (true, VirtualNode::Symlink { target }) = (follow_final, node) {
            let (parent, _) = components.split_last().map_or((&components[..], ()), |(_, parent)| (parent, ()));
            let next = symlink_destination(base, parent, target, &[]);
            return self.resolve_hops(&next, follow_final, hops + 1);
        }
        Ok(Resolved::Tree { root, components })
    }

    /// Copies `path` into the store as Nix's string coercion does: recursive
    /// NAR hashing under `name` (default: the path's basename).
    pub fn import_path(&self, path: &Path, name: Option<&str>) -> io::Result<StorePath> {
        let path = normalize(path);
        let name = match name {
            Some(name) => name.to_owned(),
            None => default_store_name(&path)?,
        };
        let key = (path.clone(), name.clone());
        if let Some(hit) = self.imports.borrow().get(&key) {
            return Ok(hit.clone());
        }
        let (source, digest) = match self.resolve(&path, false)? {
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
        let VirtualNode::Regular { contents, .. } = node else {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "flat ingestion requires a regular file"));
        };
        let store_path = ca_store_path(name, &CAHash::Flat(NixHash::Sha256(sha256_of(&contents))))?;
        let node = VirtualNode::text(contents);
        self.register(
            &store_path,
            StoreObjectSource::Tree(Arc::new(node)),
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
        match self.resolve(path, true)? {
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
        match self.resolve(path, false)? {
            Resolved::Host(host) => Ok(FileType::from(host.symlink_metadata()?.file_type())),
            Resolved::Tree { root, components } => {
                root.lookup(&components).map(snix_file_type).ok_or_else(|| not_found(path, "no such file"))
            }
            Resolved::CorePkgsDir => Ok(FileType::Directory),
            Resolved::CorePkgsFile(_) => Ok(FileType::Regular),
        }
    }

    /// Reads a file's contents.
    pub(crate) fn read_bytes(&self, path: &Path) -> io::Result<Vec<u8>> {
        match self.resolve(path, true)? {
            Resolved::Host(host) => fs::read(host),
            Resolved::Tree { root, components } => match root.lookup(&components) {
                Some(VirtualNode::Regular { contents, .. }) => Ok(contents.clone()),
                Some(_) => Err(io::Error::new(io::ErrorKind::IsADirectory, format!("{}: not a file", path.display()))),
                None => Err(not_found(path, "no such file")),
            },
            Resolved::CorePkgsFile(text) => Ok(text.as_bytes().to_vec()),
            Resolved::CorePkgsDir => Err(io::Error::new(io::ErrorKind::IsADirectory, "corepkgs is a directory")),
        }
    }

    /// Reads one entry (file, symlink, or whole directory) as an owned tree.
    pub(crate) fn read_node(&self, path: &Path) -> io::Result<VirtualNode> {
        match self.resolve(path, false)? {
            Resolved::Host(host) => VirtualNode::from_host_path(&host).map_err(io::Error::other),
            Resolved::Tree { root, components } => {
                root.lookup(&components).cloned().ok_or_else(|| not_found(path, "no such file"))
            }
            Resolved::CorePkgsFile(text) => Ok(VirtualNode::text(text.as_bytes().to_vec())),
            Resolved::CorePkgsDir => Err(io::Error::new(io::ErrorKind::Unsupported, "cannot read corepkgs as a tree")),
        }
    }

    fn exists(&self, path: &Path) -> io::Result<bool> {
        match self.resolve(path, true) {
            Ok(Resolved::Host(host)) => Ok(host.exists()),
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

fn symlink_destination(base: &str, parent: &[Vec<u8>], target: &[u8], rest: &[Vec<u8>]) -> PathBuf {
    let target = path_from_bytes(target);
    let start = match target.is_absolute() {
        true => target,
        false => virtual_path(base, parent).join(target),
    };
    normalize(&join_components(&start, rest))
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
        Ok(Box::new(io::Cursor::new(self.store.read_bytes(path)?)))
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
}
