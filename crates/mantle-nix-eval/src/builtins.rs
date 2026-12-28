//! Pure-Rust replacements for the store-facing Nix builtins.
//!
//! These are registered after snix-eval's own builtins, so they take
//! precedence:
//!
//! - `derivationStrict`, `placeholder`, and the Nix-source `derivation` wrapper
//!   ([`DERIVATION_NIX`]);
//! - `toFile`, `path`, `filterSource`, `storePath`;
//! - `fetchTree` / `fetchTarball` (served by [`crate::input_store`], locked only), `fetchurl` (hash
//!   required), and the internal `__mantleFetchNode` used by [`crate::flake_eval::CALL_FLAKE_NIX`];
//! - `currentSystem`, pinned to the requested system.
//!
//! `fetchGit` and `getFlake` fail with `NotImplemented` so callers can fall
//! back to another evaluator.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::io::Read;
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
use crate::eval_io::StoreObjectSource;
use crate::eval_io::VirtualSourceKind;
use crate::eval_io::VirtualStore;
use crate::eval_io::ca_store_path;
use crate::eval_io::nar_store_path;
use crate::eval_io::sha256_of;
use crate::flake_lock::FlakeLock;
use crate::flake_lock::LockedSource;
use crate::flake_lock::SourceSpec;
use crate::input_store::InputStore;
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
        if matches!(self.input_store.config().network, NetworkPolicy::Offline) {
            return Err(ErrorKind::Abort(format!("cannot download '{url}': network access is disabled")));
        }
        let response =
            ureq::get(url).call().map_err(|error| ErrorKind::Abort(format!("downloading '{url}': {error}")))?;
        let mut bytes = Vec::new();
        response.into_body().into_reader().take(MAX_FETCHURL_BYTES).read_to_end(&mut bytes)?;
        Ok(bytes)
    }

    /// Materializes an ad-hoc locked source (`fetchTree` / `fetchTarball`)
    /// by wrapping it in a one-node lock for [`InputStore`].
    fn fetch_locked_attrs(&self, locked: serde_json::Map<String, serde_json::Value>) -> Result<Value, ErrorKind> {
        let document = serde_json::json!({
            "nodes": { "root": { "inputs": { "source": "source" } }, "source": { "locked": locked, "flake": false } },
            "root": "root",
            "version": 7,
        });
        let lock = FlakeLock::parse(&document.to_string())
            .map_err(|error| ErrorKind::Abort(format!("unsupported fetchTree arguments: {error}")))?;
        self.fetch_lock_node(&lock, "source")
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

/// Walks `root` (a directory) asking the Nix `filter` about every entry and
/// returns the kept tree. Excluded directories are not descended into.
async fn filtered_tree(
    store: &VirtualStore,
    co: &GenCo,
    root: &Path,
    filter: &Value,
) -> Result<VirtualNode, ErrorKind> {
    if !matches!(store.type_of(root)?, snix_eval::FileType::Directory) {
        return Ok(store.read_node(root)?);
    }
    let mut tree = VirtualNode::empty_directory();
    let mut pending: Vec<Vec<Vec<u8>>> = vec![Vec::new()];
    while let Some(relative) = pending.pop() {
        let dir = relative.iter().fold(root.to_path_buf(), |acc, part| acc.join(part.to_str_lossy().as_ref()));
        let mut entries = store.list_dir(&dir)?;
        entries.sort_by(|left, right| left.0.cmp(&right.0));
        for (name, kind) in entries {
            let child = dir.join(name.to_str_lossy().as_ref());
            let keep = generators::request_force(
                co,
                generators::request_call_with(co, filter.clone(), [
                    Value::from(child.to_string_lossy().as_ref()),
                    Value::from(kind.to_string()),
                ])
                .await,
            )
            .await;
            if let Value::Catchable(catchable) = keep {
                return Err(ErrorKind::CatchableError(*catchable));
            }
            if !keep.as_bool()? {
                continue;
            }
            let mut child_relative = relative.clone();
            child_relative.push(name);
            match kind {
                snix_eval::FileType::Directory => {
                    tree.insert(&child_relative, VirtualNode::empty_directory())?;
                    pending.push(child_relative);
                }
                _ => tree.insert(&child_relative, store.read_node(&child)?)?,
            }
        }
    }
    Ok(tree)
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
    let name = match name {
        Some(name) => name,
        None => path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .ok_or_else(|| ErrorKind::Abort(format!("cannot derive a store name from {}", path.display())))?,
    };
    let store_path = match (filter, method) {
        (None, ContentAddressMethod::Nar) => store.import_path(&path, Some(&name))?,
        (Some(filter), ContentAddressMethod::Nar) => {
            let tree = filtered_tree(store, co, &path, filter).await?;
            store.add_tree(&name, tree)?
        }
        (_, ContentAddressMethod::Flat) => store.add_flat_file(&name, store.read_node(&path)?)?,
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
            Some(flag) => generators::request_force(&co, flag.clone()).await.as_bool()?,
            None => false,
        };
        spec.structured = match input.select(STRUCTURED_ATTRS) {
            Some(flag) => generators::request_force(&co, flag.clone()).await.as_bool()?.then(BTreeMap::new),
            None => None,
        };

        for (arg_name, arg_value) in input.clone().into_iter_sorted() {
            let arg_name = arg_name.to_str()?.to_owned();
            let value = generators::request_force(&co, arg_value).await;
            if ignore_nulls && matches!(value, Value::Null) {
                continue;
            }
            if let Some(catchable) = collect_derivation_arg(&co, &mut spec, arg_name, value).await? {
                return Ok(catchable);
            }
        }

        let output_hash = optional_string(&co, &input, "outputHash").await?;
        let output_hash_algo = optional_string(&co, &input, "outputHashAlgo").await?;
        let output_hash_mode = optional_string(&co, &input, "outputHashMode").await?;
        spec.fixed_output = fixed_output_content_address(
            output_hash.as_deref(),
            output_hash_algo.as_deref(),
            output_hash_mode.as_deref(),
        )?;

        let paths = state.derivations.borrow_mut().instantiate(spec, state.store())?;
        Ok(instantiated_paths_to_value(paths))
    }
}

