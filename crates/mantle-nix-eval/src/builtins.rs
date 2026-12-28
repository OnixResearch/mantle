//! Pure-Rust replacements for the store-facing Nix builtins.
//!
//! These are registered after snix-eval's own builtins, so they take
//! precedence:
//!
//! - `derivationStrict`, `placeholder`, and the Nix-source `derivation` wrapper
//!   ([`DERIVATION_NIX`]);
//! - `toFile`, `path`, `filterSource`, `storePath`;
//! - `fetchTree` / `fetchTarball` / `fetchGit` (served by [`crate::input_store`]), `fetchurl` (hash
//!   required), and the internal `__mantleFetchNode` used by [`crate::flake_eval::CALL_FLAKE_NIX`];
//! - `currentSystem`, pinned to the requested system.
//!
//! `getFlake` fails with `NotImplemented` so callers can fall back to another
//! evaluator.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::rc::Rc;

use bstr::ByteSlice;
use nix_derivation::CAHash;
use nix_derivation::ContentAddressMethod;
use nix_derivation::NixHash;
use nix_derivation::StorePath;
use snix_eval::AddContext;
use snix_eval::CatchableErrorKind;
use snix_eval::CoercionKind;
use snix_eval::ErrorKind;
use snix_eval::NixAttrs;
use snix_eval::NixContext;
use snix_eval::NixContextElement;
use snix_eval::NixString;
use snix_eval::Value;
use snix_eval::builtin_macros::builtins;
use snix_eval::generators;
use snix_eval::generators::GenCo;

use crate::derivation::DerivationSpec;
use crate::derivation::KnownDerivations;
use crate::derivation::fixed_output_content_address;
use crate::eval_io::FinalSymlink;
use crate::eval_io::Resolved;
use crate::eval_io::StoreObjectSource;
use crate::eval_io::VirtualSourceKind;
use crate::eval_io::VirtualStore;
use crate::eval_io::ca_store_path;
use crate::eval_io::nar_store_path;
use crate::eval_io::normalize as normalize_virtual_path;
use crate::eval_io::sha256_of;
use crate::flake_lock::FlakeLock;
use crate::flake_lock::GitRef;
use crate::flake_lock::GitRev;
use crate::flake_lock::LockedSource;
use crate::flake_lock::NarHash;
use crate::flake_lock::SourceSpec;
use crate::input_store::GitFetchRequest;
use crate::input_store::InputStore;
use crate::input_store::MaterializedGitTree;
use crate::input_store::MaterializedInput;
use crate::input_store::NetworkPolicy;
use crate::virtual_tree::VirtualNode;

/// Nix's `derivation` wrapper around `derivationStrict`.
///
/// Source: `src/libexpr/primops/derivation.nix` from Nix (LGPL-2.1-or-later),
/// embedded as a constant because the repository keeps no `.nix` files.
pub const DERIVATION_NIX: &str = r#"# LGPL-2.1-or-later; from NixOS/nix src/libexpr/primops/derivation.nix
drvAttrs@{
  outputs ? [ "out" ],
  ...
}:

let

  strict = derivationStrict drvAttrs;

  commonAttrs =
    drvAttrs
    // (builtins.listToAttrs outputsList)
    // {
      all = map (x: x.value) outputsList;
      inherit drvAttrs;
    };

  outputToAttrListElement = outputName: {
    name = outputName;
    value = commonAttrs // {
      outPath = builtins.getAttr outputName strict;
      drvPath = strict.drvPath;
      type = "derivation";
      inherit outputName;
    };
  };

  outputsList = map outputToAttrListElement outputs;

in
(builtins.head outputsList).value
"#;

/// Nix's bundled `<nix/fetchurl.nix>` corepkgs file (used by nixpkgs'
/// bootstrap tools).
///
/// Source: `corepkgs/fetchurl.nix` from Nix (LGPL-2.1-or-later).
pub const FETCHURL_NIX: &str = r#"# LGPL-2.1-or-later; from NixOS/nix corepkgs/fetchurl.nix
{
  system ? "", # obsolete
  url,
  hash ? "", # an SRI hash

  # Legacy hash specification
  md5 ? "",
  sha1 ? "",
  sha256 ? "",
  sha512 ? "",
  outputHash ?
    if hash != "" then
      hash
    else if sha512 != "" then
      sha512
    else if sha1 != "" then
      sha1
    else if md5 != "" then
      md5
    else
      sha256,
  outputHashAlgo ?
    if hash != "" then
      ""
    else if sha512 != "" then
      "sha512"
    else if sha1 != "" then
      "sha1"
    else if md5 != "" then
      "md5"
    else
      "sha256",

  executable ? false,
  unpack ? false,
  name ? baseNameOf (toString url),
}:

derivation {
  builder = "builtin:fetchurl";

  # New-style output content requirements.
  inherit outputHashAlgo outputHash;
  outputHashMode = if unpack || executable then "recursive" else "flat";

  inherit
    name
    url
    executable
    unpack
    ;

  system = "builtin";

  # No need to double the amount of network traffic
  preferLocalBuild = true;

  impureEnvVars = [
    # We borrow these environment variables from the caller to allow
    # easy proxy configuration.  This is impure, but a fixed-output
    # derivation like fetchurl is allowed to do so since its result is
    # by definition pure.
    "http_proxy"
    "https_proxy"
    "ftp_proxy"
    "all_proxy"
    "no_proxy"
  ];

  # To make "nix-prefetch-url" work.
  urls = [ url ];
}
"#;

const IGNORE_NULLS: &str = "__ignoreNulls";
const STRUCTURED_ATTRS: &str = "__structuredAttrs";
const USER_AGENT: &str = "mantle-nix-eval/0.1";
const MAX_FETCHURL_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Locked inputs of the flake being evaluated.
#[derive(Debug)]
pub struct FlakeInputs {
    lock: FlakeLock,
}

impl FlakeInputs {
    /// Wraps a parsed lock.
    pub const fn new(lock: FlakeLock) -> Self {
        Self { lock }
    }
}

/// Shared state of the Mantle builtins for one evaluation.
#[derive(Debug)]
pub struct EvalState {
    store: Rc<VirtualStore>,
    system: String,
    derivations: RefCell<KnownDerivations>,
    inputs: Option<FlakeInputs>,
    input_store: InputStore,
    download_dir: PathBuf,
    materialized: RefCell<BTreeSet<String>>,
}

impl EvalState {
    /// State for an evaluation targeting `system`.
    pub fn new(
        store: Rc<VirtualStore>,
        system: impl Into<String>,
        inputs: Option<FlakeInputs>,
        input_store: InputStore,
        download_dir: PathBuf,
    ) -> Self {
        Self {
            store,
            system: system.into(),
            derivations: RefCell::new(KnownDerivations::default()),
            inputs,
            input_store,
            download_dir,
            materialized: RefCell::new(BTreeSet::new()),
        }
    }

    /// The virtual store shared with [`crate::eval_io::MantleEvalIO`].
    pub fn store(&self) -> &Rc<VirtualStore> {
        &self.store
    }

    /// Derivations instantiated so far.
    pub fn derivations(&self) -> std::cell::Ref<'_, KnownDerivations> {
        self.derivations.borrow()
    }

    /// Store paths of every flake input materialized so far.
    pub fn materialized_inputs(&self) -> BTreeSet<String> {
        self.materialized.borrow().clone()
    }

    fn register_input(&self, input: &MaterializedInput) {
        self.store.register(
            &input.out_path,
            StoreObjectSource::Host(input.path.clone()),
            BTreeSet::new(),
            VirtualSourceKind::FlakeInput,
        );
        self.materialized.borrow_mut().insert(input.out_path_string());
    }

    fn register_git_tree(&self, tree: &MaterializedGitTree) {
        self.store.register(
            &tree.out_path,
            StoreObjectSource::Host(tree.path.clone()),
            BTreeSet::new(),
            VirtualSourceKind::Download,
        );
        self.materialized.borrow_mut().insert(tree.out_path.to_absolute_path());
    }

    fn fetch_lock_node(&self, lock: &FlakeLock, key: &str) -> Result<Value, ErrorKind> {
        let input = self
            .input_store
            .materialize_node(lock, key)
            .map_err(|error| ErrorKind::Abort(format!("fetching flake input '{key}': {error}")))?;
        self.register_input(&input);
        let locked = lock.node(key).and_then(|node| node.locked.as_ref());
        Ok(source_info(&input, locked))
    }

    fn fetch_flat(&self, url: &str, name: &str, sha256: [u8; 32]) -> Result<StorePath, ErrorKind> {
        let store_path = ca_store_path(name, &CAHash::Flat(NixHash::Sha256(sha256)))?;
        if self.store.contains(&store_path) {
            return Ok(store_path);
        }
        let destination = self.download_dir.join(store_path.to_basename());
        if !destination.is_file() || sha256_of(&fs::read(&destination)?) != sha256 {
            let bytes = self.download(url)?;
            if sha256_of(&bytes) != sha256 {
                return Err(ErrorKind::Abort(format!("hash mismatch in file downloaded from '{url}'")));
            }
            fs::create_dir_all(&self.download_dir)?;
            let staging = self.download_dir.join(format!(".{}.part-{}", store_path.to_basename(), std::process::id()));
            fs::write(&staging, &bytes)?;
            fs::rename(&staging, &destination)?;
        }
        self.store.register(
            &store_path,
            StoreObjectSource::Host(destination),
            BTreeSet::new(),
            VirtualSourceKind::Download,
        );
        Ok(store_path)
    }

    fn download(&self, url: &str) -> Result<Vec<u8>, ErrorKind> {
        let NetworkPolicy::Online(limits) = self.input_store.config().network else {
            return Err(ErrorKind::Abort(format!("cannot download '{url}': network access is disabled")));
        };
        let lower = url.to_ascii_lowercase();
        if !lower.starts_with("https://") && !lower.starts_with("http://") {
            return Err(ErrorKind::Abort(format!("cannot download '{url}': unsupported URL scheme")));
        }
        let agent = ureq::Agent::config_builder()
            .timeout_global(Some(limits.timeout))
            .timeout_connect(Some(limits.connect_timeout))
            .max_redirects(limits.max_redirects)
            .user_agent(USER_AGENT)
            .build()
            .new_agent();
        let mut response =
            agent.get(url).call().map_err(|error| ErrorKind::Abort(format!("downloading '{url}': {error}")))?;
        let byte_limit = limits.max_download_bytes.min(MAX_FETCHURL_BYTES);
        response
            .body_mut()
            .with_config()
            .limit(byte_limit)
            .read_to_vec()
            .map_err(|error| ErrorKind::Abort(format!("reading response from '{url}': {error}")))
    }

    /// Materializes an ad-hoc locked source (`fetchTree` / `fetchTarball`)
    /// by wrapping it in a one-node lock for [`InputStore`].
    fn fetch_locked_input(
        &self,
        locked: serde_json::Map<String, serde_json::Value>,
    ) -> Result<(MaterializedInput, FlakeLock), ErrorKind> {
        let document = serde_json::json!({
            "nodes": { "root": { "inputs": { "source": "source" } }, "source": { "locked": locked, "flake": false } },
            "root": "root",
            "version": 7,
        });
        let lock = FlakeLock::parse(&document.to_string())
            .map_err(|error| ErrorKind::Abort(format!("unsupported fetchTree arguments: {error}")))?;
        let input = self
            .input_store
            .materialize_node(&lock, "source")
            .map_err(|error| ErrorKind::Abort(format!("fetching flake input 'source': {error}")))?;
        self.register_input(&input);
        Ok((input, lock))
    }

    fn fetch_locked_attrs(&self, locked: serde_json::Map<String, serde_json::Value>) -> Result<Value, ErrorKind> {
        let (input, lock) = self.fetch_locked_input(locked)?;
        let locked = lock.node("source").and_then(|node| node.locked.as_ref());
        Ok(source_info(&input, locked))
    }
}

