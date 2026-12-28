//! Flake evaluation driver: `self` capture, lock wiring, and the embedded
//! `call-flake.nix`.
//!
//! The flake is evaluated from its virtual store path
//! `/nix/store/<selfhash>-source` (git-tracked files plus their working-tree
//! contents, or the whole directory outside git), so `./.`, `self.outPath`,
//! and `baseNameOf ./.` behave exactly as in Nix. Locked inputs are
//! materialized lazily, only when the evaluation forces them, through
//! [`crate::input_store::InputStore`].

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;
use std::sync::Arc;

use bstr::ByteSlice;
use nix_archive::nar;
use nix_derivation::NixHash;
use snix_eval::EvalIO;
use snix_eval::Evaluation;
use snix_eval::NixAttrs;
use snix_eval::NixContextElement;
use snix_eval::NixList;
use snix_eval::NixString;
use snix_eval::Value;

use crate::builtins::DERIVATION_NIX;
use crate::builtins::EvalState;
use crate::builtins::FlakeInputs;
use crate::builtins::last_modified_date;
use crate::builtins::mantle_builtins;
use crate::eval_io::CORE_PKGS_NIX_PATH;
use crate::eval_io::EnvPolicy;
use crate::eval_io::MantleEvalIO;
use crate::eval_io::StoreObjectSource;
use crate::eval_io::VirtualSourceEntry;
use crate::eval_io::VirtualSourceKind;
use crate::eval_io::VirtualStore;
use crate::eval_io::nar_store_path;
use crate::flake_lock::FlakeLock;
use crate::flake_lock::FlakeLockError;
use crate::flake_lock::OriginalRef;
use crate::input_store::HttpLimits;
use crate::input_store::InputStore;
use crate::input_store::InputStoreConfig;
use crate::input_store::InputStoreError;
use crate::input_store::NetworkPolicy;
use crate::virtual_tree::NarDigest;
use crate::virtual_tree::VirtualNode;

/// Nix's `call-flake.nix` (LGPL-2.1-or-later, after Nix 2.18), adapted to
/// fetch inputs through `builtins.__mantleFetchNode` so relative `path`
/// inputs and `parent` chains resolve exactly as the lock records them.
pub const CALL_FLAKE_NIX: &str = r#"
lockFileStr: rootSrc: rootSubdir:

let

  lockFile = builtins.fromJSON lockFileStr;

  allNodes = builtins.mapAttrs (
    key: node:
    let

      sourceInfo = if key == lockFile.root then rootSrc else builtins.__mantleFetchNode key;

      subdir = if key == lockFile.root then rootSubdir else node.locked.dir or "";

      outPath = sourceInfo.outPath + ((if subdir == "" then "" else "/") + subdir);

      flake = import (outPath + "/flake.nix");

      inputs = builtins.mapAttrs (inputName: inputSpec: allNodes.${resolveInput inputSpec}) (node.inputs or { });

      resolveInput =
        inputSpec: if builtins.isList inputSpec then getInputByPath lockFile.root inputSpec else inputSpec;

      getInputByPath =
        nodeName: path:
        if path == [ ] then
          nodeName
        else
          getInputByPath (resolveInput lockFile.nodes.${nodeName}.inputs.${builtins.head path}) (builtins.tail path);

      outputs = flake.outputs (inputs // { self = result; });

      result =
        outputs
        // sourceInfo
        // {
          inherit outPath;
          inherit inputs;
          inherit outputs;
          inherit sourceInfo;
          _type = "flake";
        };

    in
    if node.flake or true then
      assert builtins.isFunction flake.outputs;
      result
    else
      sourceInfo
  ) lockFile.nodes;

in
allNodes.${lockFile.root}
"#;

const EMPTY_LOCK: &str = r#"{"nodes":{"root":{}},"root":"root","version":7}"#;
const EVAL_STACK_BYTES: usize = 512 * 1024 * 1024;
const LOCAL_STORE: &str = "/nix/store";

/// Failures of [`eval_flake_devshell_drvs`], [`eval_shell_nix_drvs`], and
/// [`eval_flake_attr`].
#[derive(Debug, thiserror::Error)]
pub enum NixEvalError {
    /// The project directory has no `flake.nix`.
    #[error("{0}: no flake.nix found")]
    MissingFlake(PathBuf),
    /// The project directory has no `shell.nix`.
    #[error("{0}: no shell.nix found")]
    MissingShellNix(PathBuf),
    /// Filesystem failure.
    #[error("{context}: {source}")]
    Io {
        /// What was being done.
        context: String,
        /// Underlying error.
        #[source]
        source: io::Error,
    },
    /// `flake.lock` is malformed or unsupported.
    #[error(transparent)]
    Lock(#[from] FlakeLockError),
    /// Input store setup failed.
    #[error(transparent)]
    InputStore(#[from] InputStoreError),
    /// A `git` query for the flake's own source failed.
    #[error("git {command}: {message}")]
    Git {
        /// The git subcommand.
        command: String,
        /// stderr or spawn error.
        message: String,
    },
    /// The Nix evaluation reported errors.
    #[error("evaluation failed:\n{0}")]
    Evaluation(String),
    /// The evaluation produced a value of the wrong type.
    #[error("evaluation returned a {0}, expected a string")]
    UnexpectedValue(&'static str),
    /// The evaluator thread panicked or could not be spawned.
    #[error("evaluator thread failed: {0}")]
    Thread(String),
}

fn io_context(context: impl Into<String>) -> impl FnOnce(io::Error) -> NixEvalError {
    let context = context.into();
    move |source| NixEvalError::Io { context, source }
}

/// Knobs for one flake evaluation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvalOptions {
    /// Root of Mantle's evaluation caches (flake inputs, downloads).
    pub cache_root: PathBuf,
    /// Whether inputs and downloads may use the network.
    pub network: NetworkPolicy,
    /// Environment visible to `builtins.getEnv`. With [`EnvPolicy::Pure`],
    /// `PWD` is still exposed automatically when the lock has a devenv input.
    pub env_policy: EnvPolicy,
    /// Mantle's unprivileged user store, consulted after `/nix/store`.
    pub user_store_dir: Option<PathBuf>,
}

impl Default for EvalOptions {
    fn default() -> Self {
        Self {
            cache_root: default_cache_root(),
            network: NetworkPolicy::Online(HttpLimits::default()),
            env_policy: EnvPolicy::Pure,
            user_store_dir: None,
        }
    }
}

/// `$XDG_CACHE_HOME/mantle/nix-eval`, else `~/.cache/mantle/nix-eval`.
pub fn default_cache_root() -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|value| !value.is_empty())
                .map(|home| PathBuf::from(home).join(".cache"))
        })
        .unwrap_or_else(std::env::temp_dir);
    base.join("mantle").join("nix-eval")
}

/// Result of evaluating a flake devShell to its `.drv`.
#[derive(Clone, Debug)]
pub struct EvaluatedFlakeDevShell {
    /// `/nix/store/<hash>-<name>.drv` of the devShell.
    pub root_drv_path: String,
    /// `.drv` basename → ATerm bytes, for the root and every transitive input
    /// derivation.
    pub drv_aterms: BTreeMap<String, Vec<u8>>,
    /// Absolute store path → glue-created object that is not in `/nix/store`.
    pub virtual_sources: BTreeMap<String, VirtualSourceEntry>,
    /// The project's `flake.lock`, when present.
    pub flake_lock_bytes: Option<Vec<u8>>,
    /// Store paths of the flake inputs the evaluation forced.
    pub input_store_paths: BTreeSet<String>,
    /// Evaluator warnings and glue notes.
    pub warnings: Vec<String>,
}

/// Result of evaluating an arbitrary flake output attribute.
#[derive(Clone, Debug)]
pub struct EvaluatedFlakeAttr {
    /// `builtins.toJSON` of the attribute (derivations render as out paths).
    pub value_json: String,
    /// Every derivation instantiated by the evaluation, by `.drv` basename.
    pub instantiated_drvs: BTreeMap<String, Vec<u8>>,
    /// Glue-created objects that are not in `/nix/store`.
    pub glue_sources: BTreeMap<String, VirtualSourceEntry>,
    /// Evaluator warnings and glue notes.
    pub notes: Vec<String>,
}

impl EvaluatedFlakeDevShell {
    /// Writes every glue-created object into `store_root` (for example the
    /// Mantle user store), skipping ones already present.
    pub fn materialize_sources_into(&self, store_root: &Path) -> io::Result<Vec<PathBuf>> {
        self.virtual_sources.values().map(|entry| entry.materialize_into(store_root)).collect()
    }

