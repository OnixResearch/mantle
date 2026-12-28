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

/// Failures of [`eval_flake_devshell_drvs`] and [`eval_flake_attr`].
#[derive(Debug, thiserror::Error)]
pub enum NixEvalError {
    /// The project directory has no `flake.nix`.
    #[error("{0}: no flake.nix found")]
    MissingFlake(PathBuf),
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

impl SelfSource {
    fn capture(flake_dir: &Path) -> Result<Self, NixEvalError> {
        match find_git_root(flake_dir) {
            Some(repo) => Self::from_git(&repo, flake_dir),
            None => {
                let digest = nar::hash_path(flake_dir).map_err(|error| NixEvalError::Io {
                    context: format!("hashing {}", flake_dir.display()),
                    source: io::Error::other(error),
                })?;
                Ok(Self {
                    object: StoreObjectSource::Host(flake_dir.to_path_buf()),
                    digest: NarDigest::from(digest),
                    subdir: String::new(),
                    git: None,
                })
            }
        }
    }

    fn from_git(repo: &Path, flake_dir: &Path) -> Result<Self, NixEvalError> {
        let listing = run_git(repo, &["ls-files", "-z", "--cached"])?;
        let mut tree = VirtualNode::empty_directory();
        for relative in listing.split(|byte| *byte == 0).filter(|entry| !entry.is_empty()) {
            let host = repo.join(relative.to_str_lossy().as_ref());
            let Ok(metadata) = host.symlink_metadata() else {
                continue; // deleted in the working tree
            };
            if metadata.is_dir() {
                continue; // submodule
            }
            let node = VirtualNode::from_host_path(&host).map_err(|error| NixEvalError::Io {
                context: format!("reading {}", host.display()),
                source: io::Error::other(error),
            })?;
            let components: Vec<Vec<u8>> = relative.split(|byte| *byte == b'/').map(<[u8]>::to_vec).collect();
            tree.insert(&components, node).map_err(io_context(format!("adding {}", host.display())))?;
        }
        let digest = tree.nar_digest().map_err(|error| NixEvalError::Io {
            context: "hashing the flake source".to_owned(),
            source: io::Error::other(error),
        })?;
        let subdir = flake_dir.strip_prefix(repo).map(|sub| sub.to_string_lossy().into_owned()).unwrap_or_default();
        let shallow = repo.join(".git").join("shallow").exists();
        let git = GitState {
            rev: git_scalar(repo, &["rev-parse", "--verify", "-q", "HEAD"]),
            last_modified: git_scalar(repo, &["log", "-1", "--format=%ct", "HEAD"]).and_then(|text| text.parse().ok()),
            rev_count: match shallow {
                true => None,
                false => git_scalar(repo, &["rev-list", "--count", "HEAD"]).and_then(|text| text.parse().ok()),
            },
            dirty: !run_git(repo, &["status", "--porcelain", "--untracked-files=no"])?.is_empty(),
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

/// Picks `devShells.<system>.<name>` (or legacy `devShell.<system>` for
/// `default`) from `flake`, using the `__mantleSystem` / `__mantleSelection`
/// builtins so no user string is spliced into Nix source.
const DEVSHELL_SELECTOR: &str = r#"
let
  system = builtins.__mantleSystem;
  name = builtins.__mantleSelection;
  shells = flake.devShells.${system} or { };
  pkgs = flake.packages.${system} or { };
in
if shells ? ${name} then
  shells.${name}.drvPath
else if name == "default" && flake ? devShell && flake.devShell ? ${system} then
  flake.devShell.${system}.drvPath
else if pkgs ? ${name} then
  pkgs.${name}.drvPath
else if name == "default" && flake ? defaultPackage && flake.defaultPackage ? ${system} then
  flake.defaultPackage.${system}.drvPath
else
  throw "flake does not provide devShells.${system}.${name}"
"#;

/// `builtins.toJSON` of the attribute path in `__mantleSelection` (a list).
const ATTR_SELECTOR: &str = r#"
builtins.toJSON (builtins.foldl' (value: attr: value.${attr}) flake builtins.__mantleSelection)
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

/// What one evaluation selects from the flake.
enum EvalTarget {
    /// `devShells.<system>.<name>.drvPath`; reports the `.drv` closure.
    DevShell(String),
    /// `builtins.toJSON` of an attribute path; reports every derivation.
    Attr(Vec<String>),
}

impl EvalTarget {
    fn selector(&self) -> &'static str {
        match self {
            Self::DevShell(_) => DEVSHELL_SELECTOR,
            Self::Attr(_) => ATTR_SELECTOR,
        }
    }

    fn selection(&self) -> Value {
        match self {
            Self::DevShell(name) => Value::from(name.as_str()),
            Self::Attr(path) => {
                Value::List(NixList::from(path.iter().map(|part| Value::from(part.as_str())).collect::<Vec<_>>()))
            }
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
        EvalTarget::DevShell(_) => {
            let root = nix_derivation::StorePath::from_absolute_path(value.as_bytes())
                .map_err(|error| NixEvalError::Evaluation(format!("drvPath {value:?} is not a store path: {error}")))?;
            known.drv_closure(&root).map_err(|error| NixEvalError::Evaluation(error.to_string()))?
        }
        EvalTarget::Attr(_) => known.iter().map(|(path, _)| path.clone()).collect(),
    };
    Ok(selected
        .iter()
        .filter_map(|path| known.get(path).map(|drv| (path.to_basename(), drv.derivation.to_aterm_bytes())))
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
    if !flake_dir.join("flake.nix").is_file() {
        return Err(NixEvalError::MissingFlake(flake_dir));
    }
    FlakeEvalJob {
        flake_dir,
        system: system.to_owned(),
        options: options.clone(),
        target,
    }
    .spawn()
}

/// Evaluates `devShells.<system>.<name>.drvPath` (falling back to the legacy
/// `devShell.<system>` for `default`) of the flake in `project_dir`, with
/// zero Nix binary invocations.
pub fn eval_flake_devshell_drvs(
    project_dir: &Path,
    shell_name: Option<&str>,
    system: &str,
    options: &EvalOptions,
) -> Result<EvaluatedFlakeDevShell, NixEvalError> {
    let target = EvalTarget::DevShell(shell_name.unwrap_or("default").to_owned());
    let outcome = run_job(project_dir, system, options, target)?;
    Ok(EvaluatedFlakeDevShell {
        root_drv_path: outcome.value,
        drv_aterms: outcome.drvs,
        virtual_sources: outcome.sources,
        flake_lock_bytes: outcome.lock_bytes,
        input_store_paths: outcome.inputs,
        warnings: outcome.warnings,
    })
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