fn store_path_value(path: &StorePath) -> Value {
    let absolute = path.to_absolute_path();
    Value::from(NixString::new_context_from(NixContextElement::Plain(absolute.clone()).into(), absolute))
}

/// `YYYYMMDDHHMMSS` (UTC) for a Unix timestamp, as Nix's `lastModifiedDate`.
pub fn last_modified_date(seconds: u64) -> String {
    let days = seconds / 86_400;
    let rem = seconds % 86_400;
    let (hour, minute, second) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Civil-from-days (Howard Hinnant), valid for all post-1970 dates.
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!("{year:04}{month:02}{day:02}{hour:02}{minute:02}{second:02}")
}

fn source_info(input: &MaterializedInput, locked: Option<&LockedSource>) -> Value {
    let mut attrs: Vec<(&'static str, Value)> = vec![
        ("outPath", store_path_value(&input.out_path)),
        ("narHash", Value::from(input.nar_hash_sri())),
    ];
    let last_modified = input.last_modified.or_else(|| locked.and_then(|locked| locked.last_modified));
    if let Some(seconds) = last_modified {
        attrs.push(("lastModified", Value::Integer(i64::try_from(seconds).unwrap_or(i64::MAX))));
        attrs.push(("lastModifiedDate", Value::from(last_modified_date(seconds))));
    }
    let rev = input.rev.as_ref().or_else(|| locked.and_then(LockedSource::rev));
    if let Some(rev) = rev {
        attrs.push(("rev", Value::from(rev.as_str())));
        attrs.push(("shortRev", Value::from(&rev.as_str()[..7.min(rev.as_str().len())])));
    }
    if let Some(SourceSpec::Git(git)) = locked.map(|locked| &locked.spec) {
        if let Some(count) = git.rev_count {
            attrs.push(("revCount", Value::Integer(i64::try_from(count).unwrap_or(i64::MAX))));
        }
        attrs.push(("submodules", Value::Bool(git.submodules)));
    }
    Value::attrs(NixAttrs::from_iter(attrs))
}

fn git_tree_to_value(tree: &MaterializedGitTree) -> Value {
    let mut attrs: Vec<(&'static str, Value)> = vec![
        ("outPath", store_path_value(&tree.out_path)),
        ("narHash", Value::from(tree.nar_hash.to_sri())),
        ("submodules", Value::Bool(tree.submodules)),
    ];
    if let Some(rev) = &tree.rev {
        let rev_str = rev.as_str();
        attrs.push(("rev", Value::from(rev_str)));
        attrs.push(("shortRev", Value::from(&rev_str[..7.min(rev_str.len())])));
    }
    if let Some(count) = tree.rev_count {
        attrs.push(("revCount", Value::Integer(i64::try_from(count).unwrap_or(i64::MAX))));
    }
    if let Some(seconds) = tree.last_modified {
        attrs.push(("lastModified", Value::Integer(i64::try_from(seconds).unwrap_or(i64::MAX))));
        attrs.push(("lastModifiedDate", Value::from(last_modified_date(seconds))));
    }
    Value::attrs(NixAttrs::from_iter(attrs))
}

async fn strong_coerce(co: &GenCo, value: Value) -> Result<NixString, CatchableErrorKind> {
    let value = generators::request_force(co, value).await;
    generators::request_string_coerce(co, value, CoercionKind {
        strong: true,
        import_paths: true,
    })
    .await
}

async fn optional_string(co: &GenCo, attrs: &NixAttrs, key: &str) -> Result<Option<String>, ErrorKind> {
    match attrs.select(key) {
        None => Ok(None),
        Some(value) => match strong_coerce(co, value.clone()).await {
            Ok(text) => Ok(Some(text.to_str()?.to_owned())),
            Err(catchable) => Err(ErrorKind::CatchableError(catchable)),
        },
    }
}

async fn optional_bool(co: &GenCo, attrs: &NixAttrs, key: &str) -> Result<Option<bool>, ErrorKind> {
    match attrs.select(key) {
        None => Ok(None),
        Some(value) => {
            let value = generators::request_force(co, value.clone()).await;
            if let Value::Catchable(catchable) = value {
                return Err(ErrorKind::CatchableError(*catchable));
            }
            Ok(Some(value.as_bool()?))
        }
    }
}

async fn coerce_url_value(co: &GenCo, value: Value) -> Result<String, ErrorKind> {
    let value = generators::request_force(co, value).await;
    match value {
        Value::Path(path) => Ok(path.to_string_lossy().into_owned()),
        Value::String(text) => Ok(text.to_str()?.to_owned()),
        Value::Catchable(catchable) => Err(ErrorKind::CatchableError(*catchable)),
        other => match strong_coerce(co, other).await {
            Ok(text) => Ok(text.to_str()?.to_owned()),
            Err(catchable) => Err(ErrorKind::CatchableError(catchable)),
        },
    }
}

async fn parse_fetch_git_request(co: &GenCo, args: Value) -> Result<GitFetchRequest, ErrorKind> {
    let args = generators::request_force(co, args).await;
    if let Value::Attrs(attrs) = &args {
        let url_value =
            attrs.select("url").ok_or_else(|| ErrorKind::AttributeNotFound { name: "url".to_owned() })?.clone();
        let url = coerce_url_value(co, url_value).await?;
        let rev = optional_string(co, attrs, "rev")
            .await?
            .map(|raw| {
                GitRev::new(raw.to_ascii_lowercase())
                    .map_err(|error| ErrorKind::Abort(format!("invalid fetchGit rev '{raw}': {error}")))
            })
            .transpose()?;
        let git_ref = optional_string(co, attrs, "ref")
            .await?
            .map(|raw| {
                GitRef::new(raw.clone())
                    .map_err(|error| ErrorKind::Abort(format!("invalid fetchGit ref '{raw}': {error}")))
            })
            .transpose()?;
        let nar_hash = optional_string(co, attrs, "narHash")
            .await?
            .map(|raw| {
                NarHash::parse(&raw)
                    .map_err(|error| ErrorKind::InvalidHash(format!("invalid fetchGit narHash '{raw}': {error}")))
            })
            .transpose()?;
        let name = optional_string(co, attrs, "name").await?;
        let submodules = optional_bool(co, attrs, "submodules").await?.unwrap_or(false);
        let shallow = optional_bool(co, attrs, "shallow").await?.unwrap_or(false);
        let all_refs = optional_bool(co, attrs, "allRefs").await?.unwrap_or(false);
        return Ok(GitFetchRequest {
            url,
            rev,
            git_ref,
            nar_hash,
            name,
            submodules,
            shallow,
            all_refs,
        });
    }
    let url = coerce_url_value(co, args).await?;
    Ok(GitFetchRequest {
        url,
        ..GitFetchRequest::default()
    })
}

fn normalize_store_path_arg(text: &str) -> Result<(PathBuf, StorePath), ErrorKind> {
    if text.contains('\0') {
        return Err(ErrorKind::Abort(format!("path '{text}' contains a NUL byte")));
    }
    let raw = Path::new(text);
    if !raw.is_absolute() {
        return Err(ErrorKind::Abort(format!("path '{text}' must be an absolute path in the Nix store")));
    }
    let mut normalized = PathBuf::from("/");
    for component in raw.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(part) => normalized.push(part),
            Component::ParentDir => {
                return Err(ErrorKind::Abort(format!(
                    "path '{text}' must not contain parent directory traversal ('..')"
                )));
            }
            Component::Prefix(_) => {
                return Err(ErrorKind::Abort(format!("path '{text}' is not a valid Nix store path")));
            }
        }
    }
    let (base, _) = crate::eval_io::split_store_path(&normalized)
        .ok_or_else(|| ErrorKind::Abort(format!("path '{text}' is not in the Nix store")))?;
    let store_path = StorePath::from_basename(base.as_bytes())
        .map_err(|error| ErrorKind::Abort(format!("path '{text}' is not a valid store path: {error}")))?;
    Ok((normalized, store_path))
}

fn sha256_digest(text: &str) -> Result<[u8; 32], ErrorKind> {
    let spelled = if text.contains('-') || text.contains(':') {
        text.to_owned()
    } else {
        format!("sha256:{text}")
    };
    match NixHash::parse(&spelled) {
        Ok(NixHash::Sha256(digest)) => Ok(digest),
        Ok(other) => Err(ErrorKind::InvalidHash(format!("expected a sha256 hash, got {}", other.algo()))),
        Err(error) => Err(ErrorKind::InvalidHash(format!("{text}: {error}"))),
    }
}

/// `url` either directly or from an attribute set with `url`, plus optional
/// `sha256`/`hash` and `name`.
async fn fetch_arguments(co: &GenCo, args: Value) -> Result<(String, Option<String>, Option<String>), ErrorKind> {
    let args = generators::request_force(co, args).await;
    if let Value::Attrs(attrs) = &args {
        let url = optional_string(co, attrs, "url")
            .await?
            .ok_or(ErrorKind::AttributeNotFound { name: "url".to_owned() })?;
        let hash = match optional_string(co, attrs, "sha256").await? {
            Some(hash) => Some(hash),
            None => optional_string(co, attrs, "hash").await?,
        };
        let name = optional_string(co, attrs, "name").await?;
        return Ok((url, hash, name));
    }
    match strong_coerce(co, args).await {
        Ok(url) => Ok((url.to_str()?.to_owned(), None, None)),
        Err(catchable) => Err(ErrorKind::CatchableError(catchable)),
    }
}

fn url_basename(url: &str) -> String {
    url.trim_end_matches('/').rsplit('/').next().unwrap_or("source").to_owned()
}

fn virtual_node_file_type(node: &VirtualNode) -> snix_eval::FileType {
    match node {
        VirtualNode::Regular { .. } | VirtualNode::HostFile { .. } => snix_eval::FileType::Regular,
        VirtualNode::Symlink { .. } => snix_eval::FileType::Symlink,
        VirtualNode::Directory(_) => snix_eval::FileType::Directory,
    }
}

async fn eval_filter_predicate(
    co: &GenCo,
    filter: &Value,
    child_vpath: &Path,
    kind: &snix_eval::FileType,
) -> Result<Result<bool, CatchableErrorKind>, ErrorKind> {
    let keep = generators::request_force(
        co,
        generators::request_call_with(co, filter.clone(), [
            Value::from(child_vpath.to_string_lossy().as_ref()),
            Value::from(kind.to_string()),
        ])
        .await,
    )
    .await;
    if let Value::Catchable(catchable) = keep {
        return Ok(Err(*catchable));
    }
    Ok(Ok(keep.as_bool()?))
}

async fn filter_virtual_directory(
    co: &GenCo,
    root_vpath: PathBuf,
    root_children: &BTreeMap<Vec<u8>, VirtualNode>,
    filter: &Value,
) -> Result<Result<VirtualNode, CatchableErrorKind>, ErrorKind> {
    struct TreeFrame<'a> {
        virtual_dir: PathBuf,
        remaining_desc: Vec<(&'a Vec<u8>, &'a VirtualNode)>,
        built: BTreeMap<Vec<u8>, VirtualNode>,
        entry_name: Option<Vec<u8>>,
    }

    let mut frames = vec![TreeFrame {
        virtual_dir: root_vpath,
        remaining_desc: root_children.iter().rev().collect(),
        built: BTreeMap::new(),
        entry_name: None,
    }];
    while let Some(frame) = frames.last_mut() {
        if let Some((name, child_node)) = frame.remaining_desc.pop() {
            let child_vpath = frame.virtual_dir.join(name.to_str_lossy().as_ref());
            let kind = virtual_node_file_type(child_node);
            let keep = match eval_filter_predicate(co, filter, &child_vpath, &kind).await? {
                Ok(keep) => keep,
                Err(catchable) => return Ok(Err(catchable)),
            };
            if !keep {
                continue;
            }
            match child_node {
                VirtualNode::Directory(sub_children) => {
                    frames.push(TreeFrame {
                        virtual_dir: child_vpath,
                        remaining_desc: sub_children.iter().rev().collect(),
                        built: BTreeMap::new(),
                        entry_name: Some(name.clone()),
                    });
                }
                _ => {
                    frame.built.insert(name.clone(), child_node.clone());
                }
            }
        } else {
            let finished = frames.pop().ok_or_else(|| ErrorKind::Abort("filter stack underflow".to_owned()))?;
            let dir_node = VirtualNode::Directory(finished.built);
            if let (Some(parent), Some(entry_name)) = (frames.last_mut(), finished.entry_name) {
                parent.built.insert(entry_name, dir_node);
            } else {
                return Ok(Ok(dir_node));
            }
        }
    }
    Ok(Ok(VirtualNode::empty_directory()))
}