    /// Writes every `.drv` as `<dir>/<basename>`.
    pub fn write_drv_dump(&self, dir: &Path) -> io::Result<()> {
        fs::create_dir_all(dir)?;
        self.drv_aterms.iter().try_for_each(|(basename, aterm)| fs::write(dir.join(basename), aterm))
    }
}

/// The flake's own source as Nix would copy it into the store.
struct SelfSource {
    object: StoreObjectSource,
    digest: NarDigest,
    subdir: String,
    git: Option<GitState>,
}

struct GitState {
    rev: Option<String>,
    last_modified: Option<u64>,
    rev_count: Option<u64>,
    dirty: bool,
}

fn run_git(repo: &Path, args: &[&str]) -> Result<Vec<u8>, NixEvalError> {
    let output = Command::new("git").arg("-C").arg(repo).args(args).output().map_err(|error| NixEvalError::Git {
        command: args.join(" "),
        message: error.to_string(),
    })?;
    if !output.status.success() {
        return Err(NixEvalError::Git {
            command: args.join(" "),
            message: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }
    Ok(output.stdout)
}

fn git_scalar(repo: &Path, args: &[&str]) -> Option<String> {
    run_git(repo, args)
        .ok()
        .map(|out| String::from_utf8_lossy(&out).trim().to_owned())
        .filter(|text| !text.is_empty())
}

fn find_git_root(dir: &Path) -> Option<PathBuf> {
    dir.ancestors().find(|candidate| candidate.join(".git").exists()).map(Path::to_path_buf)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorktreeMode {
    Regular,
    Executable,
    Symlink,
    Submodule,
    Deleted,
    Fallback,
}

impl WorktreeMode {
    fn from_git_mode(mode: &[u8]) -> Self {
        match mode {
            b"100644" => Self::Regular,
            b"100755" => Self::Executable,
            b"120000" => Self::Symlink,
            b"160000" => Self::Submodule,
            b"000000" => Self::Deleted,
            _ => Self::Fallback,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GitListingScope {
    TrackedOnly,
    IncludeUntracked,
}

fn parse_diff_files_modes(raw: &[u8]) -> BTreeMap<&[u8], WorktreeMode> {
    let mut overrides = BTreeMap::new();
    let mut fields = raw.split(|byte| *byte == 0);
    while let Some(header) = fields.next() {
        if header.is_empty() {
            continue;
        }
        let Some(path) = fields.next() else {
            break;
        };
        let header = header.strip_prefix(b":").unwrap_or(header);
        let mut parts = header.split(|byte| *byte == b' ');
        let _src_mode = parts.next();
        let Some(dst_mode) = parts.next() else {
            continue;
        };
        let _src_oid = parts.next();
        let _dst_oid = parts.next();
        let status = parts.next().unwrap_or_default();
        let mode = if status == b"U" {
            WorktreeMode::Fallback
        } else {
            WorktreeMode::from_git_mode(dst_mode)
        };
        overrides.insert(path, mode);
    }
    overrides
}

fn parse_ls_files_staged_entry(entry: &[u8]) -> Option<(&[u8], &[u8], &[u8])> {
    let tab = entry.iter().position(|byte| *byte == b'\t')?;
    let meta = entry.get(..tab)?;
    let relative = entry.get(tab + 1..)?;
    if relative.is_empty() {
        return None;
    }
    let mut parts = meta.split(|byte| *byte == b' ');
    let mode = parts.next()?;
    let _oid = parts.next()?;
    let stage = parts.next()?;
    Some((mode, stage, relative))
}

fn virtual_node_for_tracked_path(host: &Path, mode: WorktreeMode) -> Result<Option<VirtualNode>, NixEvalError> {
    if matches!(mode, WorktreeMode::Deleted | WorktreeMode::Submodule) {
        return Ok(None);
    }
    let Ok(metadata) = host.symlink_metadata() else {
        return Ok(None); // deleted in the working tree
    };
    if metadata.is_dir() {
        return Ok(None); // submodule or directory replacing a tracked file
    }
    if metadata.file_type().is_symlink() {
        let target = fs::read_link(host).map_err(io_context(format!("reading symlink {}", host.display())))?;
        return Ok(Some(VirtualNode::Symlink {
            target: target.into_os_string().into_encoded_bytes(),
        }));
    }
    if !metadata.is_file() {
        return Ok(None); // special file (Unix domain socket, FIFO, or device node)
    }
    if matches!(mode, WorktreeMode::Regular | WorktreeMode::Executable) {
        return Ok(Some(VirtualNode::HostFile {
            path: host.to_path_buf(),
            executable: matches!(mode, WorktreeMode::Executable),
        }));
    }
    let node = VirtualNode::from_host_path_lazy(host).map_err(|error| NixEvalError::Io {
        context: format!("reading {}", host.display()),
        source: io::Error::other(error),
    })?;
    Ok(Some(node))
}

fn split_git_relative_path(relative: &[u8]) -> Option<Vec<Vec<u8>>> {
    let mut components = Vec::new();
    for part in relative.split(|byte| *byte == b'/') {
        if part.is_empty() || part == b"." || part == b".." {
            return None;
        }
        components.push(part.to_vec());
    }
    (!components.is_empty()).then_some(components)
}

fn normal_relative_components(rel: &Path) -> Option<Vec<Vec<u8>>> {
    let mut components = Vec::new();
    for component in rel.components() {
        match component {
            std::path::Component::Normal(part) => components.push(part.as_encoded_bytes().to_vec()),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir | std::path::Component::RootDir | std::path::Component::Prefix(_) => {
                return None;
            }
        }
    }
    (!components.is_empty()).then_some(components)
}

/// Checks via `symlink_metadata` that every intermediate ancestor component
/// from `repo` down to the parent of `components` is a real directory
/// (`!is_symlink() && is_dir()`), preventing an intermediate worktree symlink
/// from capturing external host files as `VirtualNode::HostFile`.
fn ancestors_are_real_dirs(repo: &Path, components: &[Vec<u8>], cache: &mut BTreeMap<PathBuf, bool>) -> bool {
    let Some((_, parents)) = components.split_last() else {
        return true;
    };
    let mut cursor = repo.to_path_buf();
    for component in parents {
        cursor.push(component.to_str_lossy().as_ref());
        let is_real_dir = match cache.get(&cursor) {
            Some(&ok) => ok,
            None => {
                let ok =
                    fs::symlink_metadata(&cursor).is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_dir());
                cache.insert(cursor.clone(), ok);
                ok
            }
        };
        if !is_real_dir {
            return false;
        }
    }
    true
}

/// Returns `true` when any strict ancestor of `components` in `tree` is
/// already a non-directory leaf (for example, an unmerged symlink-vs-directory
/// D/F conflict).
fn has_non_dir_ancestor(tree: &VirtualNode, components: &[Vec<u8>]) -> bool {
    let Some((_, parents)) = components.split_last() else {
        return false;
    };
    let mut current = tree;
    for component in parents {
        match current {
            VirtualNode::Directory(children) => match children.get(component) {
                Some(child) => current = child,
                None => return false,
            },
            VirtualNode::Regular { .. } | VirtualNode::HostFile { .. } | VirtualNode::Symlink { .. } => {
                return true;
            }
        }
    }
    !matches!(current, VirtualNode::Directory(_))
}

fn insert_relative_node(
    tree: &mut VirtualNode,
    components: &[Vec<u8>],
    host: &Path,
    node: VirtualNode,
) -> Result<(), NixEvalError> {
    if has_non_dir_ancestor(tree, components) || matches!(tree.lookup(components), Some(VirtualNode::Directory(_))) {
        return Ok(());
    }
    tree.insert(components, node).map_err(io_context(format!("adding {}", host.display())))
}

impl SelfSource {
    fn capture(flake_dir: &Path) -> Result<Self, NixEvalError> {
        match find_git_root(flake_dir) {
            Some(repo) => Self::from_git_listing(&repo, flake_dir, GitListingScope::TrackedOnly, None),
            None => Self::from_host_dir(flake_dir),
        }
    }

    fn capture_shell_project(project_dir: &Path) -> Result<Self, NixEvalError> {
        match find_git_root(project_dir) {
            Some(repo) => {
                Self::from_git_listing(&repo, project_dir, GitListingScope::IncludeUntracked, Some("shell.nix"))
            }
            None => Self::from_host_dir(project_dir),
        }
    }

    fn from_host_dir(dir: &Path) -> Result<Self, NixEvalError> {
        let digest = nar::hash_path(dir).map_err(|error| NixEvalError::Io {
            context: format!("hashing {}", dir.display()),
            source: io::Error::other(error),
        })?;
        Ok(Self {
            object: StoreObjectSource::Host(dir.to_path_buf()),
            digest: NarDigest::from(digest),
            subdir: String::new(),
            git: None,
        })
    }

    fn from_git_listing(
        repo: &Path,
        project_dir: &Path,
        scope: GitListingScope,
        ensure_file: Option<&str>,
    ) -> Result<Self, NixEvalError> {
        let staged = run_git(repo, &["ls-files", "-s", "-z", "--cached"])?;
        let diff_raw = run_git(repo, &["-c", "core.fileMode=true", "diff-files", "--raw", "-z", "--no-renames"])?;
        let worktree_modes = parse_diff_files_modes(&diff_raw);
        let mut tree = VirtualNode::empty_directory();
        let mut seen_unmerged: BTreeSet<&[u8]> = BTreeSet::new();
        let mut real_dir_cache: BTreeMap<PathBuf, bool> = BTreeMap::new();
        for entry in staged.split(|byte| *byte == 0).filter(|entry| !entry.is_empty()) {
            let Some((raw_mode, stage, relative)) = parse_ls_files_staged_entry(entry) else {
                continue;
            };
            let mode = if stage != b"0" {
                if !seen_unmerged.insert(relative) {
                    continue;
                }
                WorktreeMode::Fallback
            } else {
                worktree_modes.get(relative).copied().unwrap_or_else(|| WorktreeMode::from_git_mode(raw_mode))
            };
            let Some(components) = split_git_relative_path(relative) else {
                continue;
            };
            if !ancestors_are_real_dirs(repo, &components, &mut real_dir_cache) {
                continue;
            }
            let host = repo.join(relative.to_str_lossy().as_ref());
            let Some(node) = virtual_node_for_tracked_path(&host, mode)? else {
                continue;
            };
            insert_relative_node(&mut tree, &components, &host, node)?;
        }
        if matches!(scope, GitListingScope::IncludeUntracked) {
            let others = run_git(repo, &["ls-files", "-z", "--others", "--exclude-standard"])?;
            for relative in others.split(|byte| *byte == 0).filter(|entry| !entry.is_empty()) {
                let Some(components) = split_git_relative_path(relative) else {
                    continue;
                };
                if !ancestors_are_real_dirs(repo, &components, &mut real_dir_cache) {
                    continue;
                }
                let host = repo.join(relative.to_str_lossy().as_ref());
                let Some(node) = virtual_node_for_tracked_path(&host, WorktreeMode::Fallback)? else {
                    continue;
                };
                insert_relative_node(&mut tree, &components, &host, node)?;
            }
        }
        if let Some(file_name) = ensure_file {
            let host = project_dir.join(file_name);
            if let Ok(rel) = host.strip_prefix(repo)
                && let Some(components) = normal_relative_components(rel)
                && ancestors_are_real_dirs(repo, &components, &mut real_dir_cache)
                && host.symlink_metadata().is_ok_and(|meta| meta.is_file() || meta.file_type().is_symlink())
                && tree.lookup(&components).is_none()
            {
                let node = VirtualNode::from_host_path_lazy(&host).map_err(|error| NixEvalError::Io {
                    context: format!("reading {}", host.display()),
                    source: io::Error::other(error),
                })?;
                insert_relative_node(&mut tree, &components, &host, node)?;
            }
        }
        let digest = tree.nar_digest().map_err(|error| NixEvalError::Io {
            context: "hashing the project source".to_owned(),
            source: io::Error::other(error),
        })?;
        let subdir = project_dir.strip_prefix(repo).map(|sub| sub.to_string_lossy().into_owned()).unwrap_or_default();
        let shallow = repo.join(".git").join("shallow").exists();
        let head_info = git_scalar(repo, &["log", "-1", "--format=%H%n%ct", "HEAD"]);
        let (rev, last_modified) = match head_info {
            Some(text) => {
                let mut lines = text.lines();
                let rev = lines.next().filter(|line| !line.is_empty()).map(str::to_owned);
                let last_modified = lines.next().and_then(|line| line.parse::<u64>().ok());
                (rev, last_modified)
            }
            None => (None, None),
        };
        let git = GitState {
            rev,
            last_modified,
            rev_count: match shallow {
                true => None,
                false => git_scalar(repo, &["rev-list", "--count", "HEAD"]).and_then(|text| text.parse().ok()),
            },
            dirty: !diff_raw.is_empty()
                || !run_git(repo, &["status", "--porcelain", "--untracked-files=no"])?.is_empty(),
        };
        Ok(Self {
            object: StoreObjectSource::Tree(Arc::new(tree)),
            digest,
            subdir,
            git: Some(git),
        })
    }

    /// The `sourceInfo` attribute set Nix gives the root flake.
    fn source_info(&self, out_path: &str) -> Value {
        let mut attrs: Vec<(&'static str, Value)> = vec![
            (
                "outPath",
                Value::from(NixString::new_context_from(
                    NixContextElement::Plain(out_path.to_owned()).into(),
                    out_path,
                )),
            ),
            ("narHash", Value::from(NixHash::Sha256(self.digest.sha256).to_sri_string())),
        ];
        if let Some(git) = &self.git {
            if let Some(seconds) = git.last_modified {
                attrs.push(("lastModified", Value::Integer(i64::try_from(seconds).unwrap_or(i64::MAX))));
                attrs.push(("lastModifiedDate", Value::from(last_modified_date(seconds))));
            }
            if let Some(count) = git.rev_count {
                attrs.push(("revCount", Value::Integer(i64::try_from(count).unwrap_or(i64::MAX))));
            }
            attrs.push(("submodules", Value::Bool(false)));
            if let Some(rev) = &git.rev {
                let short = &rev[..7.min(rev.len())];
                match git.dirty {
                    true => {
                        attrs.push(("dirtyRev", Value::from(format!("{rev}-dirty"))));
                        attrs.push(("dirtyShortRev", Value::from(format!("{short}-dirty"))));
                    }
                    false => {
                        attrs.push(("rev", Value::from(rev.as_str())));
                        attrs.push(("shortRev", Value::from(short)));
                    }
                }
            }
        }
        Value::attrs(NixAttrs::from_iter(attrs))
    }
}

/// Picks a devShell derivation from `flake` using `nix develop`'s exact
/// fallback order (`devShells.<system>.<name>` -> `devShell.<system>` for
/// `default` -> `packages.<system>.<name>` -> `defaultPackage.<system>` for
/// `default`), via the `__mantleSystem` / `__mantleSelection` builtins so no
/// user string is spliced into Nix source.
const DEVSHELL_SELECTOR: &str = r#"
let
  system = builtins.__mantleSystem;
  name = builtins.__mantleSelection;
  isDrv = value: builtins.isAttrs value && value ? drvPath;
  shells = flake.devShells.${system} or { };
  pkgs = flake.packages.${system} or { };
in
if builtins.isAttrs shells && shells ? ${name} && isDrv shells.${name} then
  shells.${name}.drvPath
else if name == "default" && flake ? devShell && builtins.isAttrs flake.devShell && flake.devShell ? ${system} && isDrv flake.devShell.${system} then
  flake.devShell.${system}.drvPath
else if builtins.isAttrs pkgs && pkgs ? ${name} && isDrv pkgs.${name} then
  pkgs.${name}.drvPath
else if name == "default" && flake ? defaultPackage && builtins.isAttrs flake.defaultPackage && flake.defaultPackage ? ${system} && isDrv flake.defaultPackage.${system} then
  flake.defaultPackage.${system}.drvPath
else
  throw "flake does not provide devShells.${system}.${name}"
"#;

/// `builtins.toJSON` of the attribute path in `__mantleSelection` (a list).
const ATTR_SELECTOR: &str = r#"
builtins.toJSON (builtins.foldl' (value: attr: value.${attr}) flake builtins.__mantleSelection)
"#;

/// Imports `builtins.__mantleShellNixPath`, calls it with `{ }` when it
/// evaluates to a function (for example `{ pkgs ? ... }: pkgs.mkShell { ... }`),
/// and forces `.drvPath`.
const SHELL_NIX_SELECTOR: &str = r#"
let
  raw = import builtins.__mantleShellNixPath;
  shell = if builtins.isFunction raw then raw { } else raw;
in
if builtins.isAttrs shell && shell ? drvPath then
  shell.drvPath
else
  throw "shell.nix did not evaluate to a derivation with drvPath"
"#;

fn devenv_input_present(lock: &FlakeLock) -> bool {
    let mentions_devenv = |original: &OriginalRef| {
        original
            .attrs
            .values()
            .any(|value| matches!(value, crate::flake_lock::AttrValue::Str(text) if text.contains("devenv")))
    };
    lock.nodes()
        .iter()
        .any(|(key, node)| key.as_str().starts_with("devenv") || node.original.as_ref().is_some_and(mentions_devenv))
}

/// What one evaluation selects from the project.
enum EvalTarget {
    /// `devShells.<system>.<name>.drvPath` (with `nix develop` fallbacks); reports the `.drv`
    /// closure.
    DevShell(String),
    /// `builtins.toJSON` of an attribute path; reports every derivation.
    Attr(Vec<String>),
    /// `(import <shell.nix>).drvPath` (calling with `{}` if a function); reports the `.drv`
    /// closure.
    ShellNix,
}

impl EvalTarget {
    fn selector(&self) -> &'static str {
        match self {
            Self::DevShell(_) => DEVSHELL_SELECTOR,
            Self::Attr(_) => ATTR_SELECTOR,
            Self::ShellNix => SHELL_NIX_SELECTOR,
        }
    }

    fn selection(&self) -> Value {
        match self {
            Self::DevShell(name) => Value::from(name.as_str()),
            Self::Attr(path) => {
                Value::List(NixList::from(path.iter().map(|part| Value::from(part.as_str())).collect::<Vec<_>>()))
            }
            Self::ShellNix => Value::Null,
        }
    }
}

/// One evaluation, run on a dedicated large-stack thread.
struct FlakeEvalJob {
    flake_dir: PathBuf,
    system: String,
    options: EvalOptions,
    target: EvalTarget,
}

/// Raw outcome of a [`FlakeEvalJob`].
struct FlakeEvalOutcome {
    value: String,
    drvs: BTreeMap<String, Vec<u8>>,
    sources: BTreeMap<String, VirtualSourceEntry>,
    lock_bytes: Option<Vec<u8>>,
    inputs: BTreeSet<String>,
    warnings: Vec<String>,
}

impl FlakeEvalOutcome {
    fn into_devshell(self) -> EvaluatedFlakeDevShell {
        EvaluatedFlakeDevShell {
            root_drv_path: self.value,
            drv_aterms: self.drvs,
            virtual_sources: self.sources,
            flake_lock_bytes: self.lock_bytes,
            input_store_paths: self.inputs,
            warnings: self.warnings,
        }
    }
}

fn read_lock_bytes(flake_dir: &Path) -> Result<Option<Vec<u8>>, NixEvalError> {
    let lock_path = flake_dir.join("flake.lock");
    match fs::read(&lock_path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io_context(format!("reading {}", lock_path.display()))(error)),
    }
}

impl FlakeEvalJob {
    fn spawn(self) -> Result<FlakeEvalOutcome, NixEvalError> {
        std::thread::Builder::new()
            .name("mantle-nix-eval".to_owned())
            .stack_size(EVAL_STACK_BYTES)
            .spawn(move || self.run())
            .map_err(|error| NixEvalError::Thread(error.to_string()))?
            .join()
            .map_err(|_| NixEvalError::Thread("the evaluator panicked".to_owned()))?
    }

    fn run(self) -> Result<FlakeEvalOutcome, NixEvalError> {
        if matches!(self.target, EvalTarget::ShellNix) {
            return self.run_shell_nix();
        }
        let mut warnings = Vec::new();
        let self_source = SelfSource::capture(&self.flake_dir)?;
        let store = Rc::new(VirtualStore::new(Some(PathBuf::from(LOCAL_STORE)), self.options.user_store_dir.clone()));
        let self_path = nar_store_path("source", self_source.digest.sha256)
            .map_err(io_context("computing the flake's store path"))?;
        store.register(&self_path, self_source.object.clone(), BTreeSet::new(), VirtualSourceKind::FlakeSelf);

        let lock_bytes = read_lock_bytes(&self.flake_dir)?;
        let lock_text = lock_bytes
            .as_deref()
            .map_or_else(|| EMPTY_LOCK.to_owned(), |bytes| String::from_utf8_lossy(bytes).into_owned());
        let lock = FlakeLock::parse(&lock_text)?;
        let env_policy = match (&self.options.env_policy, devenv_input_present(&lock)) {
            (EnvPolicy::Pure, true) => {
                warnings.push("devenv input detected: exposing PWD to builtins.getEnv".to_owned());
                EnvPolicy::AllowDevenvPwd(self.flake_dir.clone())
            }
            (policy, _) => policy.clone(),
        };

        let mut input_config = InputStoreConfig::new(self.options.cache_root.join("inputs"), &self.flake_dir);
        input_config.network = self.options.network;
        input_config.allow_absolute_path_inputs = false;
        let state = Rc::new(EvalState::new(
            Rc::clone(&store),
            self.system.clone(),
            Some(FlakeInputs::new(lock)),
            InputStore::new(input_config)?,
            self.options.cache_root.join("downloads"),
        ));
        let io: Rc<dyn EvalIO> = Rc::new(MantleEvalIO::new(Rc::clone(&store), env_policy));
        let evaluation = Evaluation::builder(io)
            .enable_import()
            .add_builtins(mantle_builtins(Rc::clone(&state)))
            .add_builtins([
                ("__mantleLockFileStr", Value::from(lock_text)),
                ("__mantleRootSourceInfo", self_source.source_info(&self_path.to_absolute_path())),
                ("__mantleRootSubdir", Value::from(self_source.subdir.as_str())),
                ("__mantleSystem", Value::from(self.system.as_str())),
                ("__mantleSelection", self.target.selection()),
            ])
            .add_src_builtin("derivation", DERIVATION_NIX)
            .nix_path(Some(CORE_PKGS_NIX_PATH.to_owned()))
            .build();
        let code = format!(
            "let\n  flake = ({CALL_FLAKE_NIX}) builtins.__mantleLockFileStr builtins.__mantleRootSourceInfo \
             builtins.__mantleRootSubdir;\nin\n{}",
            self.target.selector()
        );
        let value = extract_eval_string(evaluation.evaluate(code, None), &mut warnings)?;
        let drvs = collect_selected_drvs(&state, &self.target, &value)?;
        Ok(FlakeEvalOutcome {
            value,
            drvs,
            sources: store.virtual_sources(),
            lock_bytes,
            inputs: state.materialized_inputs(),
            warnings,
        })
    }

    fn run_shell_nix(self) -> Result<FlakeEvalOutcome, NixEvalError> {
        let mut warnings = Vec::new();
        let self_source = SelfSource::capture_shell_project(&self.flake_dir)?;
        let store = Rc::new(VirtualStore::new(Some(PathBuf::from(LOCAL_STORE)), self.options.user_store_dir.clone()));
        let self_path = nar_store_path("source", self_source.digest.sha256)
            .map_err(io_context("computing the project's store path"))?;
        store.register(&self_path, self_source.object.clone(), BTreeSet::new(), VirtualSourceKind::FlakeSelf);

        let mut shell_nix_path = PathBuf::from(self_path.to_absolute_path());
        if !self_source.subdir.is_empty() {
            shell_nix_path.push(&self_source.subdir);
        }
        shell_nix_path.push("shell.nix");

        let lock_bytes = read_lock_bytes(&self.flake_dir)?;
        let mut input_config = InputStoreConfig::new(self.options.cache_root.join("inputs"), &self.flake_dir);
        input_config.network = self.options.network;
        input_config.allow_absolute_path_inputs = true;
        let state = Rc::new(EvalState::new(
            Rc::clone(&store),
            self.system.clone(),
            None,
            InputStore::new(input_config)?,
            self.options.cache_root.join("downloads"),
        ));
        let io: Rc<dyn EvalIO> = Rc::new(MantleEvalIO::new(Rc::clone(&store), self.options.env_policy.clone()));
        let evaluation = Evaluation::builder(io)
            .enable_import()
            .add_builtins(mantle_builtins(Rc::clone(&state)))
            .add_builtins([("__mantleShellNixPath", Value::Path(Box::new(shell_nix_path)))])
            .add_src_builtin("derivation", DERIVATION_NIX)
            .nix_path(Some(CORE_PKGS_NIX_PATH.to_owned()))
            .build();
        let value = extract_eval_string(evaluation.evaluate(SHELL_NIX_SELECTOR, None), &mut warnings)?;
        let drvs = collect_selected_drvs(&state, &self.target, &value)?;
        Ok(FlakeEvalOutcome {
            value,
            drvs,
            sources: store.virtual_sources(),
            lock_bytes,
            inputs: state.materialized_inputs(),
            warnings,
        })
    }
}

fn extract_eval_string(
    result: snix_eval::EvaluationResult,
    warnings: &mut Vec<String>,
) -> Result<String, NixEvalError> {
    warnings.extend(result.warnings.iter().map(|warning| format!("{:?}", warning.kind)));
    if !result.errors.is_empty() {
        let messages: Vec<String> = result.errors.iter().map(|error| error.fancy_format_str()).collect();
        return Err(NixEvalError::Evaluation(messages.join("\n")));
    }
    match result.value {
        Some(Value::String(text)) => {
            text.to_str().map_err(|_| NixEvalError::UnexpectedValue("non-UTF-8 string")).map(str::to_owned)
        }
        Some(other) => Err(NixEvalError::UnexpectedValue(other.type_of())),
        None => Err(NixEvalError::UnexpectedValue("nothing")),
    }
}

fn collect_selected_drvs(
    state: &EvalState,
    target: &EvalTarget,
    value: &str,
) -> Result<BTreeMap<String, Vec<u8>>, NixEvalError> {
    let known = state.derivations();
    let selected = match target {
        EvalTarget::DevShell(_) | EvalTarget::ShellNix => {
            let root = nix_derivation::StorePath::from_absolute_path(value.as_bytes())
                .map_err(|error| NixEvalError::Evaluation(format!("drvPath {value:?} is not a store path: {error}")))?;
            known.drv_closure(&root).map_err(|error| NixEvalError::Evaluation(error.to_string()))?
        }
        EvalTarget::Attr(_) => known.iter().map(|(path, _)| path.clone()).collect(),
    };
    Ok(selected
        .iter()
        .filter_map(|path| known.get(path).map(|drv| (path.to_basename(), drv.aterm_bytes.clone())))
        .collect())
}

fn run_job(
    project_dir: &Path,
    system: &str,
    options: &EvalOptions,
    target: EvalTarget,
) -> Result<FlakeEvalOutcome, NixEvalError> {
    let flake_dir =
        fs::canonicalize(project_dir).map_err(io_context(format!("resolving {}", project_dir.display())))?;
    match target {
        EvalTarget::ShellNix => {
            if !flake_dir.join("shell.nix").is_file() {
                return Err(NixEvalError::MissingShellNix(flake_dir));
            }
        }
        EvalTarget::DevShell(_) | EvalTarget::Attr(_) => {
            if !flake_dir.join("flake.nix").is_file() {
                return Err(NixEvalError::MissingFlake(flake_dir));
            }
        }
    }
    FlakeEvalJob {
        flake_dir,
        system: system.to_owned(),
        options: options.clone(),
        target,
    }
    .spawn()
}

/// Evaluates a devShell of the flake in `project_dir` to its `.drv` closure
/// with zero Nix binary invocations, following `nix develop`'s exact attribute
/// fallback order:
///
/// 1. `devShells.<system>.<name>`
/// 2. `devShell.<system>` (when `<name>` is `"default"`)
/// 3. `packages.<system>.<name>`
/// 4. `defaultPackage.<system>` (when `<name>` is `"default"`)
pub fn eval_flake_devshell_drvs(
    project_dir: &Path,
    shell_name: Option<&str>,
    system: &str,
    options: &EvalOptions,
) -> Result<EvaluatedFlakeDevShell, NixEvalError> {
    let target = EvalTarget::DevShell(shell_name.unwrap_or("default").to_owned());
    Ok(run_job(project_dir, system, options, target)?.into_devshell())
}

/// Evaluates `project_dir/shell.nix` in-process via `snix-eval` with zero Nix
/// binary invocations, forcing `(import <shell.nix>).drvPath` (calling with
/// `{ }` when `shell.nix` evaluates to a function such as `{ pkgs ? ... }: ...`)
/// and collecting the full transitive `.drv` closure and glue-created virtual
/// sources.
pub fn eval_shell_nix_drvs(
    project_dir: &Path,
    system: &str,
    options: &EvalOptions,
) -> Result<EvaluatedFlakeDevShell, NixEvalError> {
    Ok(run_job(project_dir, system, options, EvalTarget::ShellNix)?.into_devshell())
}

/// Evaluates `builtins.toJSON flake.<attr_path…>` of the flake in
/// `project_dir`.
pub fn eval_flake_attr(
    project_dir: &Path,
    attr_path: &[&str],
    system: &str,
    options: &EvalOptions,
) -> Result<EvaluatedFlakeAttr, NixEvalError> {
    let target = EvalTarget::Attr(attr_path.iter().map(|part| (*part).to_owned()).collect());
    let outcome = run_job(project_dir, system, options, target)?;
    Ok(EvaluatedFlakeAttr {
        value_json: outcome.value,
        instantiated_drvs: outcome.drvs,
        glue_sources: outcome.sources,
        notes: outcome.warnings,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;

    use super::*;

    static SHELL_TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_project(label: &str) -> PathBuf {
        let seq = SHELL_TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("mantle-shell-nix-{label}-{}-{seq}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp project");
        dir
    }

    #[test]
    fn eval_shell_nix_drvs_supports_plain_and_function_expressions() {
        let root = temp_project("both");
        let plain = root.join("plain");
        let func = root.join("func");
        let cache = root.join("cache");
        fs::create_dir_all(&plain).expect("plain dir");
        fs::create_dir_all(&func).expect("func dir");

        fs::write(plain.join("hook.sh"), "export MANTLE_PLAIN=1\n").expect("hook");
        fs::write(
            plain.join("shell.nix"),
            r#"
let
  tool = derivation {
    name = "plain-tool";
    system = builtins.currentSystem;
    builder = "/bin/sh";
    args = [ "-c" "echo ok" ];
  };
  note = builtins.toFile "note.txt" "hello";
in
derivation {
  name = "plain-shell";
  system = builtins.currentSystem;
  builder = "/bin/sh";
  args = [ "-c" "cat ${./hook.sh} ${note} ${tool}" ];
  shellHook = builtins.readFile ./hook.sh;
}
"#,
        )
        .expect("write plain shell.nix");

        fs::write(
            func.join("shell.nix"),
            r#"
{ system ? builtins.currentSystem }:
derivation {
  name = "fn-shell";
  inherit system;
  builder = "/bin/sh";
  args = [ "-c" "exit 0" ];
}
"#,
        )
        .expect("write func shell.nix");

        let opts = EvalOptions {
            cache_root: cache,
            network: NetworkPolicy::Offline,
            ..EvalOptions::default()
        };

        let plain_eval = eval_shell_nix_drvs(&plain, "x86_64-linux", &opts).expect("plain shell.nix");
        assert!(plain_eval.root_drv_path.ends_with("-plain-shell.drv"), "{}", plain_eval.root_drv_path);
        assert_eq!(plain_eval.drv_aterms.len(), 2, "root + transitive tool drv");
        assert!(plain_eval.virtual_sources.len() >= 3, "project root + hook.sh + toFile");

        let func_eval = eval_shell_nix_drvs(&func, "x86_64-linux", &opts).expect("function shell.nix");
        assert!(func_eval.root_drv_path.ends_with("-fn-shell.drv"), "{}", func_eval.root_drv_path);
        assert_eq!(func_eval.drv_aterms.len(), 1);

        let missing = eval_shell_nix_drvs(&root, "x86_64-linux", &opts).expect_err("missing shell.nix");
        assert!(matches!(missing, NixEvalError::MissingShellNix(_)), "{missing}");

        let _ = fs::remove_dir_all(&root);
    }

    fn init_test_git_repo(repo: &Path) -> String {
        fs::create_dir_all(repo).expect("create repo");
        let run = |args: &[&str]| {
            let output = Command::new("git")
                .arg("-C")
                .arg(repo)
                .args([
                    "-c",
                    "user.name=Mantle Test",
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .expect("spawn git");
            assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        };
        run(&["init", "-q", "-b", "main"]);
        fs::write(repo.join("value.txt"), "from-external-repo\n").expect("write value");
        run(&["add", "value.txt"]);
        run(&["commit", "-q", "-m", "initial"]);
        run(&["rev-parse", "HEAD"])
    }

    #[test]
    fn pure_flake_rejects_unpinned_fetch_git_and_absolute_paths_while_shell_nix_allows_local_git() {
        let root = temp_project("pure-fetchgit-policy");
        let external_repo = root.join("external-repo");
        let rev = init_test_git_repo(&external_repo);
        let external_path = external_repo.to_string_lossy().into_owned();
        let external_file_url = format!("file://{external_path}");

        let opts = EvalOptions {
            cache_root: root.join("cache"),
            network: NetworkPolicy::Offline,
            ..EvalOptions::default()
        };

        // 1. Pure flake rejects unpinned builtins.fetchGit (no rev or narHash).
        let unpinned_flake = root.join("unpinned-flake");
        fs::create_dir_all(&unpinned_flake).expect("unpinned dir");
        fs::write(
            unpinned_flake.join("flake.nix"),
            format!(
                r#"{{
  outputs = {{ self }}: {{
    val = (builtins.fetchGit "{external_file_url}").outPath;
  }};
}}"#
            ),
        )
        .expect("write unpinned flake");
        let unpinned_err =
            eval_flake_attr(&unpinned_flake, &["val"], "x86_64-linux", &opts).expect_err("unpinned fetchGit must fail");
        let unpinned_msg = unpinned_err.to_string();
        assert!(unpinned_msg.contains("rev") && unpinned_msg.contains("narHash"), "{unpinned_msg}");

        // 2. Pure flake rejects pinned builtins.fetchGit targeting an absolute path or file:// URL.
        for (label, target) in [
            ("abs", external_path.as_str()),
            ("file-url", external_file_url.as_str()),
        ] {
            let abs_flake = root.join(format!("abs-flake-{label}"));
            fs::create_dir_all(&abs_flake).expect("abs dir");
            fs::write(
                abs_flake.join("flake.nix"),
                format!(
                    r#"{{
  outputs = {{ self }}: {{
    val = (builtins.fetchGit {{ url = "{target}"; rev = "{rev}"; }}).outPath;
  }};
}}"#
                ),
            )
            .expect("write abs flake");
            let err = eval_flake_attr(&abs_flake, &["val"], "x86_64-linux", &opts).expect_err("abs fetchGit must fail");
            let msg = err.to_string();
            assert!(msg.contains("absolute path"), "{label}: {msg}");
        }

        // 3. Legacy shell.nix evaluation keeps allow_absolute_path_inputs = true and permits local
        //    fetchGit.
        let shell_project = root.join("shell-project");
        fs::create_dir_all(&shell_project).expect("shell dir");
        fs::write(
            shell_project.join("shell.nix"),
            format!(
                r#"let
  src = builtins.fetchGit "{external_file_url}";
in
derivation {{
  name = "shell-with-local-git";
  system = builtins.currentSystem;
  builder = "/bin/sh";
  args = [ "-c" "cat ${{src}}/value.txt" ];
  note = builtins.readFile "${{src}}/value.txt";
}}"#
            ),
        )
        .expect("write shell.nix");
        let evaluated = eval_shell_nix_drvs(&shell_project, "x86_64-linux", &opts).expect("shell.nix fetchGit ok");
        assert!(evaluated.root_drv_path.ends_with("-shell-with-local-git.drv"), "{}", evaluated.root_drv_path);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn devshell_selector_skips_non_derivation_package_attrset_like_fenix() {
        let root = temp_project("fenix-selector");
        let opts = EvalOptions {
            cache_root: root.join("cache"),
            network: NetworkPolicy::Offline,
            ..EvalOptions::default()
        };

        // 1. Dummy non-derivation attrset at packages.<system>.default without defaultPackage -> clean
        //    throw (no E005).
        let fenix_like = root.join("fenix-like");
        fs::create_dir_all(&fenix_like).expect("fenix dir");
        fs::write(
            fenix_like.join("flake.nix"),
            r#"{
  outputs = { self }: {
    packages.x86_64-linux.default = {
      type = "derivation";
      name = "dummy-attrset";
      outputName = "dummy-out";
      outputs = [ ];
    };
  };
}"#,
        )
        .expect("write fenix-like flake");
        let err = eval_flake_devshell_drvs(&fenix_like, None, "x86_64-linux", &opts)
            .expect_err("non-drv package should not evaluate as devShell");
        let msg = err.to_string();
        assert!(msg.contains("flake does not provide devShells.x86_64-linux.default"), "{msg}");
        assert!(!msg.contains("E005"), "must not throw E005 missing drvPath: {msg}");

        // 2. Same dummy attrset at packages.<system>.default WITH a valid defaultPackage falls through
        //    cleanly.
        let with_fallback = root.join("with-fallback");
        fs::create_dir_all(&with_fallback).expect("fallback dir");
        fs::write(
            with_fallback.join("flake.nix"),
            r#"{
  outputs = { self }: {
    packages.x86_64-linux.default = { type = "derivation"; name = "dummy"; };
    defaultPackage.x86_64-linux = derivation {
      name = "fallback-pkg";
      system = "x86_64-linux";
      builder = "/bin/sh";
    };
  };
}"#,
        )
        .expect("write fallback flake");
        let evaluated = eval_flake_devshell_drvs(&with_fallback, None, "x86_64-linux", &opts).expect("fallback ok");
        assert!(evaluated.root_drv_path.ends_with("-fallback-pkg.drv"), "{}", evaluated.root_drv_path);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn subflake_input_with_dir_and_cyclic_follows_detection() {
        let root = temp_project("subflake-and-cycles");
        let opts = EvalOptions {
            cache_root: root.join("cache"),
            network: NetworkPolicy::Offline,
            ..EvalOptions::default()
        };

        // 1. Flake consuming a locked input with `dir = "packages/sub"` and a relative child path input.
        let project = root.join("project");
        let sub_dir = project.join("vendor-repo/packages/sub");
        let helper_dir = sub_dir.join("helper");
        fs::create_dir_all(&helper_dir).expect("dirs");
        fs::write(helper_dir.join("msg.txt"), "hello-from-subflake-helper\n").expect("write msg");
        fs::write(sub_dir.join("local.nix"), "\"local-sub\"\n").expect("write local.nix");
        fs::write(
            sub_dir.join("flake.nix"),
            r#"{
  outputs = { self, helper }: {
    greeting = "${import ./local.nix}:${builtins.readFile "${helper}/msg.txt"}";
  };
}"#,
        )
        .expect("write sub flake");
        fs::write(
            project.join("flake.nix"),
            r#"{
  outputs = { self, sub }: {
    answer = sub.greeting;
  };
}"#,
        )
        .expect("write root flake");

        let vendor_hash =
            NixHash::Sha256(nar::hash_path(&project.join("vendor-repo")).expect("hash vendor").1).to_sri_string();
        let helper_hash = NixHash::Sha256(nar::hash_path(&helper_dir).expect("hash helper").1).to_sri_string();
        fs::write(
            project.join("flake.lock"),
            format!(
                r#"{{
  "nodes": {{
    "root": {{ "inputs": {{ "sub": "sub" }} }},
    "sub": {{
      "inputs": {{ "helper": "helper" }},
      "locked": {{ "type": "path", "path": "./vendor-repo", "dir": "packages/sub", "narHash": "{vendor_hash}" }}
    }},
    "helper": {{
      "flake": false,
      "parent": ["sub"],
      "locked": {{ "type": "path", "path": "./helper", "narHash": "{helper_hash}" }}
    }}
  }},
  "root": "root",
  "version": 7
}}"#
            ),
        )
        .expect("write flake.lock");

        let attr = eval_flake_attr(&project, &["answer"], "x86_64-linux", &opts).expect("subflake eval");
        assert_eq!(attr.value_json, r#""local-sub:hello-from-subflake-helper\n""#);

        // 2. Cyclic `follows` in flake.lock fails closed before evaluation.
        let cyclic = root.join("cyclic");
        fs::create_dir_all(&cyclic).expect("cyclic dir");
        fs::write(cyclic.join("flake.nix"), "{ outputs = _: {}; }\n").expect("write cyclic flake");
        fs::write(
            cyclic.join("flake.lock"),
            r#"{
  "nodes": {
    "root": { "inputs": { "a": ["b"], "b": ["a"] } }
  },
  "root": "root",
  "version": 7
}"#,
        )
        .expect("write cyclic lock");
        let err = eval_flake_devshell_drvs(&cyclic, None, "x86_64-linux", &opts).expect_err("cyclic follows must fail");
        assert!(matches!(err, NixEvalError::Lock(FlakeLockError::FollowsCycle { .. })), "{err}");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dirty_git_worktree_with_deleted_and_chmod_tracked_files_evaluates_cleanly() {
        let root = temp_project("dirty-git");
        let repo = root.join("repo");
        fs::create_dir_all(&repo).expect("repo dir");
        let run = |args: &[&str]| {
            let output = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args([
                    "-c",
                    "user.name=Mantle Test",
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .expect("spawn git");
            assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
        };
        run(&["init", "-q", "-b", "main"]);
        fs::write(
            repo.join("flake.nix"),
            r#"{
  outputs = { self }: {
    info = {
      deletedExists = builtins.pathExists ./deleted.txt;
      dirReplaceExists = builtins.pathExists ./replaced_by_dir;
      entries = builtins.readDir ./.;
      hasDirtyRev = self ? dirtyRev;
      hasCleanRev = self ? rev;
      narHash = self.narHash;
      symText = builtins.readFile ./replaced_by_symlink;
    };
  };
}"#,
        )
        .expect("write flake.nix");
        fs::write(repo.join("kept.txt"), "kept\n").expect("write kept.txt");
        fs::write(repo.join("deleted.txt"), "will-be-deleted\n").expect("write deleted.txt");
        fs::write(repo.join("normal.sh"), "#!/bin/sh\necho hi\n").expect("write normal.sh");
        fs::write(repo.join("replaced_by_dir"), "was-file\n").expect("write replaced_by_dir");
        fs::write(repo.join("replaced_by_symlink"), "was-regular\n").expect("write replaced_by_symlink");
        // Write an executable script via nix-archive (portable, no unix-specific APIs).
        let mut exec_nar = Vec::new();
        nar::encode_regular(&mut exec_nar, b"#!/bin/sh\necho exec\n", true).expect("encode exec");
        nar::restore_path(&exec_nar, &repo.join("exec.sh")).expect("restore exec.sh");

        run(&["add", "."]);
        run(&["commit", "-q", "-m", "initial"]);

        // Dirty the working tree without staging:
        // 1) Delete tracked file
        fs::remove_file(repo.join("deleted.txt")).expect("delete tracked file");
        // 2) Flip executable bits on both scripts
        fs::remove_file(repo.join("exec.sh")).expect("rm exec.sh");
        let mut nonexec_nar = Vec::new();
        nar::encode_regular(&mut nonexec_nar, b"#!/bin/sh\necho exec\n", false).expect("encode nonexec");
        nar::restore_path(&nonexec_nar, &repo.join("exec.sh")).expect("restore non-exec");
        fs::remove_file(repo.join("normal.sh")).expect("rm normal.sh");
        let mut now_exec_nar = Vec::new();
        nar::encode_regular(&mut now_exec_nar, b"#!/bin/sh\necho hi\n", true).expect("encode now_exec");
        nar::restore_path(&now_exec_nar, &repo.join("normal.sh")).expect("restore now-exec");
        // 3) Replace tracked file with a directory
        fs::remove_file(repo.join("replaced_by_dir")).expect("rm replaced_by_dir");
        fs::create_dir(repo.join("replaced_by_dir")).expect("mkdir replaced_by_dir");
        // 4) Replace tracked file with a symlink
        fs::remove_file(repo.join("replaced_by_symlink")).expect("rm replaced_by_symlink");
        let mut sym_nar = Vec::new();
        nar::encode_tree(&mut sym_nar, &nix_archive::nar::Node::Symlink { target: b"kept.txt" }).expect("encode sym");
        nar::restore_path(&sym_nar, &repo.join("replaced_by_symlink")).expect("restore sym");
        // 5) Add an untracked file (must NOT enter tracked flake source)
        fs::write(repo.join("untracked.txt"), "ignore-me\n").expect("write untracked");

        // Build an exact reference directory representing the live tracked working tree.
        let reference = root.join("reference");
        fs::create_dir_all(&reference).expect("reference dir");
        fs::copy(repo.join("flake.nix"), reference.join("flake.nix")).expect("copy flake.nix");
        fs::copy(repo.join("kept.txt"), reference.join("kept.txt")).expect("copy kept.txt");
        nar::restore_path(&nonexec_nar, &reference.join("exec.sh")).expect("ref exec.sh");
        nar::restore_path(&now_exec_nar, &reference.join("normal.sh")).expect("ref normal.sh");
        nar::restore_path(&sym_nar, &reference.join("replaced_by_symlink")).expect("ref sym");
        let expected_hash = NixHash::Sha256(nar::hash_path(&reference).expect("hash ref").1).to_sri_string();

        let opts = EvalOptions {
            cache_root: root.join("cache"),
            network: NetworkPolicy::Offline,
            ..EvalOptions::default()
        };
        let attr = eval_flake_attr(&repo, &["info"], "x86_64-linux", &opts).expect("dirty git flake eval");
        let parsed: serde_json::Value = serde_json::from_str(&attr.value_json).expect("json");
        assert_eq!(parsed["deletedExists"], false);
        assert_eq!(parsed["dirReplaceExists"], false);
        assert!(parsed["entries"].get("deleted.txt").is_none());
        assert!(parsed["entries"].get("replaced_by_dir").is_none());
        assert!(parsed["entries"].get("untracked.txt").is_none());
        assert_eq!(parsed["entries"]["kept.txt"], "regular");
        assert_eq!(parsed["entries"]["exec.sh"], "regular");
        assert_eq!(parsed["entries"]["normal.sh"], "regular");
        assert_eq!(parsed["entries"]["replaced_by_symlink"], "symlink");
        assert_eq!(parsed["symText"], "kept\n");
        assert_eq!(parsed["hasDirtyRev"], true);
        assert_eq!(parsed["hasCleanRev"], false);
        assert_eq!(parsed["narHash"], expected_hash, "dirty worktree NAR hash must reflect live exec bits & deletions");

        let _ = fs::remove_dir_all(&root);
    }

    fn create_symlink_portable(link_path: &Path, target: &str) {
        let mut sym_nar = Vec::new();
        nar::encode_tree(&mut sym_nar, &nix_archive::nar::Node::Symlink {
            target: target.as_bytes(),
        })
        .expect("encode symlink nar");
        nar::restore_path(&sym_nar, link_path).expect("restore symlink");
    }

    fn run_git_with_stdin(repo: &Path, args: &[&str], stdin_bytes: &[u8]) {
        use std::io::Write;
        use std::process::Stdio;
        let mut child = Command::new("git")
            .arg("-C")
            .arg(repo)
            .args([
                "-c",
                "user.name=Mantle Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn git");
        child.stdin.take().expect("stdin").write_all(stdin_bytes).expect("write git stdin");
        let output = child.wait_with_output().expect("wait git");
        assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
    }

    #[test]
    fn intermediate_worktree_symlink_blocks_unmerged_and_untracked_host_leak() {
        let root = temp_project("intermediate-symlink-leak");
        let outside = root.join("outside");
        fs::create_dir_all(&outside).expect("outside dir");
        fs::write(outside.join("secret.txt"), "OUTSIDE-SECRET-PAYLOAD\n").expect("write secret");
        fs::write(outside.join("shell.nix"), "OUTSIDE-SHELL-NIX\n").expect("write outside shell.nix");

        let repo = root.join("repo");
        fs::create_dir_all(repo.join("dir")).expect("repo dir");
        let run = |args: &[&str]| -> String {
            let output = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args([
                    "-c",
                    "user.name=Mantle Test",
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .expect("spawn git");
            assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        };
        run(&["init", "-q", "-b", "main"]);
        fs::write(
            repo.join("flake.nix"),
            r#"{
  outputs = { self }: {
    info = {
      secretExists = builtins.pathExists ./dir/secret.txt;
      entries = builtins.readDir ./.;
    };
  };
}"#,
        )
        .expect("write flake.nix");
        fs::write(repo.join("dir/secret.txt"), "in-repo-initial\n").expect("write initial");
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "initial"]);
        let blob_oid = run(&["rev-parse", "HEAD:dir/secret.txt"]);

        // Put `dir/secret.txt` into an unmerged index state (stage 2 & 3) and replace
        // intermediate directory `dir` with a symlink pointing outside the repository.
        let index_info = format!(
            "0 0000000000000000000000000000000000000000\tdir/secret.txt\n\
             100644 {blob_oid} 2\tdir/secret.txt\n\
             100644 {blob_oid} 3\tdir/secret.txt\n"
        );
        run_git_with_stdin(&repo, &["update-index", "--index-info"], index_info.as_bytes());
        fs::remove_dir_all(repo.join("dir")).expect("remove real dir");
        create_symlink_portable(&repo.join("dir"), &outside.to_string_lossy());

        // 1. Tracked/unmerged flake capture must NOT follow `dir -> <outside>` or capture `dir/secret.txt`
        //    as a `VirtualNode::HostFile`.
        let opts = EvalOptions {
            cache_root: root.join("cache"),
            network: NetworkPolicy::Offline,
            ..EvalOptions::default()
        };
        let attr = eval_flake_attr(&repo, &["info"], "x86_64-linux", &opts).expect("flake eval succeeds");
        let parsed: serde_json::Value = serde_json::from_str(&attr.value_json).expect("json");
        assert_eq!(parsed["secretExists"], false, "unmerged path under symlinked dir must not be captured");
        assert!(parsed["entries"].get("dir").is_none(), "no fake directory node should be synthesized");

        // Verify the captured VirtualNode tree itself never contains external bytes or `dir/secret.txt`.
        let captured = SelfSource::from_git_listing(
            &repo,
            &repo.join("dir"),
            GitListingScope::IncludeUntracked,
            Some("shell.nix"),
        )
        .expect("from_git_listing succeeds");
        let StoreObjectSource::Tree(tree) = &captured.object else {
            panic!("expected virtual tree for git repo");
        };
        assert!(
            tree.lookup(&[b"dir".to_vec(), b"secret.txt".to_vec()]).is_none(),
            "unmerged dir/secret.txt through intermediate symlink must be skipped"
        );
        assert!(
            tree.lookup(&[b"dir".to_vec(), b"shell.nix".to_vec()]).is_none(),
            "ensure_file through intermediate symlink must be skipped"
        );
        let nar_bytes = tree.to_nar().expect("encode captured nar");
        assert!(
            !nar_bytes.windows(b"OUTSIDE-SECRET-PAYLOAD".len()).any(|w| w == b"OUTSIDE-SECRET-PAYLOAD"),
            "external file contents must never leak into captured self tree"
        );
        assert!(
            !nar_bytes.windows(b"OUTSIDE-SHELL-NIX".len()).any(|w| w == b"OUTSIDE-SHELL-NIX"),
            "external shell.nix must never leak into captured self tree"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unmerged_df_symlink_vs_directory_conflict_evaluates_cleanly() {
        let root = temp_project("df-symlink-conflict");
        let repo = root.join("repo");
        fs::create_dir_all(repo.join("target_dir")).expect("target_dir");
        let run = |args: &[&str]| -> String {
            let output = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args([
                    "-c",
                    "user.name=Mantle Test",
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .expect("spawn git");
            assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        };
        run(&["init", "-q", "-b", "main"]);
        fs::write(
            repo.join("flake.nix"),
            r#"{
  outputs = { self }: {
    info = {
      entries = builtins.readDir ./.;
      viaLink = builtins.readFile ./foo/bar.txt;
    };
  };
}"#,
        )
        .expect("write flake.nix");
        fs::write(repo.join("target_dir/bar.txt"), "from-target-dir\n").expect("write target bar");
        create_symlink_portable(&repo.join("foo"), "target_dir");
        run(&["add", "."]);
        run(&["commit", "-q", "-m", "initial"]);

        let sym_oid = run(&["rev-parse", "HEAD:foo"]);
        let bar_oid = run(&["rev-parse", "HEAD:target_dir/bar.txt"]);

        // Create an unmerged D/F conflict in the git index:
        //   stage 2: symlink `foo` (mode 120000)
        //   stage 3: file `foo/bar.txt` (mode 100644)
        // while `foo -> target_dir` sits on disk and `target_dir/bar.txt` exists.
        let index_info = format!(
            "0 0000000000000000000000000000000000000000\tfoo\n\
             120000 {sym_oid} 2\tfoo\n\
             100644 {bar_oid} 3\tfoo/bar.txt\n"
        );
        run_git_with_stdin(&repo, &["update-index", "--index-info"], index_info.as_bytes());

        let opts = EvalOptions {
            cache_root: root.join("cache"),
            network: NetworkPolicy::Offline,
            ..EvalOptions::default()
        };
        let attr = eval_flake_attr(&repo, &["info"], "x86_64-linux", &opts)
            .expect("unmerged D/F symlink-vs-directory conflict must evaluate without error");
        let parsed: serde_json::Value = serde_json::from_str(&attr.value_json).expect("json");
        assert_eq!(parsed["entries"]["foo"], "symlink");
        assert_eq!(parsed["viaLink"], "from-target-dir\n");

        // Direct unit check on `insert_relative_node`: inserting `foo/bar` below an
        // existing non-directory leaf `foo` skips cleanly without error.
        let mut tree = VirtualNode::empty_directory();
        insert_relative_node(&mut tree, &[b"foo".to_vec()], Path::new("foo"), VirtualNode::Symlink {
            target: b"target_dir".to_vec(),
        })
        .expect("insert leaf symlink");
        insert_relative_node(
            &mut tree,
            &[b"foo".to_vec(), b"bar.txt".to_vec()],
            Path::new("foo/bar.txt"),
            VirtualNode::text(b"conflicting-child".to_vec()),
        )
        .expect("D/F child below non-directory leaf must skip cleanly");
        assert!(matches!(tree.lookup(&[b"foo".to_vec()]), Some(VirtualNode::Symlink { .. })));

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn untracked_unix_socket_in_git_worktree_is_skipped_by_eval_shell_nix_drvs() {
        use std::os::unix::net::UnixListener;

        let root = temp_project("sock-shell");
        let repo = root.join("r");
        fs::create_dir_all(&repo).expect("repo dir");
        let run = |args: &[&str]| {
            let output = Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args([
                    "-c",
                    "user.name=Mantle Test",
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .expect("spawn git");
            assert!(output.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
        };
        run(&["init", "-q", "-b", "main"]);
        fs::write(repo.join("README.md"), "shell repo\n").expect("write readme");
        fs::write(repo.join("runtime.sock"), "placeholder\n").expect("write tracked placeholder");
        run(&["add", "README.md", "runtime.sock"]);
        run(&["commit", "-q", "-m", "initial"]);

        // Replace tracked `runtime.sock` with a live Unix domain socket AND also bind an untracked
        // `app.sock`, alongside untracked regular `helper.nix` and `shell.nix`.
        fs::remove_file(repo.join("runtime.sock")).expect("remove placeholder");
        let tracked_sock_path = repo.join("runtime.sock");
        let _tracked_listener = UnixListener::bind(&tracked_sock_path).expect("bind tracked unix socket");
        let untracked_sock_path = repo.join("app.sock");
        let _untracked_listener = UnixListener::bind(&untracked_sock_path).expect("bind untracked unix socket");

        fs::write(repo.join("helper.nix"), "\"shell-with-socket\"\n").expect("write helper.nix");
        fs::write(
            repo.join("shell.nix"),
            r#"{ }:
derivation {
  name = import ./helper.nix;
  system = "x86_64-linux";
  builder = "/bin/sh";
}"#,
        )
        .expect("write shell.nix");

        // Confirm `git ls-files -s --cached` really emits `runtime.sock` and that
        // `virtual_node_for_tracked_path` (used by both tracked and `IncludeUntracked` loops)
        // skips special files cleanly instead of aborting with `UnsupportedFileType`.
        let staged = run_git(&repo, &["ls-files", "-s", "-z", "--cached"]).expect("ls-files cached");
        assert!(
            staged
                .split(|byte| *byte == 0)
                .filter_map(parse_ls_files_staged_entry)
                .any(|(_, _, rel)| rel == b"runtime.sock"),
            "git ls-files --cached must list runtime.sock for this regression test to be non-vacuous"
        );
        assert!(
            virtual_node_for_tracked_path(&untracked_sock_path, WorktreeMode::Fallback)
                .expect("IncludeUntracked fallback must skip socket")
                .is_none()
        );
        assert!(
            virtual_node_for_tracked_path(&tracked_sock_path, WorktreeMode::Regular)
                .expect("tracked regular mode replaced by socket must skip socket")
                .is_none()
        );

        let opts = EvalOptions {
            cache_root: root.join("cache"),
            network: NetworkPolicy::Offline,
            ..EvalOptions::default()
        };
        let evaluated =
            eval_shell_nix_drvs(&repo, "x86_64-linux", &opts).expect("eval_shell_nix_drvs must skip sockets cleanly");
        assert!(evaluated.root_drv_path.ends_with("-shell-with-socket.drv"), "{}", evaluated.root_drv_path);

        let captured = SelfSource::capture_shell_project(&repo).expect("capture shell project");
        let StoreObjectSource::Tree(tree) = &captured.object else {
            panic!("expected virtual tree for git repo");
        };
        assert!(tree.lookup(&[b"runtime.sock".to_vec()]).is_none(), "tracked socket must be omitted");
        assert!(tree.lookup(&[b"app.sock".to_vec()]).is_none(), "untracked socket must be omitted");
        assert!(tree.lookup(&[b"shell.nix".to_vec()]).is_some(), "shell.nix must be captured");
        assert!(tree.lookup(&[b"helper.nix".to_vec()]).is_some(), "untracked regular helper.nix must be captured");

        drop(_tracked_listener);
        drop(_untracked_listener);
        let _ = fs::remove_dir_all(&root);
    }
}