async fn collect_derivation_arg(
    co: &GenCo,
    spec: &mut DerivationSpec,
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
        "outputs" => collect_derivation_outputs(co, spec, arg_name, value).await?,
        _ => return collect_derivation_attr(co, spec, arg_name, value).await,
    }
    Ok(None)
}

async fn collect_derivation_outputs(
    co: &GenCo,
    spec: &mut DerivationSpec,
    arg_name: String,
    value: Value,
) -> Result<(), ErrorKind> {
    let outputs = value.to_list().context("looking at the `outputs` parameter of the derivation")?;
    spec.outputs.clear();
    for output in outputs {
        let output = generators::request_force(co, output).await.to_str().context("determining output name")?;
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
    Ok(())
}

async fn collect_derivation_attr(
    co: &GenCo,
    spec: &mut DerivationSpec,
    arg_name: String,
    value: Value,
) -> Result<Option<Value>, ErrorKind> {
    if spec.structured.is_some() {
        if value.is_catchable() {
            return Ok(Some(value));
        }
        let (json, context) = value.clone().into_contextful_json(co).await?;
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
                assign_builder_or_system(spec, &arg_name, text.to_str()?);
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
        let args = args.to_attrs()?;
        let path = match coerce_value_to_path(&co, args.select_required("path")?.clone()).await? {
            Ok(path) => path,
            Err(catchable) => return Ok(catchable.into()),
        };
        let recursive = match args.select("recursive") {
            Some(flag) => generators::request_force(&co, flag.clone()).await.as_bool()?,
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
            Some(filter) => Some(generators::request_force(&co, filter.clone()).await),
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
        import_with_options(&state, &co, path, None, Some(&filter), ContentAddressMethod::Nar, None).await
    }

    #[builtin("storePath")]
    async fn builtin_store_path(state: Rc<EvalState>, co: GenCo, path: Value) -> Result<Value, ErrorKind> {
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
        let (base, _) = crate::eval_io::split_store_path(Path::new(&text))
            .ok_or_else(|| ErrorKind::Abort(format!("path '{text}' is not in the Nix store")))?;
        let store_path = StorePath::from_basename(base.as_bytes())
            .map_err(|error| ErrorKind::Abort(format!("path '{text}' is not a valid store path: {error}")))?;
        if !state.store().contains(&store_path) {
            return Err(ErrorKind::IO {
                path: Some(PathBuf::from(&text)),
                error: Rc::new(io::ErrorKind::NotFound.into()),
            });
        }
        let context: NixContext = NixContextElement::Plain(store_path.to_absolute_path()).into();
        Ok(Value::from(NixString::new_context_from(context, text)))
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
        let info = state.fetch_locked_attrs(locked)?;
        match name.as_deref() {
            None | Some("source") => Ok(info.to_attrs()?.select_required("outPath")?.clone()),
            Some(name) => {
                let source = state
                    .store()
                    .import_path(Path::new(&nar_store_path("source", digest)?.to_absolute_path()), Some(name))?;
                Ok(store_path_value(&source))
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
    async fn builtin_fetch_git(co: GenCo, args: Value) -> Result<Value, ErrorKind> {
        drop(args);
        Err(ErrorKind::NotImplemented("builtins.fetchGit"))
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
}