fn read_host_entries_desc(host_dir: &Path) -> io::Result<Vec<(Vec<u8>, snix_eval::FileType)>> {
    let mut entries: Vec<(Vec<u8>, snix_eval::FileType)> = fs::read_dir(host_dir)?
        .map(|entry| {
            let entry = entry?;
            Ok((entry.file_name().into_encoded_bytes(), snix_eval::FileType::from(entry.file_type()?)))
        })
        .collect::<io::Result<_>>()?;
    // Descending order so `Vec::pop()` yields ascending byte order (matching Nix).
    entries.sort_by(|left, right| right.0.cmp(&left.0));
    Ok(entries)
}

async fn filter_host_directory(
    co: &GenCo,
    root_vpath: PathBuf,
    root_host: PathBuf,
    filter: &Value,
) -> Result<Result<VirtualNode, CatchableErrorKind>, ErrorKind> {
    struct HostFrame {
        virtual_dir: PathBuf,
        host_dir: PathBuf,
        remaining_desc: Vec<(Vec<u8>, snix_eval::FileType)>,
        built: BTreeMap<Vec<u8>, VirtualNode>,
        entry_name: Option<Vec<u8>>,
    }

    let mut frames = vec![HostFrame {
        virtual_dir: root_vpath,
        remaining_desc: read_host_entries_desc(&root_host)?,
        host_dir: root_host,
        built: BTreeMap::new(),
        entry_name: None,
    }];
    while let Some(frame) = frames.last_mut() {
        if let Some((name, kind)) = frame.remaining_desc.pop() {
            let name_lossy = name.to_str_lossy();
            let child_vpath = frame.virtual_dir.join(name_lossy.as_ref());
            let keep = match eval_filter_predicate(co, filter, &child_vpath, &kind).await? {
                Ok(keep) => keep,
                Err(catchable) => return Ok(Err(catchable)),
            };
            if !keep {
                continue;
            }
            let child_host = frame.host_dir.join(name_lossy.as_ref());
            match kind {
                snix_eval::FileType::Directory => {
                    let entries = read_host_entries_desc(&child_host)?;
                    frames.push(HostFrame {
                        virtual_dir: child_vpath,
                        host_dir: child_host,
                        remaining_desc: entries,
                        built: BTreeMap::new(),
                        entry_name: Some(name),
                    });
                }
                _ => {
                    let node = VirtualNode::from_host_path_lazy(&child_host).map_err(io::Error::other)?;
                    frame.built.insert(name, node);
                }
            }
        } else {
            let finished = frames.pop().ok_or_else(|| ErrorKind::Abort("filter stack underflow".to_owned()))?;
            let dir_node = VirtualNode::Directory(finished.built);
            if let (Some(parent), Some(entry_name)) = (frames.last_mut(), finished.entry_name) {
                parent.built.insert(entry_name, dir_node);
            } else {
                return Ok(Ok(dir_node));
            }
        }
    }
    Ok(Ok(VirtualNode::empty_directory()))
}

/// Walks `root` (following a top-level symlink, matching Nix) asking the Nix
/// `filter` about every entry in ascending DFS order and returns the kept tree.
/// Excluded directories are not descended into.
async fn filtered_tree(
    store: &VirtualStore,
    co: &GenCo,
    root: &Path,
    filter: &Value,
) -> Result<Result<VirtualNode, CatchableErrorKind>, ErrorKind> {
    let (vpath, resolved) = store.resolve_with_path(root, FinalSymlink::Follow)?;
    match resolved {
        Resolved::Tree {
            root: tree_root,
            components,
        } => {
            let Some(node) = tree_root.lookup(&components) else {
                return Err(ErrorKind::from(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("{}: no such file", root.display()),
                )));
            };
            match node {
                VirtualNode::Directory(children) => filter_virtual_directory(co, vpath, children, filter).await,
                other => Ok(Ok(other.clone())),
            }
        }
        Resolved::Host(host) => {
            let meta = fs::symlink_metadata(&host)?;
            if !meta.is_dir() {
                return Ok(Ok(VirtualNode::from_host_path_lazy(&host).map_err(io::Error::other)?));
            }
            filter_host_directory(co, vpath, host, filter).await
        }
        Resolved::CorePkgsDir => {
            let mut root_children = BTreeMap::new();
            root_children.insert(b"fetchurl.nix".to_vec(), VirtualNode::text(FETCHURL_NIX.as_bytes().to_vec()));
            filter_virtual_directory(co, vpath, &root_children, filter).await
        }
        Resolved::CorePkgsFile(text) => Ok(Ok(VirtualNode::text(text.as_bytes().to_vec()))),
    }
}

/// Shared body of `builtins.path` and `builtins.filterSource`.
async fn import_with_options(
    state: &EvalState,
    co: &GenCo,
    path: PathBuf,
    name: Option<String>,
    filter: Option<&Value>,
    method: ContentAddressMethod,
    expected_sha256: Option<[u8; 32]>,
) -> Result<Value, ErrorKind> {
    let store = state.store();
    let normalized = normalize_virtual_path(&path);
    let name = match name {
        Some(name) => name,
        None => normalized
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .ok_or_else(|| ErrorKind::Abort(format!("cannot derive a store name from {}", path.display())))?,
    };
    let store_path = match (filter, method) {
        (None, ContentAddressMethod::Nar) => {
            store.import_path_with_mode(&normalized, Some(&name), FinalSymlink::Follow)?
        }
        (Some(filter), ContentAddressMethod::Nar) => {
            let tree = match filtered_tree(store, co, &normalized, filter).await? {
                Ok(tree) => tree,
                Err(catchable) => return Ok(catchable.into()),
            };
            store.add_tree(&name, tree)?
        }
        (_, ContentAddressMethod::Flat) => {
            store.add_flat_file(&name, store.read_node_with_mode(&normalized, FinalSymlink::Follow)?)?
        }
        (_, ContentAddressMethod::Text | ContentAddressMethod::Git) => {
            return Err(ErrorKind::NotImplemented("text or git ingestion in builtins.path"));
        }
    };
    if let Some(expected) = expected_sha256 {
        let expected_path = match method {
            ContentAddressMethod::Flat => ca_store_path(&name, &CAHash::Flat(NixHash::Sha256(expected)))?,
            _ => nar_store_path(&name, expected)?,
        };
        if expected_path != store_path {
            return Err(ErrorKind::Abort(format!(
                "hash mismatch importing path '{}': expected {}, got {}",
                path.display(),
                expected_path.to_absolute_path(),
                store_path.to_absolute_path()
            )));
        }
    }
    Ok(store_path_value(&store_path))
}

#[builtins(state = "Rc<EvalState>")]
mod derivation_builtins {
    use nix_derivation::store_path::hash_placeholder;
    use snix_eval::generators::Gen;

    use super::*;

    #[builtin("placeholder")]
    async fn builtin_placeholder(co: GenCo, output: Value) -> Result<Value, ErrorKind> {
        if output.is_catchable() {
            return Ok(output);
        }
        let output = output.to_str().context("evaluating the output name of builtins.placeholder")?;
        Ok(Value::from(hash_placeholder(output.to_str()?)))
    }

    /// Strictly instantiates a derivation from its attribute set.
    #[builtin("derivationStrict")]
    async fn builtin_derivation_strict(state: Rc<EvalState>, co: GenCo, input: Value) -> Result<Value, ErrorKind> {
        if input.is_catchable() {
            return Ok(input);
        }
        let input = input.to_attrs()?;
        let name = generators::request_force(&co, input.select_required("name")?.clone()).await;
        if name.is_catchable() {
            return Ok(name);
        }
        let name = name.to_str().context("determining derivation name")?;
        if name.is_empty() {
            return Err(ErrorKind::Abort("derivation has empty name".to_owned()));
        }
        let mut spec = DerivationSpec {
            name: name.to_str()?.to_owned(),
            outputs: vec!["out".to_owned()],
            ..DerivationSpec::default()
        };
        let ignore_nulls = match input.select(IGNORE_NULLS) {
            Some(flag) => {
                let forced = generators::request_force(&co, flag.clone()).await;
                if forced.is_catchable() {
                    return Ok(forced);
                }
                forced.as_bool()?
            }
            None => false,
        };
        spec.structured = match input.select(STRUCTURED_ATTRS) {
            Some(flag) => {
                let forced = generators::request_force(&co, flag.clone()).await;
                if forced.is_catchable() {
                    return Ok(forced);
                }
                forced.as_bool()?.then(BTreeMap::new)
            }
            None => None,
        };

        let mut hash_attrs = FixedOutputAttrs::default();
        for (arg_name, arg_value) in input.into_iter_sorted() {
            let arg_name = arg_name.to_str()?.to_owned();
            let value = generators::request_force(&co, arg_value).await;
            if ignore_nulls && matches!(value, Value::Null) {
                continue;
            }
            if let Some(catchable) = collect_derivation_arg(&co, &mut spec, &mut hash_attrs, arg_name, value).await? {
                return Ok(catchable);
            }
        }

        spec.fixed_output = fixed_output_content_address(
            hash_attrs.hash.as_deref(),
            hash_attrs.algo.as_deref(),
            hash_attrs.mode.as_deref(),
        )?;

        let paths = state.derivations.borrow_mut().instantiate(spec, state.store())?;
        Ok(instantiated_paths_to_value(paths))
    }
}

#[derive(Default)]
struct FixedOutputAttrs {
    hash: Option<String>,
    algo: Option<String>,
    mode: Option<String>,
}

impl FixedOutputAttrs {
    fn record(&mut self, key: &str, text: &str) {
        match key {
            "outputHash" => self.hash = Some(text.to_owned()),
            "outputHashAlgo" => self.algo = Some(text.to_owned()),
            "outputHashMode" => self.mode = Some(text.to_owned()),
            _ => {}
        }
    }

    fn is_hash_attr(key: &str) -> bool {
        matches!(key, "outputHash" | "outputHashAlgo" | "outputHashMode")
    }
}

async fn collect_derivation_arg(
    co: &GenCo,
    spec: &mut DerivationSpec,
    hash_attrs: &mut FixedOutputAttrs,
    arg_name: String,
    value: Value,
) -> Result<Option<Value>, ErrorKind> {
    match arg_name.as_str() {
        IGNORE_NULLS => return Ok(None),
        STRUCTURED_ATTRS if spec.structured.is_some() => return Ok(None),
        "__contentAddressed" | "__impure" if value.as_bool().unwrap_or(false) => {
            return Err(ErrorKind::NotImplemented("content-addressed and impure derivations"));
        }
        "args" => {
            for arg in value.to_list()? {
                match strong_coerce(co, arg).await {
                    Ok(arg) => {
                        spec.context.mimic(&arg);
                        spec.arguments.push(arg.to_str()?.to_owned());
                    }
                    Err(cek) => return Ok(Some(Value::Catchable(Box::new(cek)))),
                }
            }
        }
        "outputs" => return collect_derivation_outputs(co, spec, arg_name, value).await,
        _ => return collect_derivation_attr(co, spec, hash_attrs, arg_name, value).await,
    }
    Ok(None)
}

async fn collect_derivation_outputs(
    co: &GenCo,
    spec: &mut DerivationSpec,
    arg_name: String,
    value: Value,
) -> Result<Option<Value>, ErrorKind> {
    if value.is_catchable() {
        return Ok(Some(value));
    }
    let outputs = value.to_list().context("looking at the `outputs` parameter of the derivation")?;
    spec.outputs.clear();
    for output in outputs {
        let output = generators::request_force(co, output).await;
        if output.is_catchable() {
            return Ok(Some(output));
        }
        let output = output.to_str().context("determining output name")?;
        spec.context.mimic(&output);
        let output = output.to_str()?.to_owned();
        if spec.outputs.contains(&output) {
            return Err(ErrorKind::Abort(format!("duplicate derivation output '{output}'")));
        }
        spec.outputs.push(output);
    }
    match spec.structured.as_mut() {
        Some(structured) => {
            structured.insert(arg_name, spec.outputs.clone().into());
        }
        None => {
            spec.environment.insert(arg_name, spec.outputs.join(" ").into_bytes());
        }
    }
    Ok(None)
}

async fn collect_derivation_attr(
    co: &GenCo,
    spec: &mut DerivationSpec,
    hash_attrs: &mut FixedOutputAttrs,
    arg_name: String,
    value: Value,
) -> Result<Option<Value>, ErrorKind> {
    if spec.structured.is_some() {
        if value.is_catchable() {
            return Ok(Some(value));
        }
        if FixedOutputAttrs::is_hash_attr(&arg_name) {
            let text = value.to_str().context("evaluating fixed-output derivation attribute")?;
            hash_attrs.record(&arg_name, text.to_str()?);
        }
        let (json, context) = match value.clone().into_contextful_json(co).await {
            Ok(pair) => pair,
            Err(ErrorKind::CatchableError(cek)) => return Ok(Some(Value::Catchable(Box::new(cek)))),
            Err(other) => return Err(other),
        };
        spec.context.extend(context);
        if matches!(arg_name.as_str(), "builder" | "system") {
            match strong_coerce(co, value).await {
                Ok(text) => assign_builder_or_system(spec, &arg_name, text.to_str()?),
                Err(cek) => return Ok(Some(Value::Catchable(Box::new(cek)))),
            }
        }
        if let Some(structured) = spec.structured.as_mut() {
            structured.insert(arg_name, json);
        }
    } else {
        match strong_coerce(co, value).await {
            Ok(text) => {
                spec.context.mimic(&text);
                if matches!(arg_name.as_str(), "builder" | "system") {
                    assign_builder_or_system(spec, &arg_name, text.to_str()?);
                } else if FixedOutputAttrs::is_hash_attr(&arg_name) {
                    hash_attrs.record(&arg_name, text.to_str()?);
                }
                spec.environment.insert(arg_name, text.as_bytes().to_vec());
            }
            Err(cek) => return Ok(Some(Value::Catchable(Box::new(cek)))),
        }
    }
    Ok(None)
}

fn instantiated_paths_to_value(paths: crate::derivation::InstantiatedPaths) -> Value {
    let drv_path = paths.drv_path.to_absolute_path();
    let mut attrs: Vec<(String, Value)> = paths
        .outputs
        .into_iter()
        .map(|(output, path)| {
            let context = NixContextElement::Single {
                name: output.clone(),
                derivation: drv_path.clone(),
            };
            (output, Value::from(NixString::new_context_from(context.into(), path.to_absolute_path())))
        })
        .collect();
    attrs.push((
        "drvPath".to_owned(),
        Value::from(NixString::new_context_from(NixContextElement::Derivation(drv_path.clone()).into(), drv_path)),
    ));
    Value::attrs(NixAttrs::from_iter(attrs))
}

fn assign_builder_or_system(spec: &mut DerivationSpec, arg_name: &str, text: &str) {
    match arg_name {
        "builder" => text.clone_into(&mut spec.builder),
        "system" => text.clone_into(&mut spec.system),
        _ => {}
    }
}

#[builtins(state = "Rc<EvalState>")]
mod import_builtins {
    use snix_eval::builtins::coerce_value_to_path;
    use snix_eval::generators::Gen;

    use super::*;

    #[builtin("toFile")]
    async fn builtin_to_file(state: Rc<EvalState>, co: GenCo, name: Value, content: Value) -> Result<Value, ErrorKind> {
        if name.is_catchable() {
            return Ok(name);
        }
        if content.is_catchable() {
            return Ok(content);
        }
        let name = name.to_str().context("evaluating the `name` parameter of builtins.toFile")?;
        let content = content.to_contextful_str().context("evaluating the `content` parameter of builtins.toFile")?;
        if content.iter_ctx_derivation().count() > 0 || content.iter_ctx_single_outputs().count() > 0 {
            return Err(ErrorKind::UnexpectedContext);
        }
        let references: BTreeSet<String> = content.iter_ctx_plain().map(str::to_owned).collect();
        let store_path = state.store().add_text(name.to_str()?, content.as_bytes(), references)?;
        Ok(store_path_value(&store_path))
    }

    #[builtin("path")]
    async fn builtin_path(state: Rc<EvalState>, co: GenCo, args: Value) -> Result<Value, ErrorKind> {
        if args.is_catchable() {
            return Ok(args);
        }
        let args = args.to_attrs()?;
        let path = match coerce_value_to_path(&co, args.select_required("path")?.clone()).await? {
            Ok(path) => path,
            Err(catchable) => return Ok(catchable.into()),
        };
        let recursive = match args.select("recursive") {
            Some(flag) => {
                let forced = generators::request_force(&co, flag.clone()).await;
                if forced.is_catchable() {
                    return Ok(forced);
                }
                forced.as_bool()?
            }
            None => true,
        };
        let method = if recursive {
            ContentAddressMethod::Nar
        } else {
            ContentAddressMethod::Flat
        };
        let name = optional_string(&co, &args, "name").await?;
        let expected = optional_string(&co, &args, "sha256").await?.map(|hash| sha256_digest(&hash)).transpose()?;
        let filter = match args.select("filter") {
            Some(filter) => {
                let forced = generators::request_force(&co, filter.clone()).await;
                if forced.is_catchable() {
                    return Ok(forced);
                }
                Some(forced)
            }
            None => None,
        };
        import_with_options(&state, &co, path, name, filter.as_ref(), method, expected).await
    }

    #[builtin("filterSource")]
    async fn builtin_filter_source(
        state: Rc<EvalState>,
        co: GenCo,
        #[lazy] filter: Value,
        path: Value,
    ) -> Result<Value, ErrorKind> {
        let path = match coerce_value_to_path(&co, path).await? {
            Ok(path) => path,
            Err(catchable) => return Ok(catchable.into()),
        };
        let filter = generators::request_force(&co, filter).await;
        if filter.is_catchable() {
            return Ok(filter);
        }
        import_with_options(&state, &co, path, None, Some(&filter), ContentAddressMethod::Nar, None).await
    }

    #[builtin("storePath")]
    async fn builtin_store_path(state: Rc<EvalState>, co: GenCo, path: Value) -> Result<Value, ErrorKind> {
        if path.is_catchable() {
            return Ok(path);
        }
        let text = match &path {
            Value::String(text) => text.to_str()?.to_owned(),
            Value::Path(path) => path.to_string_lossy().into_owned(),
            _ => {
                return Err(ErrorKind::TypeError {
                    expected: "string or path",
                    actual: path.type_of(),
                });
            }
        };
        let (canonical_path, store_path) = normalize_store_path_arg(&text)?;
        if !state.store().contains(&store_path) || !state.store().exists(&canonical_path)? {
            return Err(ErrorKind::IO {
                path: Some(canonical_path),
                error: Rc::new(io::ErrorKind::NotFound.into()),
            });
        }
        let canonical_text = canonical_path.to_string_lossy().into_owned();
        let context: NixContext = NixContextElement::Plain(store_path.to_absolute_path()).into();
        Ok(Value::from(NixString::new_context_from(context, canonical_text)))
    }
}

#[builtins(state = "Rc<EvalState>")]
mod fetch_builtins {
    use snix_eval::generators::Gen;

    use super::*;

    /// Materializes node `key` of the evaluated flake's lock file.
    #[builtin("__mantleFetchNode")]
    async fn builtin_fetch_node(state: Rc<EvalState>, co: GenCo, key: Value) -> Result<Value, ErrorKind> {
        let key = key.to_str()?;
        let inputs = state
            .inputs
            .as_ref()
            .ok_or_else(|| ErrorKind::Abort("no flake.lock is loaded for this evaluation".into()))?;
        state.fetch_lock_node(&inputs.lock, key.to_str()?)
    }

    #[builtin("fetchTree")]
    async fn builtin_fetch_tree(state: Rc<EvalState>, co: GenCo, args: Value) -> Result<Value, ErrorKind> {
        let attrs = args.to_attrs().context("fetchTree expects a locked attribute set")?;
        let mut locked = serde_json::Map::new();
        for (key, value) in attrs.into_iter_sorted() {
            let value = generators::request_force(&co, value).await;
            let json = match value {
                Value::String(text) => serde_json::Value::from(text.to_str()?),
                Value::Integer(number) => serde_json::Value::from(number),
                Value::Bool(flag) => serde_json::Value::from(flag),
                Value::Catchable(catchable) => return Ok(Value::Catchable(catchable)),
                other => {
                    return Err(ErrorKind::TypeError {
                        expected: "string, integer, or boolean fetchTree attribute",
                        actual: other.type_of(),
                    });
                }
            };
            locked.insert(key.to_str()?.to_owned(), json);
        }
        if !locked.contains_key("narHash") {
            return Err(ErrorKind::Abort("fetchTree requires a locked input (with narHash) in pure evaluation".into()));
        }
        state.fetch_locked_attrs(locked)
    }

    #[builtin("fetchTarball")]
    async fn builtin_fetch_tarball(state: Rc<EvalState>, co: GenCo, args: Value) -> Result<Value, ErrorKind> {
        let (url, hash, name) = fetch_arguments(&co, args).await?;
        let hash =
            hash.ok_or_else(|| ErrorKind::Abort(format!("fetchTarball of '{url}' needs a hash in pure mode")))?;
        let digest = sha256_digest(&hash)?;
        let mut locked = serde_json::Map::new();
        locked.insert("type".into(), "tarball".into());
        locked.insert("url".into(), url.into());
        locked.insert("narHash".into(), NixHash::Sha256(digest).to_sri_string().into());
        let (input, _) = state.fetch_locked_input(locked)?;
        match name.as_deref() {
            None | Some("source") => Ok(store_path_value(&input.out_path)),
            Some(custom_name) => {
                // `input.path` was already NAR-verified against `digest`; register the
                // renamed store path directly without re-hashing the unpacked archive.
                let named_path = nar_store_path(custom_name, digest)?;
                state.store().register(
                    &named_path,
                    StoreObjectSource::Host(input.path),
                    BTreeSet::new(),
                    VirtualSourceKind::Download,
                );
                Ok(store_path_value(&named_path))
            }
        }
    }

    #[builtin("fetchurl")]
    async fn builtin_fetchurl(state: Rc<EvalState>, co: GenCo, args: Value) -> Result<Value, ErrorKind> {
        let (url, hash, name) = fetch_arguments(&co, args).await?;
        let hash = hash.ok_or_else(|| ErrorKind::Abort(format!("fetchurl of '{url}' needs a hash in pure mode")))?;
        let name = name.unwrap_or_else(|| url_basename(&url));
        let store_path = state.fetch_flat(&url, &name, sha256_digest(&hash)?)?;
        Ok(store_path_value(&store_path))
    }

    #[builtin("parseFlakeRef")]
    async fn builtin_parse_flake_ref(co: GenCo, input: Value) -> Result<Value, ErrorKind> {
        if input.is_catchable() {
            return Ok(input);
        }
        let raw = input.to_str().context("evaluating the argument to builtins.parseFlakeRef")?;
        let parsed: nix_compat::flakeref::FlakeRef = raw
            .to_str()?
            .parse()
            .map_err(|error| ErrorKind::Abort(format!("invalid flake reference '{}': {error}", raw.to_str_lossy())))?;
        Ok(flake_ref_to_value(parsed))
    }

    #[builtin("fetchGit")]
    async fn builtin_fetch_git(state: Rc<EvalState>, co: GenCo, args: Value) -> Result<Value, ErrorKind> {
        let args = generators::request_force(&co, args).await;
        if args.is_catchable() {
            return Ok(args);
        }
        let request = parse_fetch_git_request(&co, args).await?;
        if state.inputs.is_some() && request.rev.is_none() && request.nar_hash.is_none() {
            return Err(ErrorKind::Abort(format!(
                "fetchGit of '{}' requires 'rev' or 'narHash' in pure flake evaluation",
                request.url
            )));
        }
        let tree = state
            .input_store
            .fetch_git_tree(&request)
            .map_err(|error| ErrorKind::Abort(format!("fetching git tree '{}': {error}", request.url)))?;
        state.register_git_tree(&tree);
        Ok(git_tree_to_value(&tree))
    }

    #[builtin("getFlake")]
    async fn builtin_get_flake(co: GenCo, args: Value) -> Result<Value, ErrorKind> {
        drop(args);
        Err(ErrorKind::NotImplemented("builtins.getFlake"))
    }
}

fn push_opt_str(attrs: &mut Vec<(&'static str, Value)>, key: &'static str, value: Option<String>) {
    if let Some(value) = value {
        attrs.push((key, Value::from(value)));
    }
}

fn push_opt_u64(attrs: &mut Vec<(&'static str, Value)>, key: &'static str, value: Option<u64>) {
    if let Some(value) = value {
        attrs.push((key, Value::Integer(i64::try_from(value).unwrap_or(i64::MAX))));
    }
}

fn push_forge_attrs(
    attrs: &mut Vec<(&'static str, Value)>,
    kind: &'static str,
    owner: String,
    repo: String,
    host: Option<String>,
    git_ref: Option<String>,
    rev: Option<String>,
) {
    attrs.push(("type", Value::from(kind)));
    attrs.push(("owner", Value::from(owner)));
    attrs.push(("repo", Value::from(repo)));
    push_opt_str(attrs, "host", host);
    push_opt_str(attrs, "ref", git_ref);
    push_opt_str(attrs, "rev", rev);
}

fn push_common_ref_meta(
    attrs: &mut Vec<(&'static str, Value)>,
    last_modified: Option<u64>,
    nar_hash: Option<String>,
    rev: Option<String>,
    rev_count: Option<u64>,
) {
    push_opt_u64(attrs, "lastModified", last_modified);
    push_opt_str(attrs, "narHash", nar_hash);
    push_opt_str(attrs, "rev", rev);
    push_opt_u64(attrs, "revCount", rev_count);
}

fn push_git_ref_attrs(
    attrs: &mut Vec<(&'static str, Value)>,
    url: &str,
    git_ref: Option<String>,
    rev: Option<String>,
    flags: [(&'static str, bool); 3],
) {
    attrs.push(("type", Value::from("git")));
    attrs.push(("url", Value::from(url)));
    push_opt_str(attrs, "ref", git_ref);
    push_opt_str(attrs, "rev", rev);
    for (key, enabled) in flags {
        if enabled {
            attrs.push((key, Value::Bool(true)));
        }
    }
}

fn try_push_forge_ref(
    attrs: &mut Vec<(&'static str, Value)>,
    parsed: nix_compat::flakeref::FlakeRef,
) -> Option<nix_compat::flakeref::FlakeRef> {
    use nix_compat::flakeref::FlakeRef;
    match parsed {
        FlakeRef::GitHub {
            owner,
            repo,
            host,
            r#ref,
            rev,
            ..
        } => push_forge_attrs(attrs, "github", owner, repo, host, r#ref, rev),
        FlakeRef::GitLab {
            owner,
            repo,
            host,
            r#ref,
            rev,
            ..
        } => push_forge_attrs(attrs, "gitlab", owner, repo, host, r#ref, rev),
        FlakeRef::SourceHut {
            owner,
            repo,
            host,
            r#ref,
            rev,
            ..
        } => push_forge_attrs(attrs, "sourcehut", owner, repo, host, r#ref, rev),
        other => return Some(other),
    }
    None
}

fn flake_ref_to_value(parsed: nix_compat::flakeref::FlakeRef) -> Value {
    use nix_compat::flakeref::FlakeRef;
    let mut attrs: Vec<(&'static str, Value)> = Vec::new();
    let Some(remaining) = try_push_forge_ref(&mut attrs, parsed) else {
        return Value::attrs(NixAttrs::from_iter(attrs));
    };
    match remaining {
        FlakeRef::Indirect { id, r#ref, rev } => {
            attrs.extend([("type", Value::from("indirect")), ("id", Value::from(id))]);
            push_opt_str(&mut attrs, "ref", r#ref);
            push_opt_str(&mut attrs, "rev", rev);
        }
        FlakeRef::Path {
            path,
            last_modified,
            nar_hash,
            rev,
            rev_count,
        } => {
            attrs.extend([
                ("type", Value::from("path")),
                ("path", Value::from(path.to_string_lossy().as_ref())),
            ]);
            push_common_ref_meta(&mut attrs, last_modified, nar_hash, rev, rev_count);
        }
        FlakeRef::File {
            url,
            last_modified,
            nar_hash,
            rev,
            rev_count,
        } => {
            attrs.extend([("type", Value::from("file")), ("url", Value::from(url.as_str()))]);
            push_common_ref_meta(&mut attrs, last_modified, nar_hash, rev, rev_count);
        }
        FlakeRef::Tarball {
            url,
            last_modified,
            nar_hash,
            rev,
            rev_count,
        } => {
            attrs.extend([("type", Value::from("tarball")), ("url", Value::from(url.as_str()))]);
            push_common_ref_meta(&mut attrs, last_modified, nar_hash, rev, rev_count);
        }
        FlakeRef::Git {
            url,
            r#ref,
            rev,
            shallow,
            submodules,
            all_refs,
            ..
        } => {
            let flags = [("shallow", shallow), ("submodules", submodules), ("allRefs", all_refs)];
            push_git_ref_attrs(&mut attrs, url.as_str(), r#ref, rev, flags);
        }
        FlakeRef::Mercurial { r#ref, rev } => {
            attrs.push(("type", Value::from("mercurial")));
            push_opt_str(&mut attrs, "ref", r#ref);
            push_opt_str(&mut attrs, "rev", rev);
        }
        _ => attrs.push(("type", Value::from("unknown"))),
    }
    Value::attrs(NixAttrs::from_iter(attrs))
}

/// All Mantle builtins for one evaluation, ready for
/// `EvaluationBuilder::add_builtins` (after snix-eval's defaults).
///
/// Includes snix-eval's IO builtins (`readFile`, `pathExists`, ...) minus
/// `currentTime`, which pure evaluation does not provide.
pub fn mantle_builtins(state: Rc<EvalState>) -> Vec<(&'static str, Value)> {
    let mut all: Vec<(&'static str, Value)> = snix_eval::builtins::impure_builtins()
        .into_iter()
        .filter(|(name, _)| *name != "currentTime")
        .collect();
    all.push(("currentSystem", Value::from(state.system.as_str())));
    all.extend(derivation_builtins::builtins(Rc::clone(&state)));
    all.extend(import_builtins::builtins(Rc::clone(&state)));
    all.extend(fetch_builtins::builtins(state));
    all
}

#[cfg(test)]
mod tests {
    use snix_eval::EvalIO;
    use snix_eval::Evaluation;

    use super::*;
    use crate::eval_io::CORE_PKGS_NIX_PATH;
    use crate::eval_io::EnvPolicy;
    use crate::eval_io::MantleEvalIO;
    use crate::input_store::InputStoreConfig;

    /// Goldens recorded with `nix eval --json --file` (Nix 2.3x).
    const GOLDEN_EXPR: &str = r#"
let
  a = derivation { name = "foo"; builder = "/bin/sh"; system = "x86_64-linux"; };
  f = derivation { name = "fod"; builder = "/bin/sh"; system = "x86_64-linux"; outputHashMode = "recursive"; outputHashAlgo = "sha256"; outputHash = "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU="; };
  t = builtins.toFile "hello.txt" "hello world";
  t2 = builtins.toFile "ref.txt" "see ${t}";
  b = derivation { name = "bar"; builder = "/bin/sh"; system = "x86_64-linux"; outputs = [ "out" "dev" ]; args = [ "-c" "${a} ${f} ${t2}" ]; flag = true; off = false; nothing = null; n = 3; l = [ 1 "x" null [ ] true ]; p = builtins.placeholder "dev"; };
  s = derivation { name = "sa"; builder = "/bin/sh"; system = "x86_64-linux"; __structuredAttrs = true; deps = [ a b.dev ]; x = { y = 1; z = [ true null "s" ]; }; };
  d = derivation { name = "deep"; builder = "/bin/sh"; system = "x86_64-linux"; graph = b.drvPath; };
  i = derivation { name = "nulls"; builder = "/bin/sh"; system = "x86_64-linux"; __ignoreNulls = true; gone = null; kept = "k"; };
in builtins.concatStringsSep "\n" [ a.drvPath a.outPath b.drvPath b.dev s.drvPath d.drvPath f.drvPath f.outPath t t2 i.drvPath ]
"#;

    const GOLDEN_PATHS: [&str; 11] = [
        "/nix/store/9d794zbx10n43fa6zaqf33pfymdrm4r2-foo.drv",
        "/nix/store/xpcvxsx5sw4rbq666blz6sxqlmsqphmr-foo",
        "/nix/store/89146jsfyh32akff9avpbbf2q1nkcd6y-bar.drv",
        "/nix/store/9yjwmwkz2pgfxwj57gm6xs61ixdg2dh5-bar-dev",
        "/nix/store/pps2dlbcmi6z9py8x1rvazzg4p217xvh-sa.drv",
        "/nix/store/c9rpp6vqg7prkx3w9n147v1m3vmzf08h-deep.drv",
        "/nix/store/y1qmnjgc7axb7n0wv7qsv0qdc3dsry5v-fod.drv",
        "/nix/store/awyplyl8y8yhm3g2ds39a7lg4w2x98lk-fod",
        "/nix/store/m6wswa7yn6x5gi6gdq7x1fqlwmlhfja9-hello.txt",
        "/nix/store/4s5vjxnsrkkj70kj2c4fmnda20xr3xjy-ref.txt",
        "/nix/store/x3ssg3zs2jvm8znfag2ikv3lq1xmacds-nulls.drv",
    ];

    fn evaluate_string(code: &str) -> String {
        let scratch = std::env::temp_dir().join(format!("mantle-nix-eval-unit-{}", std::process::id()));
        let mut config = InputStoreConfig::new(scratch.join("inputs"), &scratch);
        config.network = NetworkPolicy::Offline;
        config.local_store_dir = None;
        let store = Rc::new(VirtualStore::new(None, None));
        let state = Rc::new(EvalState::new(
            Rc::clone(&store),
            "x86_64-linux",
            None,
            InputStore::new(config).expect("input store"),
            scratch.join("downloads"),
        ));
        let io: Rc<dyn EvalIO> = Rc::new(MantleEvalIO::new(store, EnvPolicy::Pure));
        let result = Evaluation::builder(io)
            .enable_import()
            .add_builtins(mantle_builtins(state))
            .add_src_builtin("derivation", DERIVATION_NIX)
            .nix_path(Some(CORE_PKGS_NIX_PATH.to_owned()))
            .build()
            .evaluate(code, None);
        let messages: Vec<String> = result.errors.iter().map(|error| error.fancy_format_str()).collect();
        assert!(messages.is_empty(), "evaluation failed: {}", messages.join("\n"));
        match result.value {
            Some(Value::String(text)) => text.to_str().expect("utf-8").to_owned(),
            other => panic!("expected a string, got {other:?}"),
        }
    }

    #[test]
    fn derivations_match_nix_goldens() {
        let produced = evaluate_string(GOLDEN_EXPR);
        let produced: Vec<&str> = produced.lines().collect();
        assert_eq!(produced, GOLDEN_PATHS);
    }

    #[test]
    fn corepkgs_fetchurl_and_pure_builtins_evaluate() {
        let out = evaluate_string(
            r#"let f = import <nix/fetchurl.nix> { url = "https://example.org/x.tar.gz"; sha256 = "0mdqa9w1p6cmli6976v4wi0sw9r4p5prkj7lzfd1877wk11c9c73"; };
               in "${builtins.currentSystem} ${builtins.storeDir} ${builtins.getEnv "HOME"}|${f.drvPath}""#,
        );
        let (head, drv) = out.split_once('|').expect("separator");
        assert_eq!(head, "x86_64-linux /nix/store ");
        assert!(drv.ends_with("-x.tar.gz.drv"), "{drv}");
    }

    #[test]
    fn parse_flake_ref_handles_github_and_path() {
        let json = evaluate_string(
            r#"builtins.toJSON [ (builtins.parseFlakeRef "github:NixOS/nixpkgs/nixos-unstable") (builtins.parseFlakeRef "path:/tmp/foo") ]"#,
        );
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("json");
        assert_eq!(parsed[0]["type"], "github");
        assert_eq!(parsed[0]["owner"], "NixOS");
        assert_eq!(parsed[0]["repo"], "nixpkgs");
        assert_eq!(parsed[0]["ref"], "nixos-unstable");
        assert_eq!(parsed[1]["type"], "path");
        assert_eq!(parsed[1]["path"], "/tmp/foo");
    }

    #[test]
    fn last_modified_date_matches_nix_format() {
        assert_eq!(last_modified_date(0), "19700101000000");
        assert_eq!(last_modified_date(1_700_000_000), "20231114221320");
        assert_eq!(last_modified_date(951_782_400), "20000229000000");
    }

    #[test]
    fn url_basename_strips_query_free_paths() {
        assert_eq!(url_basename("https://example.org/a/b/hello-2.12.tar.gz"), "hello-2.12.tar.gz");
    }

    use std::io::Write;
    use std::net::TcpListener;
    use std::process::Command;
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;

    use crate::input_store::HttpLimits;

    static BUILTIN_SCRATCH_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn fresh_scratch_dir(label: &str) -> PathBuf {
        let seq = BUILTIN_SCRATCH_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("mantle-builtins-{label}-{}-{seq}", std::process::id()));
        if dir.symlink_metadata().is_ok() {
            let _ = fs::remove_dir_all(&dir);
        }
        fs::create_dir_all(&dir).expect("create scratch dir");
        dir
    }

    fn eval_in_store(
        scratch: &Path,
        store: Rc<VirtualStore>,
        network: NetworkPolicy,
        code: &str,
    ) -> snix_eval::EvaluationResult {
        let mut config = InputStoreConfig::new(scratch.join("inputs"), scratch);
        config.network = network;
        config.local_store_dir = None;
        let state = Rc::new(EvalState::new(
            Rc::clone(&store),
            "x86_64-linux",
            None,
            InputStore::new(config).expect("input store"),
            scratch.join("downloads"),
        ));
        let io: Rc<dyn EvalIO> = Rc::new(MantleEvalIO::new(store, EnvPolicy::Pure));
        Evaluation::builder(io)
            .enable_import()
            .add_builtins(mantle_builtins(state))
            .add_src_builtin("derivation", DERIVATION_NIX)
            .nix_path(Some(CORE_PKGS_NIX_PATH.to_owned()))
            .build()
            .evaluate(code, None)
    }

    fn spawn_http_once(body: Vec<u8>) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut request_buf = [0u8; 1024];
            let _ = std::io::Read::read(&mut stream, &mut request_buf);
            let header = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&body);
            let _ = stream.flush();
        });
        (format!("http://{addr}/payload.bin"), handle)
    }

    #[test]
    fn store_path_rejects_traversal_and_normalizes_valid_paths() {
        let scratch = fresh_scratch_dir("store-path");
        let store = Rc::new(VirtualStore::new(None, None));
        let mut tree = VirtualNode::empty_directory();
        tree.insert(&[b"sub".to_vec(), b"hello.txt".to_vec()], VirtualNode::text(b"hi".to_vec()))
            .expect("insert");
        tree.insert(&[b"leak".to_vec()], VirtualNode::Symlink {
            target: b"/etc/passwd".to_vec(),
        })
        .expect("insert leak");
        let existing = nar_store_path("existing", tree.nar_digest().expect("digest").sha256).expect("store path");
        store.register(
            &existing,
            StoreObjectSource::Tree(Arc::new(tree)),
            BTreeSet::new(),
            VirtualSourceKind::FlakeInput,
        );
        let abs = existing.to_absolute_path();
        let base = existing.to_basename();

        for rejected in [
            format!(r#"builtins.storePath "{abs}/../../../etc/passwd""#),
            format!(r#"builtins.storePath "{abs}/sub/../sub/hello.txt""#),
            format!(r#"builtins.storePath "nix/store/{base}""#),
            r#"builtins.storePath "/etc/passwd""#.to_owned(),
            r#"builtins.storePath "/nix/store/not-a-valid-store-base""#.to_owned(),
            format!(r#"builtins.storePath "{abs}/missing""#),
            format!(r#"builtins.storePath "{abs}/leak""#),
        ] {
            let result = eval_in_store(&scratch, Rc::clone(&store), NetworkPolicy::Offline, &rejected);
            assert!(!result.errors.is_empty(), "expected failure for {rejected}");
        }

        let normalized = eval_in_store(
            &scratch,
            Rc::clone(&store),
            NetworkPolicy::Offline,
            &format!(
                r#"let p = builtins.storePath "/nix/store//{base}/./sub//hello.txt";
                   in builtins.toJSON {{ path = p; hasCtx = builtins.hasContext p; ctx = builtins.getContext p; }}"#
            ),
        );
        assert!(normalized.errors.is_empty(), "errors: {:?}", normalized.errors);
        let Some(Value::String(json)) = normalized.value else {
            panic!("expected string");
        };
        let parsed: serde_json::Value = serde_json::from_str(json.to_str().expect("utf8")).expect("json");
        assert_eq!(parsed["path"], format!("{abs}/sub/hello.txt"));
        assert_eq!(parsed["hasCtx"], true);
        assert_eq!(parsed["ctx"][&abs]["path"], true);

        let root_norm = eval_in_store(
            &scratch,
            Rc::clone(&store),
            NetworkPolicy::Offline,
            &format!(r#"builtins.storePath "{abs}/""#),
        );
        assert!(root_norm.errors.is_empty(), "errors: {:?}", root_norm.errors);
        let Some(Value::String(root_text)) = root_norm.value else {
            panic!("expected string");
        };
        assert_eq!(root_text.to_str().expect("utf8"), abs);

        let _ = fs::remove_dir_all(&scratch);
    }

    #[test]
    fn fetchurl_respects_offline_policy_and_http_limits() {
        let scratch = fresh_scratch_dir("fetchurl-limits");
        let payload = b"0123456789abcdef0123456789abcdef".to_vec();
        let sri = NixHash::Sha256(sha256_of(&payload)).to_sri_string();

        let offline = eval_in_store(
            &scratch,
            Rc::new(VirtualStore::new(None, None)),
            NetworkPolicy::Offline,
            &format!(r#"builtins.fetchurl {{ url = "http://127.0.0.1:9/x"; sha256 = "{sri}"; }}"#),
        );
        assert!(!offline.errors.is_empty(), "offline fetchurl must fail");

        let (small_limit_url, h1) = spawn_http_once(payload.clone());
        let tight_limits = HttpLimits {
            max_download_bytes: 8,
            ..HttpLimits::default()
        };
        let too_large = eval_in_store(
            &scratch,
            Rc::new(VirtualStore::new(None, None)),
            NetworkPolicy::Online(tight_limits),
            &format!(r#"builtins.fetchurl {{ url = "{small_limit_url}"; sha256 = "{sri}"; }}"#),
        );
        let _ = h1.join();
        assert!(!too_large.errors.is_empty(), "body exceeding HttpLimits must fail");

        let (ok_url, h2) = spawn_http_once(payload.clone());
        let ok_limits = HttpLimits {
            max_download_bytes: 64,
            ..HttpLimits::default()
        };
        let ok = eval_in_store(
            &scratch,
            Rc::new(VirtualStore::new(None, None)),
            NetworkPolicy::Online(ok_limits),
            &format!(r#"builtins.readFile (builtins.fetchurl {{ url = "{ok_url}"; sha256 = "{sri}"; }})"#,),
        );
        h2.join().expect("server thread");
        assert!(ok.errors.is_empty(), "errors: {:?}", ok.errors);
        let Some(Value::String(read_back)) = ok.value else {
            panic!("expected string");
        };
        assert_eq!(read_back.as_bytes(), payload.as_slice());

        // > 10 MiB payload proves ureq v3's 10 MiB default body cap is raised to MAX_FETCHURL_BYTES.
        let large_payload = vec![b'A'; 11 * 1024 * 1024];
        let large_sri = NixHash::Sha256(sha256_of(&large_payload)).to_sri_string();
        let (large_url, h3) = spawn_http_once(large_payload);
        let large_res = eval_in_store(
            &scratch,
            Rc::new(VirtualStore::new(None, None)),
            NetworkPolicy::Online(HttpLimits::default()),
            &format!(r#"builtins.fetchurl {{ url = "{large_url}"; sha256 = "{large_sri}"; name = "big.bin"; }}"#),
        );
        h3.join().expect("large server thread");
        assert!(large_res.errors.is_empty(), "11 MiB fetchurl failed: {:?}", large_res.errors);
        let Some(Value::String(large_path)) = large_res.value else {
            panic!("expected store path string");
        };
        assert!(large_path.to_str().expect("utf8").ends_with("-big.bin"));

        let _ = fs::remove_dir_all(&scratch);
    }

    fn git_ok(repo: &Path, args: &[&str]) -> String {
        let output = Command::new("git").arg("-C").arg(repo).args(args).output().expect("spawn git");
        assert!(
            output.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    #[test]
    fn fetch_git_supports_url_and_attrset_and_registers_store_tree() {
        let scratch = fresh_scratch_dir("fetch-git");
        let repo = scratch.join("repo");
        fs::create_dir_all(&repo).expect("create repo");
        git_ok(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("default.nix"), "\"hello-from-git\"\n").expect("write default.nix");
        fs::write(repo.join("greeting.txt"), "hi\n").expect("write greeting.txt");
        git_ok(&repo, &["add", "default.nix", "greeting.txt"]);
        git_ok(&repo, &[
            "-c",
            "user.name=Mantle Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-q",
            "-m",
            "initial",
        ]);
        let rev = git_ok(&repo, &["rev-parse", "HEAD"]);
        let repo_url = format!("file://{}", repo.display());

        let url_expr = format!(
            r#"let g = builtins.fetchGit "{repo_url}";
               in builtins.toJSON {{
                 storePath = g.outPath;
                 hasCtx = builtins.hasContext g.outPath;
                 ctx = builtins.getContext g.outPath;
                 rev = g.rev;
                 shortRev = g.shortRev;
                 revCount = g.revCount;
                 lastModified = g.lastModified;
                 lastModifiedDate = g.lastModifiedDate;
                 narHash = g.narHash;
                 submodules = g.submodules;
                 imported = import g;
                 greeting = builtins.readFile "${{g}}/greeting.txt";
               }}"#
        );
        let res = eval_in_store(
            &scratch,
            Rc::new(VirtualStore::new(None, None)),
            NetworkPolicy::Online(HttpLimits::default()),
            &url_expr,
        );
        assert!(res.errors.is_empty(), "fetchGit URL failed: {:?}", res.errors);
        let Some(Value::String(json)) = res.value else {
            panic!("expected string");
        };
        let parsed: serde_json::Value = serde_json::from_str(json.to_str().expect("utf8")).expect("json");
        let out_path = parsed["storePath"].as_str().expect("storePath");
        assert!(out_path.starts_with("/nix/store/") && out_path.ends_with("-source"), "{out_path}");
        assert_eq!(parsed["hasCtx"], true);
        assert_eq!(parsed["ctx"][out_path]["path"], true);
        assert_eq!(parsed["rev"], rev);
        assert_eq!(parsed["shortRev"], &rev[..7]);
        assert_eq!(parsed["revCount"], 1);
        let last_mod = parsed["lastModified"].as_u64().expect("lastModified");
        assert!(last_mod > 0);
        assert_eq!(parsed["lastModifiedDate"], last_modified_date(last_mod));
        let nar_hash = parsed["narHash"].as_str().expect("narHash");
        assert!(nar_hash.starts_with("sha256-"), "{nar_hash}");
        assert_eq!(parsed["submodules"], false);
        assert_eq!(parsed["imported"], "hello-from-git");
        assert_eq!(parsed["greeting"], "hi\n");

        let attr_expr = format!(
            r#"let g = builtins.fetchGit {{
                 url = "{repo_url}";
                 rev = "{rev}";
                 ref = "main";
                 submodules = false;
                 shallow = false;
                 allRefs = false;
                 narHash = "{nar_hash}";
                 name = "custom-git";
               }};
               in builtins.toJSON {{
                 storePath = g.outPath;
                 rev = g.rev;
                 narHash = g.narHash;
                 imported = import g;
               }}"#
        );
        let attr_res = eval_in_store(
            &scratch,
            Rc::new(VirtualStore::new(None, None)),
            NetworkPolicy::Online(HttpLimits::default()),
            &attr_expr,
        );
        assert!(attr_res.errors.is_empty(), "fetchGit attrset failed: {:?}", attr_res.errors);
        let Some(Value::String(attr_json)) = attr_res.value else {
            panic!("expected string");
        };
        let attr_parsed: serde_json::Value = serde_json::from_str(attr_json.to_str().expect("utf8")).expect("json");
        assert!(attr_parsed["storePath"].as_str().expect("storePath").ends_with("-custom-git"));
        assert_eq!(attr_parsed["rev"], rev);
        assert_eq!(attr_parsed["narHash"], nar_hash);
        assert_eq!(attr_parsed["imported"], "hello-from-git");

        let _ = fs::remove_dir_all(&scratch);
    }

    #[test]
    fn pure_flake_fetch_git_requires_rev_or_nar_hash() {
        let scratch = fresh_scratch_dir("fetch-git-pure");
        let repo = scratch.join("repo");
        fs::create_dir_all(&repo).expect("create repo");
        git_ok(&repo, &["init", "-q", "-b", "main"]);
        fs::write(repo.join("default.nix"), "\"pinned\"\n").expect("write default.nix");
        git_ok(&repo, &["add", "default.nix"]);
        git_ok(&repo, &[
            "-c",
            "user.name=Mantle Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-q",
            "-m",
            "initial",
        ]);
        let rev = git_ok(&repo, &["rev-parse", "HEAD"]);
        let repo_url = format!("file://{}", repo.display());

        let eval_pure = |code: &str| {
            let mut config = InputStoreConfig::new(scratch.join("inputs"), &scratch);
            config.network = NetworkPolicy::Offline;
            config.local_store_dir = None;
            let lock = FlakeLock::parse(r#"{"nodes":{"root":{}},"root":"root","version":7}"#).expect("empty lock");
            let store = Rc::new(VirtualStore::new(None, None));
            let state = Rc::new(EvalState::new(
                Rc::clone(&store),
                "x86_64-linux",
                Some(FlakeInputs::new(lock)),
                InputStore::new(config).expect("input store"),
                scratch.join("downloads"),
            ));
            let io: Rc<dyn EvalIO> = Rc::new(MantleEvalIO::new(store, EnvPolicy::Pure));
            Evaluation::builder(io)
                .enable_import()
                .add_builtins(mantle_builtins(state))
                .add_src_builtin("derivation", DERIVATION_NIX)
                .nix_path(Some(CORE_PKGS_NIX_PATH.to_owned()))
                .build()
                .evaluate(code, None)
        };

        for unpinned in [
            format!(r#"builtins.fetchGit "{repo_url}""#),
            format!(r#"builtins.fetchGit {{ url = "{repo_url}"; ref = "main"; }}"#),
        ] {
            let res = eval_pure(&unpinned);
            assert!(!res.errors.is_empty(), "expected unpinned fetchGit to fail: {unpinned}");
        }

        let pinned_by_rev =
            eval_pure(&format!(r#"(builtins.fetchGit {{ url = "{repo_url}"; rev = "{rev}"; }}).narHash"#));
        assert!(pinned_by_rev.errors.is_empty(), "rev-pinned fetchGit failed: {:?}", pinned_by_rev.errors);
        let Some(Value::String(nar_hash_str)) = pinned_by_rev.value else {
            panic!("expected narHash string");
        };
        let nar_hash = nar_hash_str.to_str().expect("utf8").to_owned();

        let pinned_by_hash =
            eval_pure(&format!(r#"(builtins.fetchGit {{ url = "{repo_url}"; narHash = "{nar_hash}"; }}).outPath"#));
        assert!(pinned_by_hash.errors.is_empty(), "narHash-pinned fetchGit failed: {:?}", pinned_by_hash.errors);

        let _ = fs::remove_dir_all(&scratch);
    }

    #[test]
    fn builtins_path_and_filter_source_edge_cases() {
        let scratch = fresh_scratch_dir("path-filter-edge");
        let mut tree = VirtualNode::empty_directory();
        tree.insert(&[b"realdir".to_vec(), b"a.txt".to_vec()], VirtualNode::text(b"hello".to_vec()))
            .expect("insert a");
        tree.insert(&[b"realdir".to_vec(), b"inner_link".to_vec()], VirtualNode::Symlink {
            target: b"a.txt".to_vec(),
        })
        .expect("insert inner_link");
        tree.insert(
            &[b"realdir".to_vec(), b"skip".to_vec(), b"secret.txt".to_vec()],
            VirtualNode::text(b"no".to_vec()),
        )
        .expect("insert skip");
        tree.insert(&[b"realdir".to_vec(), b"z.txt".to_vec()], VirtualNode::text(b"last".to_vec()))
            .expect("insert z");
        tree.insert(&[b"linkdir".to_vec()], VirtualNode::Symlink {
            target: b"realdir".to_vec(),
        })
        .expect("insert linkdir");
        tree.insert(&[b"linkfile".to_vec()], VirtualNode::Symlink {
            target: b"realdir/a.txt".to_vec(),
        })
        .expect("insert linkfile");

        let root_path = nar_store_path("src", tree.nar_digest().expect("digest").sha256).expect("store path");
        let store = Rc::new(VirtualStore::new(None, None));
        store.register(
            &root_path,
            StoreObjectSource::Tree(Arc::new(tree)),
            BTreeSet::new(),
            VirtualSourceKind::FlakeSelf,
        );
        let root_abs = root_path.to_absolute_path();

        // 1. Root symlink to directory is followed by `builtins.path` & `filterSource`, excluded subdir is
        //    never descended into, and inner symlinks remain symlinks.
        let expr = format!(
            r#"let
  filtered = builtins.path {{
    path = {root_abs}/linkdir;
    name = "ld";
    filter = p: t:
      if baseNameOf p == "secret.txt" then throw "descended into excluded dir!"
      else baseNameOf p != "skip";
  }};
  viaFilterSource = builtins.filterSource (p: t: baseNameOf p != "skip") {root_abs}/linkdir;
  flatViaLink = builtins.path {{
    path = {root_abs}/linkfile;
    name = "lf";
    recursive = false;
  }};
  recViaLink = builtins.path {{
    path = {root_abs}/linkfile;
    name = "lf-rec";
  }};
  coercedLink = "${{{root_abs}/linkfile}}";
  parentNorm = builtins.path {{
    path = {root_abs}/realdir/..;
    filter = p: t: baseNameOf p == "realdir" || baseNameOf p == "a.txt";
  }};
  caught = builtins.tryEval (builtins.filterSource (p: t: throw "stop") {root_abs}/realdir);
in builtins.toJSON {{
  filteredDir = builtins.readDir filtered;
  filteredA = builtins.readFile "${{filtered}}/a.txt";
  viaFilterDir = builtins.readDir viaFilterSource;
  flatPath = flatViaLink;
  flatContent = builtins.readFile flatViaLink;
  recPath = recViaLink;
  recContent = builtins.readFile recViaLink;
  coercedIsLink = coercedLink != recViaLink;
  parentNormOk = builtins.pathExists "${{parentNorm}}/realdir/a.txt";
  caughtSuccess = caught.success;
}}"#
        );
        let res = eval_in_store(&scratch, Rc::clone(&store), NetworkPolicy::Offline, &expr);
        assert!(res.errors.is_empty(), "errors: {:?}", res.errors);
        let Some(Value::String(json)) = res.value else {
            panic!("expected string");
        };
        let parsed: serde_json::Value = serde_json::from_str(json.to_str().expect("utf8")).expect("json");
        assert_eq!(parsed["filteredDir"]["a.txt"], "regular");
        assert_eq!(parsed["filteredDir"]["inner_link"], "symlink");
        assert_eq!(parsed["filteredDir"]["z.txt"], "regular");
        assert!(parsed["filteredDir"].get("skip").is_none());
        assert_eq!(parsed["filteredA"], "hello");
        assert_eq!(parsed["viaFilterDir"], parsed["filteredDir"]);
        // C++ Nix exact goldens recorded on identical 5-byte "hello" file:
        assert_eq!(parsed["flatPath"], "/nix/store/2zqc0k2i3z1wxyip8q346jyj5n4209kz-lf");
        assert_eq!(parsed["flatContent"], "hello");
        assert_eq!(parsed["recPath"], "/nix/store/iflmbjqa2mnh50pa2p48zcyvdqs6fbfg-lf-rec");
        assert_eq!(parsed["recContent"], "hello");
        assert_eq!(parsed["coercedIsLink"], true);
        assert_eq!(parsed["parentNormOk"], true);
        assert_eq!(parsed["caughtSuccess"], false);

        // 2. sha256 verification succeeds on exact hash and fails closed on mismatch.
        let wrong_hash = eval_in_store(
            &scratch,
            Rc::clone(&store),
            NetworkPolicy::Offline,
            &format!(
                r#"builtins.path {{ path = {root_abs}/linkfile; name = "lf"; recursive = false; sha256 = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="; }}"#
            ),
        );
        assert!(!wrong_hash.errors.is_empty(), "mismatched sha256 must fail closed");

        let _ = fs::remove_dir_all(&scratch);
    }

    #[test]
    fn import_dir_with_symlink_default_nix_inside_store_and_rejects_escape() {
        let scratch = fresh_scratch_dir("import-symlink-default");
        // Target virtual store object.
        let mut target_vtree = VirtualNode::empty_directory();
        target_vtree
            .insert(&[b"real.nix".to_vec()], VirtualNode::text(b"\"from-virtual-symlink\"\n".to_vec()))
            .expect("insert real.nix");
        let target_vpath =
            nar_store_path("target-v", target_vtree.nar_digest().expect("digest").sha256).expect("target vpath");

        // Target host-backed store object.
        let host_dir = scratch.join("host-target");
        fs::create_dir_all(&host_dir).expect("host dir");
        fs::write(host_dir.join("host_default.nix"), "\"from-host-symlink\"\n").expect("write host_default.nix");
        let host_digest = nix_archive::nar::hash_path(&host_dir).expect("hash host");
        let target_hpath = nar_store_path("target-h", host_digest.1).expect("target hpath");

        // Root flake tree containing symlinked default.nix variants + escaping symlink.
        let mut root_tree = VirtualNode::empty_directory();
        root_tree
            .insert(&[b"impl.nix".to_vec()], VirtualNode::text(b"\"from-relative-symlink\"\n".to_vec()))
            .expect("insert impl");
        root_tree
            .insert(&[b"rel_dir".to_vec(), b"default.nix".to_vec()], VirtualNode::Symlink {
                target: b"../impl.nix".to_vec(),
            })
            .expect("insert rel_dir/default.nix");
        root_tree
            .insert(&[b"v_dir".to_vec(), b"default.nix".to_vec()], VirtualNode::Symlink {
                target: format!("{}/real.nix", target_vpath.to_absolute_path()).into_bytes(),
            })
            .expect("insert v_dir/default.nix");
        root_tree
            .insert(&[b"h_dir".to_vec(), b"default.nix".to_vec()], VirtualNode::Symlink {
                target: format!("{}/host_default.nix", target_hpath.to_absolute_path()).into_bytes(),
            })
            .expect("insert h_dir/default.nix");
        root_tree
            .insert(&[b"alias_dir".to_vec()], VirtualNode::Symlink {
                target: b"h_dir".to_vec(),
            })
            .expect("insert alias_dir");
        root_tree
            .insert(&[b"escape_dir".to_vec(), b"default.nix".to_vec()], VirtualNode::Symlink {
                target: b"/etc/passwd".to_vec(),
            })
            .expect("insert escape_dir/default.nix");
        let root_path = nar_store_path("root-sym", root_tree.nar_digest().expect("digest").sha256).expect("root path");

        let store = Rc::new(VirtualStore::new(None, None));
        store.register(
            &target_vpath,
            StoreObjectSource::Tree(Arc::new(target_vtree)),
            BTreeSet::new(),
            VirtualSourceKind::FlakeInput,
        );
        store.register(
            &target_hpath,
            StoreObjectSource::Host(host_dir),
            BTreeSet::new(),
            VirtualSourceKind::FlakeInput,
        );
        store.register(
            &root_path,
            StoreObjectSource::Tree(Arc::new(root_tree)),
            BTreeSet::new(),
            VirtualSourceKind::FlakeSelf,
        );
        let root_abs = root_path.to_absolute_path();

        let ok = eval_in_store(
            &scratch,
            Rc::clone(&store),
            NetworkPolicy::Offline,
            &format!(
                r#"builtins.toJSON {{
  rel = import {root_abs}/rel_dir;
  virt = import {root_abs}/v_dir;
  host = import {root_abs}/h_dir;
  doubleHop = import {root_abs}/alias_dir;
}}"#
            ),
        );
        assert!(ok.errors.is_empty(), "errors: {:?}", ok.errors);
        let Some(Value::String(json)) = ok.value else {
            panic!("expected string");
        };
        let parsed: serde_json::Value = serde_json::from_str(json.to_str().expect("utf8")).expect("json");
        assert_eq!(parsed["rel"], "from-relative-symlink");
        assert_eq!(parsed["virt"], "from-virtual-symlink");
        assert_eq!(parsed["host"], "from-host-symlink");
        assert_eq!(parsed["doubleHop"], "from-host-symlink");

        let escaped = eval_in_store(
            &scratch,
            Rc::clone(&store),
            NetworkPolicy::Offline,
            &format!("import {root_abs}/escape_dir"),
        );
        assert!(!escaped.errors.is_empty(), "escaping default.nix symlink must fail closed");

        let _ = fs::remove_dir_all(&scratch);
    }

    #[test]
    fn fetch_tarball_supports_zstd_and_xz_with_custom_name() {
        let scratch = fresh_scratch_dir("fetch-tarball-zst-xz");

        let make_tar_and_sri = |payload: &[u8]| -> (Vec<u8>, String) {
            let mut tar_bytes = Vec::new();
            {
                let mut builder = tar::Builder::new(&mut tar_bytes);
                let mut dir_hdr = tar::Header::new_gnu();
                dir_hdr.set_entry_type(tar::EntryType::Directory);
                dir_hdr.set_mode(0o755);
                dir_hdr.set_size(0);
                dir_hdr.set_mtime(0);
                builder.append_data(&mut dir_hdr, "pkg/", io::empty()).expect("append dir");

                let mut file_hdr = tar::Header::new_gnu();
                file_hdr.set_entry_type(tar::EntryType::Regular);
                file_hdr.set_mode(0o644);
                file_hdr.set_size(payload.len() as u64);
                file_hdr.set_mtime(0);
                builder.append_data(&mut file_hdr, "pkg/default.nix", payload).expect("append file");
                builder.finish().expect("finish tar");
            }
            let mut expected_tree = VirtualNode::empty_directory();
            expected_tree
                .insert(&[b"default.nix".to_vec()], VirtualNode::text(payload.to_vec()))
                .expect("insert");
            let sri = NixHash::Sha256(expected_tree.nar_digest().expect("digest").sha256).to_sri_string();
            (tar_bytes, sri)
        };

        // Use distinct payloads so each archive exercises its own HTTP fetch + decompressor
        // rather than hitting the content-addressed cache from the first archive.
        let (zst_tar, zst_sri) = make_tar_and_sri(b"\"hello-from-zstd\"\n");
        let (xz_tar, xz_sri) = make_tar_and_sri(b"\"hello-from-multi-xz\"\n");

        let zst_bytes = zstd::stream::encode_all(io::Cursor::new(&zst_tar), 1).expect("zstd encode");
        let mut xz_bytes = Vec::new();
        let mid = xz_tar.len() / 2;
        std::io::Read::read_to_end(&mut xz2::read::XzEncoder::new(io::Cursor::new(&xz_tar[..mid]), 1), &mut xz_bytes)
            .expect("xz part 1");
        std::io::Read::read_to_end(&mut xz2::read::XzEncoder::new(io::Cursor::new(&xz_tar[mid..]), 1), &mut xz_bytes)
            .expect("xz part 2");

        let (zst_url, h_zst) = spawn_http_once(zst_bytes);
        let (xz_url, h_xz) = spawn_http_once(xz_bytes);

        let expr = format!(
            r#"let
  z = builtins.fetchTarball {{ url = "{zst_url}"; sha256 = "{zst_sri}"; name = "my-zst"; }};
  x = builtins.fetchTarball {{ url = "{xz_url}"; sha256 = "{xz_sri}"; name = "my-xz"; }};
in builtins.toJSON {{
  zPath = z;
  xPath = x;
  zVal = import z;
  xVal = import x;
}}"#
        );
        let res = eval_in_store(
            &scratch,
            Rc::new(VirtualStore::new(None, None)),
            NetworkPolicy::Online(HttpLimits::default()),
            &expr,
        );
        h_zst.join().expect("zst server");
        h_xz.join().expect("xz server");
        assert!(res.errors.is_empty(), "fetchTarball zst/xz failed: {:?}", res.errors);
        let Some(Value::String(json)) = res.value else {
            panic!("expected string");
        };
        let parsed: serde_json::Value = serde_json::from_str(json.to_str().expect("utf8")).expect("json");
        assert!(parsed["zPath"].as_str().expect("zPath").ends_with("-my-zst"));
        assert!(parsed["xPath"].as_str().expect("xPath").ends_with("-my-xz"));
        assert_eq!(parsed["zVal"], "hello-from-zstd");
        assert_eq!(parsed["xVal"], "hello-from-multi-xz");

        let _ = fs::remove_dir_all(&scratch);
    }

    #[test]
    fn structured_attrs_derivations_match_nix_goldens_and_ignore_nulls_guard() {
        // Goldens recorded directly with C++ Nix 2.36 (`nix eval --json --expr`).
        let expr = r#"
let
  a = derivation { name = "dep"; builder = "/bin/sh"; system = "x86_64-linux"; };
  s1 = derivation { name = "sa-multi"; builder = "/bin/sh"; system = "x86_64-linux"; __structuredAttrs = true; outputs = [ "out" "dev" ]; args = [ "-c" "echo hi" ]; env = { FOO = "bar"; }; nested = { x = 1; d = a; }; };
  s2 = derivation { name = "sa-fod"; builder = "/bin/sh"; system = "x86_64-linux"; __structuredAttrs = true; outputHashMode = "flat"; outputHashAlgo = "sha256"; outputHash = "sha256-47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU="; };
  s3 = derivation { name = "sa-false"; builder = "/bin/sh"; system = "x86_64-linux"; __structuredAttrs = false; };
  s4 = derivation { name = "sa-ignnull"; builder = "/bin/sh"; system = "x86_64-linux"; __structuredAttrs = true; __ignoreNulls = true; gone = null; kept = "k"; };
  s5 = derivation { name = "sa-out-attr"; builder = "/bin/sh"; system = "x86_64-linux"; __structuredAttrs = true; out = "custom"; };
  n1 = derivation { name = "n1"; builder = "/bin/sh"; system = "x86_64-linux"; __ignoreNulls = true; outputHash = null; };
in builtins.toJSON {
  s1_drv = s1.drvPath; s1_out = s1.outPath; s1_dev = s1.dev.outPath;
  s2_drv = s2.drvPath; s2_out = s2.outPath;
  s3_drv = s3.drvPath;
  s4_drv = s4.drvPath;
  s5_drv = s5.drvPath;
  n1_drv = n1.drvPath;
}"#;
        let json = evaluate_string(expr);
        let parsed: serde_json::Value = serde_json::from_str(&json).expect("json");
        assert_eq!(parsed["s1_drv"], "/nix/store/s1a6gb4nviv37r4adj1a6pjc0rf1fxc6-sa-multi.drv");
        assert_eq!(parsed["s1_out"], "/nix/store/wxvp0520gi3ryhkmslgslpc9h3ph4608-sa-multi");
        assert_eq!(parsed["s1_dev"], "/nix/store/qb2bc375wnf7vgjhr1ii84mhn9p693b1-sa-multi-dev");
        assert_eq!(parsed["s2_drv"], "/nix/store/wzj0d1mfbf16hqxwsh8zn7yqhdsmrhhb-sa-fod.drv");
        assert_eq!(parsed["s2_out"], "/nix/store/6g48i9f25jqyvq3ac03amlrnbj0386bb-sa-fod");
        assert_eq!(parsed["s3_drv"], "/nix/store/71swn6y5jj3zg2sis7d66514bz2pp2fp-sa-false.drv");
        assert_eq!(parsed["s4_drv"], "/nix/store/isx41xdsd9zjfxa6341g63kd6xlp1a2n-sa-ignnull.drv");
        assert_eq!(parsed["s5_drv"], "/nix/store/8p3wlm8v7fkz2720bbh7fyf7c0wmnw6s-sa-out-attr.drv");
        assert_eq!(parsed["n1_drv"], "/nix/store/1pwxzf4akixwfpdymxl5zk9g6ay0r8s8-n1.drv");

        // Under __structuredAttrs = true without __ignoreNulls, outputHash = null must fail.
        let scratch = fresh_scratch_dir("sa-null-hash");
        let bad = eval_in_store(
            &scratch,
            Rc::new(VirtualStore::new(None, None)),
            NetworkPolicy::Offline,
            r#"(derivation { name = "sa-null-hash"; builder = "/bin/sh"; system = "x86_64-linux"; __structuredAttrs = true; outputHash = null; }).drvPath"#,
        );
        assert!(!bad.errors.is_empty(), "outputHash = null under structuredAttrs without ignoreNulls must fail");
        let _ = fs::remove_dir_all(&scratch);
    }
}
