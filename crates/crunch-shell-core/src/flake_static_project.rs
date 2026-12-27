#![forbid(unsafe_code)]

//! Pure `#![no_std]` static Nix flake project analyzer for zero-Nix `mantle migrate-flake`.
//!
//! Handles real-world multi-file Nix repositories without invoking `nix`, `iets`, or the network:
//! - Direct `mkShell` / `mkShellNoCC` / `craneLib.devShell` flakes
//! - `flake-parts` (`perSystem`) and `flake-utils` (`eachDefaultSystem`) flakes
//! - Multi-file devShell delegations (`nix/devShell.nix`, `nix/shell.nix`, `shell.nix`)
//! - `devenv.nix` (`packages = [...]`, `languages.<lang>.enable = true`, `env = { ... }`)
//! - Library / overlay / OS module flakes (`flake-utils`, `fenix`, `nix-darwin`)
//!
//! Tools are only extracted from real devShell bodies (`mkShell { ... }`, `craneLib.devShell
//! { ... }`, `devenv.shells.<name> = { ... }`, and dedicated `shell.nix` / `devShell.nix` /
//! `devenv.nix` files). Nix helper / library identifiers (`writeShellScriptBin`, `fetchurl`,
//! `rustPlatform`, `lib`, `python3Packages`, ...) are rejected so only plausible nixpkgs package
//! attributes survive. A flake is classified [`StaticFlakeKind::DevShell`] /
//! [`StaticFlakeKind::Devenv`] only when such a body yields at least one real tool.
//!
//! `flake.lock` provenance is kept per locked node (`rev`, `narHash`, `type`, `owner`, `repo`,
//! `url`, `lastModified`) instead of bare input names.

use alloc::collections::BTreeMap;
use alloc::collections::BTreeSet;
use alloc::format;
use alloc::string::String;
use alloc::string::ToString;
use alloc::vec::Vec;

use serde::Serialize;

const MAX_FLAKE_FILE_BYTES: usize = 512 * 1024;
const MAX_AUX_FILES: usize = 16;
const MAX_TOOLS: usize = 256;
const MAX_LOCKED_INPUTS: usize = 128;
const MAX_ENV_VARS: usize = 128;
const MAX_DEVSHELL_REGIONS: usize = 64;
const MAX_REGION_BYTES: usize = 128 * 1024;
const MAX_ANCHOR_GAP_BYTES: usize = 256;
const MAX_REGION_CONTINUATIONS: usize = 4;
const MAX_LOCK_FIELD_BYTES: usize = 256;
const MAX_PROVENANCE_ENV_BYTES: usize = 2048;
const MAX_LET_BINDINGS: usize = 128;

/// `pkgs.<ident>.<suffix>` selectors that still denote the package `<ident>` itself.
const PACKAGE_SELECTOR_SUFFIXES: &[&str] = &[
    "bin",
    "out",
    "withPackages",
    "withPlugins",
    "override",
    "overrideAttrs",
    "unwrapped",
];

/// Toolchain overlay inputs that imply concrete devShell tools, but only when the input is
/// declared (flake.nix `inputs` or a root `flake.lock` input, by name or upstream repo) AND one of
/// the needles is referenced inside a real devShell body.
const TOOLCHAIN_INPUTS: &[(&str, &[&str], &[&str])] = &[
    (
        "rust-overlay",
        &[
            "rust-bin",
            "rust-overlay",
            "rustToolchain",
            "rustShellToolchain",
            "mkRustBin",
            "toolchain",
        ],
        &["rustc", "cargo"],
    ),
    ("fenix", &["fenix", "rustToolchain", "toolchain"], &["rustc", "cargo"]),
    ("crane", &["craneLib", "rustToolchain"], &["rustc", "cargo"]),
    ("zig-overlay", &["zigpkgs", "zig-overlay"], &["zig"]),
];

/// devenv `languages.<lang>.enable` toggles mapped to the nixpkgs tools devenv installs.
const DEVENV_LANGUAGE_TOOLS: &[(&str, &[&str])] = &[
    ("languages.rust.enable", &["rustc", "cargo"]),
    ("languages.zig.enable", &["zig"]),
    ("languages.python.enable", &["python3"]),
    ("languages.go.enable", &["go"]),
    ("languages.javascript.enable", &["nodejs"]),
    ("languages.typescript.enable", &["nodejs"]),
    ("languages.c.enable", &["gcc"]),
    ("languages.cplusplus.enable", &["gcc", "clang"]),
];

/// Static structural classification of a migrated Nix flake repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StaticFlakeKind {
    /// Flake declares a `devShells` / `mkShell` environment whose body yields real tools.
    DevShell,
    /// Repository declares a `devenv` environment whose body yields real tools.
    Devenv,
    /// Flake exports `packages` / `apps` without a devShell body that yields real tools.
    PackageFlake,
    /// Flake is a library, overlay, or NixOS/Darwin module collection (`lib`, `overlays`,
    /// `darwinModules`).
    LibraryModule,
}

impl StaticFlakeKind {
    /// Canonical lowercase label for environment provenance markers.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DevShell => "devshell",
            Self::Devenv => "devenv",
            Self::PackageFlake => "package_flake",
            Self::LibraryModule => "library_module",
        }
    }

    /// Whether this kind represents an activatable development environment.
    #[must_use]
    pub const fn is_environment(self) -> bool {
        matches!(self, Self::DevShell | Self::Devenv)
    }
}

/// Fail-closed error type for static Nix flake project analysis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StaticFlakeError {
    /// Neither `flake.nix` nor any auxiliary `.nix` source was provided.
    EmptyProject,
    /// Input exceeded the bounded memory limit.
    InputTooLarge { bytes: usize, max_bytes: usize },
    /// Too many auxiliary `.nix` files were passed.
    TooManyAuxFiles { count: usize, max: usize },
    /// Control character (NUL) detected in Nix source.
    ForbiddenControlByte,
    /// DevShell selector name is empty or unsafe.
    InvalidSelector,
}

impl core::fmt::Display for StaticFlakeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::EmptyProject => write!(f, "no flake.nix or auxiliary nix files provided"),
            Self::InputTooLarge { bytes, max_bytes } => {
                write!(f, "nix source size {bytes} bytes exceeds bound {max_bytes}")
            }
            Self::TooManyAuxFiles { count, max } => {
                write!(f, "auxiliary nix file count {count} exceeds bound {max}")
            }
            Self::ForbiddenControlByte => write!(f, "forbidden NUL byte in nix source"),
            Self::InvalidSelector => write!(f, "invalid devshell selector name"),
        }
    }
}

/// Provenance of one locked `flake.lock` node (`nodes.<name>.locked`).
///
/// String fields are bounded and free of control characters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LockedInput {
    name: String,
    direct: bool,
    #[serde(rename = "type")]
    source_type: Option<String>,
    owner: Option<String>,
    repo: Option<String>,
    url: Option<String>,
    rev: Option<String>,
    #[serde(rename = "narHash")]
    nar_hash: Option<String>,
    #[serde(rename = "lastModified")]
    last_modified: Option<u64>,
}

impl LockedInput {
    /// Lock node key (e.g. `"nixpkgs"`, `"flake-utils_2"`).
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Whether the node is a direct input of the root flake.
    #[must_use]
    pub const fn direct(&self) -> bool {
        self.direct
    }

    /// Locked fetcher type (`github`, `git`, `tarball`, `path`, ...).
    #[must_use]
    pub fn source_type(&self) -> Option<&str> {
        self.source_type.as_deref()
    }

    /// Upstream owner for forge-hosted inputs.
    #[must_use]
    pub fn owner(&self) -> Option<&str> {
        self.owner.as_deref()
    }

    /// Upstream repository name for forge-hosted inputs.
    #[must_use]
    pub fn repo(&self) -> Option<&str> {
        self.repo.as_deref()
    }

    /// Locked URL for `git` / `tarball` inputs.
    #[must_use]
    pub fn url(&self) -> Option<&str> {
        self.url.as_deref()
    }

    /// Locked revision.
    #[must_use]
    pub fn rev(&self) -> Option<&str> {
        self.rev.as_deref()
    }

    /// Locked NAR hash (`sha256-...`).
    #[must_use]
    pub fn nar_hash(&self) -> Option<&str> {
        self.nar_hash.as_deref()
    }

    /// Locked `lastModified` UNIX timestamp.
    #[must_use]
    pub const fn last_modified(&self) -> Option<u64> {
        self.last_modified
    }
}

/// Sealed linear witness proving a Nix flake repository was analyzed statically with zero Nix
/// subprocesses and bounded resource usage.
///
/// ```compile_fail
/// use crunch_shell_core::flake_static_project::VerifiedStaticFlakeProject;
/// fn assert_clone<T: Clone>() {}
/// assert_clone::<VerifiedStaticFlakeProject>();
/// ```
///
/// ```compile_fail
/// use crunch_shell_core::flake_static_project::VerifiedStaticFlakeProject;
/// fn assert_default<T: Default>() {}
/// assert_default::<VerifiedStaticFlakeProject>();
/// ```
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct VerifiedStaticFlakeProject {
    kind: StaticFlakeKind,
    selector: String,
    tools: Vec<String>,
    declared_inputs: Vec<String>,
    locked_inputs: Vec<LockedInput>,
    env_vars: BTreeMap<String, String>,
    hook: Option<String>,
    #[serde(skip)]
    _seal: (),
}

impl VerifiedStaticFlakeProject {
    /// Static classification of the analyzed flake repository.
    #[must_use]
    pub const fn kind(&self) -> StaticFlakeKind {
        self.kind
    }

    /// Resolved devShell selector name (e.g. `"default"`).
    #[must_use]
    pub fn selector(&self) -> &str {
        &self.selector
    }

    /// Deterministically sorted nixpkgs package attribute names.
    ///
    /// For [`StaticFlakeKind::DevShell`] / [`StaticFlakeKind::Devenv`] these are the tools found in
    /// real devShell bodies; otherwise they are the `pkgs.<attr>` package references found anywhere
    /// in the flake (informational only).
    #[must_use]
    pub fn tools(&self) -> &[String] {
        &self.tools
    }

    /// Deterministically sorted input names declared in `flake.nix` (`inputs.<name>` /
    /// `inputs = { <name> = ...; }`).
    #[must_use]
    pub fn declared_inputs(&self) -> &[String] {
        &self.declared_inputs
    }

    /// Per-node `flake.lock` provenance, sorted by node name.
    #[must_use]
    pub fn locked_inputs(&self) -> &[LockedInput] {
        &self.locked_inputs
    }

    /// Deterministically sorted environment variables extracted statically.
    #[must_use]
    pub fn env_vars(&self) -> &BTreeMap<String, String> {
        &self.env_vars
    }

    /// Optional static shell hook summary.
    #[must_use]
    pub fn hook(&self) -> Option<&str> {
        self.hook.as_deref()
    }
}

/// A brace-delimited devShell body and whether it is a devenv module.
struct DevShellRegion<'a> {
    is_devenv: bool,
    body: &'a str,
}

/// Analyze a Nix flake repository (`flake.nix`, bounded auxiliary `.nix` files, and optional
/// `flake.lock` JSON) purely statically with zero Nix subprocesses and zero network access.
pub fn analyze_static_flake_project(
    flake_nix: Option<&str>,
    aux_nix_files: &[(&str, &str)],
    flake_lock_json: Option<&str>,
    selector: &str,
) -> Result<VerifiedStaticFlakeProject, StaticFlakeError> {
    if aux_nix_files.len() > MAX_AUX_FILES {
        return Err(StaticFlakeError::TooManyAuxFiles {
            count: aux_nix_files.len(),
            max: MAX_AUX_FILES,
        });
    }
    let trimmed_sel = selector.trim();
    if trimmed_sel.is_empty()
        || trimmed_sel.len() > 64
        || !trimmed_sel.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.')
    {
        return Err(StaticFlakeError::InvalidSelector);
    }

    let mut combined_sources: Vec<(&str, &str)> = Vec::new();
    if let Some(src) = flake_nix {
        validate_nix_bytes(src)?;
        if !src.trim().is_empty() {
            combined_sources.push(("flake.nix", src));
        }
    }
    for &(label, src) in aux_nix_files {
        validate_nix_bytes(src)?;
        if !src.trim().is_empty() {
            combined_sources.push((label, src));
        }
    }
    if combined_sources.is_empty() {
        return Err(StaticFlakeError::EmptyProject);
    }

    let mut shell_tools: BTreeSet<String> = BTreeSet::new();
    let mut devenv_tools: BTreeSet<String> = BTreeSet::new();
    let mut package_refs: BTreeSet<String> = BTreeSet::new();
    let mut env_vars: BTreeMap<String, String> = BTreeMap::new();
    let mut declared_set: BTreeSet<String> = BTreeSet::new();

    // 1. Clean comments (`# ...`, `/* ... */`) and blank out `'' ... ''` multiline string interiors
    //    (e.g. `shellHook` bash text and `mkOption` doc examples) so they never leak fake tools or
    //    corrupt brace/bracket depth, while raw source is still used for `export VAR=...` env.
    let cleaned: Vec<(&str, String)> = combined_sources
        .iter()
        .map(|&(label, src)| {
            if label.ends_with("devshell.toml") {
                (label, strip_line_comments(src))
            } else {
                (label, strip_comments_and_multiline_strings(src))
            }
        })
        .collect();

    // 2. Strict `flake_migrate::migrate_flake_nix` (devShell-scoped token parser) on cleaned Nix.
    for (label, text) in &cleaned {
        if label.ends_with("devshell.toml") {
            continue;
        }
        if let Ok(strict_witness) = crate::flake_migrate::migrate_flake_nix(text, "migrated/flake") {
            for tool in strict_witness.tools() {
                insert_tool(&mut shell_tools, tool.source_attr.as_str());
            }
            for pkg in strict_witness.pkgconfig_deps() {
                insert_tool(&mut shell_tools, pkg.source_attr.as_str());
            }
            for (k, v) in strict_witness.env_vars() {
                if env_vars.len() < MAX_ENV_VARS {
                    env_vars.insert(k.clone(), v.clone());
                }
            }
        }
    }

    // 3. Locate real devShell bodies per file with file-local `let` scoping (preventing cross-file
    //    `let` variable collisions).
    let mut regions: Vec<(usize, DevShellRegion<'_>)> = Vec::new();
    let mut per_file_lets: Vec<(BTreeMap<String, Vec<String>>, BTreeSet<String>)> = Vec::with_capacity(cleaned.len());
    let mut has_packages = false;
    for (file_idx, (label, text)) in cleaned.iter().enumerate() {
        let mut file_let_bindings: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut file_local_names: BTreeSet<String> = BTreeSet::new();
        if label.ends_with("devshell.toml") {
            extract_devshell_toml_tools(text, &mut shell_tools);
            per_file_lets.push((file_let_bindings, file_local_names));
            continue;
        }
        if label.ends_with("devenv.nix") {
            push_indexed_region(&mut regions, file_idx, true, text);
        } else if is_dedicated_shell_file(label) && !is_option_schema_module(text) {
            push_indexed_region(&mut regions, file_idx, false, text);
        }
        for region in find_devshell_regions(text) {
            push_indexed_region(&mut regions, file_idx, region.is_devenv, region.body);
        }
        extract_let_bindings(text, &mut file_let_bindings, &mut file_local_names);
        if declares_packages(text) {
            has_packages = true;
        }
        extract_pkgs_refs(text, &mut package_refs);
        extract_declared_inputs(text, &mut declared_set);
        per_file_lets.push((file_let_bindings, file_local_names));
    }
    for &(_, src) in &combined_sources {
        extract_env_from_nix(src, &mut env_vars);
    }

    for (file_idx, region) in &regions {
        let (file_let_bindings, file_local_names) = &per_file_lets[*file_idx];
        let mut region_tools: BTreeSet<String> = BTreeSet::new();
        extract_region_tools(region.body, file_let_bindings, file_local_names, &mut region_tools);
        extract_devenv_languages(region.body, &mut region_tools);
        for local_name in file_local_names {
            if file_let_bindings.get(local_name).is_some_and(|v| !v.is_empty()) {
                region_tools.remove(local_name);
            }
        }
        let target = if region.is_devenv {
            &mut devenv_tools
        } else {
            &mut shell_tools
        };
        for tool in region_tools {
            insert_tool(target, &tool);
        }
    }

    let locked_inputs = flake_lock_json
        .filter(|lock| lock.len() <= MAX_FLAKE_FILE_BYTES && !lock.as_bytes().contains(&0))
        .map(parse_lock_provenance)
        .unwrap_or_default();

    // 4. Toolchain overlays only count when declared AND referenced inside a devShell body (or a
    //    same-file `let` binding pulled into that devShell body).
    for &(input_key, needles, implied) in TOOLCHAIN_INPUTS {
        if !is_input_declared(input_key, &declared_set, &locked_inputs) {
            continue;
        }
        let referenced = regions.iter().any(|(file_idx, r)| {
            let (file_let_bindings, _) = &per_file_lets[*file_idx];
            needles.iter().any(|needle| contains_word(r.body, needle))
                || file_let_bindings.iter().any(|(var, raw_items)| {
                    contains_word(r.body, var) && raw_items.iter().any(|item| needles.contains(&item.as_str()))
                })
        });
        if referenced {
            for &tool in implied {
                insert_tool(&mut shell_tools, tool);
            }
        }
    }

    let kind = if !shell_tools.is_empty() {
        StaticFlakeKind::DevShell
    } else if !devenv_tools.is_empty() {
        StaticFlakeKind::Devenv
    } else if has_packages {
        StaticFlakeKind::PackageFlake
    } else {
        StaticFlakeKind::LibraryModule
    };

    let tools: Vec<String> = if kind.is_environment() {
        shell_tools.into_iter().chain(devenv_tools).collect::<BTreeSet<_>>().into_iter().collect()
    } else {
        package_refs.into_iter().collect()
    };

    insert_env(&mut env_vars, "MANTLE_FLAKE_KIND", kind.as_str().to_string());
    insert_env(&mut env_vars, "MANTLE_MIGRATED_STATIC", "1".to_string());
    let mut input_names: BTreeSet<String> = declared_set.clone();
    for locked in locked_inputs.iter().filter(|l| l.direct) {
        input_names.insert(locked.name.clone());
    }
    if !input_names.is_empty() {
        let joined = input_names.into_iter().collect::<Vec<_>>().join(",");
        insert_env(&mut env_vars, "MANTLE_FLAKE_INPUTS", joined.chars().take(512).collect());
    }
    if let Some(provenance) = render_lock_provenance(&locked_inputs) {
        insert_env(&mut env_vars, "MANTLE_FLAKE_LOCK_PROVENANCE", provenance);
    }

    let hook = Some(format!(
        "# static zero-Nix migration (kind={}, tools={}, locked_inputs={})",
        kind.as_str(),
        tools.len(),
        locked_inputs.len()
    ));

    Ok(VerifiedStaticFlakeProject {
        kind,
        selector: trimmed_sel.to_string(),
        tools,
        declared_inputs: declared_set.into_iter().collect(),
        locked_inputs,
        env_vars,
        hook,
        _seal: (),
    })
}

fn insert_env(env_vars: &mut BTreeMap<String, String>, key: &str, value: String) {
    if env_vars.len() < MAX_ENV_VARS || env_vars.contains_key(key) {
        env_vars.insert(key.to_string(), value);
    }
}

fn is_dedicated_shell_file(label: &str) -> bool {
    let base = label.rsplit('/').next().unwrap_or(label);
    matches!(base, "shell.nix" | "devShell.nix" | "devshell.nix")
}

/// Reject NixOS / flake-parts option-definition modules (e.g. `modules/devShells.nix` declaring
/// `options.perSystem.devShells = mkOption { ... }`) so doc examples are never mistaken for a
/// project's devShell.
fn is_option_schema_module(text: &str) -> bool {
    contains_word(text, "mkOption") || contains_word(text, "mkFlakeOption")
}

fn push_indexed_region<'a>(
    regions: &mut Vec<(usize, DevShellRegion<'a>)>,
    file_idx: usize,
    is_devenv: bool,
    body: &'a str,
) {
    if regions.len() < MAX_DEVSHELL_REGIONS {
        regions.push((file_idx, DevShellRegion { is_devenv, body }));
    }
}

fn validate_nix_bytes(src: &str) -> Result<(), StaticFlakeError> {
    if src.len() > MAX_FLAKE_FILE_BYTES {
        return Err(StaticFlakeError::InputTooLarge {
            bytes: src.len(),
            max_bytes: MAX_FLAKE_FILE_BYTES,
        });
    }
    if src.as_bytes().contains(&0) {
        return Err(StaticFlakeError::ForbiddenControlByte);
    }
    Ok(())
}

fn insert_tool(set: &mut BTreeSet<String>, value: &str) {
    if set.len() < MAX_TOOLS && is_real_pkg_ident(value) {
        set.insert(value.to_string());
    }
}

const fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn is_safe_pkg_ident(s: &str) -> bool {
    if s.is_empty() || s.len() > 64 {
        return false;
    }
    let first = s.as_bytes()[0];
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    if !s.bytes().all(is_ident_byte) {
        return false;
    }
    !matches!(
        s,
        "let"
            | "in"
            | "with"
            | "rec"
            | "or"
            | "assert"
            | "pkgs"
            | "self"
            | "super"
            | "inputs"
            | "system"
            | "config"
            | "options"
            | "true"
            | "false"
            | "null"
            | "if"
            | "then"
            | "else"
            | "inherit"
            | "import"
            | "builtins"
            | "final"
            | "prev"
            | "optionals"
            | "optional"
            | "packages"
            | "buildInputs"
            | "nativeBuildInputs"
            | "inputsFrom"
            | "default"
            | "overlay"
            | "overlays"
            | "devShells"
            | "devShell"
            | "checks"
            | "formatter"
            | "perSystem"
    )
}

/// Nix helper / library / package-set identifiers that are never runnable tools.
fn is_nix_helper_ident(s: &str) -> bool {
    const EXACT: &[&str] = &[
        "lib",
        "darwin",
        "xorg",
        "gnome",
        "qt5",
        "qt6",
        "nixos",
        "testers",
        "writers",
        "formats",
        "path",
        "hostPlatform",
        "targetPlatform",
        "buildPlatform",
        "symlinkJoin",
        "linkFarm",
        "nixosTest",
        "dockerTools",
        "substitute",
        "substituteAll",
        "replaceVars",
        "nix-gitignore",
        "gitignoreSource",
        "newScope",
        "recurseIntoAttrs",
        "emptyDirectory",
        "emptyFile",
        "importCargoLock",
        "craneLib",
        "rust-bin",
        "fenix",
        "zigpkgs",
        "callPackage",
        "callPackages",
        "fetchurl",
        "fetchgit",
        "fetchzip",
        "fetchpatch",
        "fetchpatch2",
        "fetchsvn",
        "fetchhg",
        "fetchcvs",
        "fetchdarcs",
        "fetchtorrent",
        "fetchipfs",
        "fetchs3",
        "fetchdocker",
        "haskell",
        "nodePackages",
        "nodePackages_latest",
        "vimPlugins",
        "vimUtils",
        "srcOnly",
        "cleanSource",
        "cleanSourceWith",
        "overrideCC",
        "wrapCC",
        "wrapBintoolsWith",
        "requireFile",
        "autoPatchelfHook",
        "copyDesktopItems",
        "makeDesktopItem",
        "installShellFiles",
        "nix-update-script",
        "unstableGitUpdater",
        "rust",
        "toolchain",
        "deps",
        "commonArgs",
        "nativeDeps",
        "checkTools",
        "shellHook",
        "runtimeInputs",
        "propagatedBuildInputs",
        "checkInputs",
    ];
    if EXACT.contains(&s) {
        return true;
    }
    const UPPER_PREFIXES: &[&str] = &[
        "write", "fetch", "build", "make", "mk", "run", "with", "import", "wrap", "wrapped", "link",
    ];
    let bytes = s.as_bytes();
    for prefix in UPPER_PREFIXES {
        if let Some(rest) = s.strip_prefix(prefix)
            && rest.as_bytes().first().is_some_and(u8::is_ascii_uppercase)
        {
            return true;
        }
    }
    if s.starts_with("stdenv") || s.starts_with("callPackage") || s.starts_with("runCommand") {
        return true;
    }
    if s.starts_with("pkgs") && bytes.get(4).is_some_and(u8::is_ascii_uppercase) {
        return true;
    }
    s.ends_with("Packages")
        || s.ends_with("Plugins")
        || s.ends_with("Platform")
        || s.ends_with("Stdenv")
        || s.ends_with("Tools")
        || s.ends_with("Hook")
        || s.ends_with("Toolchain")
        || s.contains("Packages_")
}

fn is_real_pkg_ident(s: &str) -> bool {
    is_safe_pkg_ident(s) && !is_nix_helper_ident(s)
}

fn strip_line_comment(line: &str) -> &str {
    let mut in_quote = false;
    for (idx, b) in line.bytes().enumerate() {
        if b == b'"' {
            in_quote = !in_quote;
        } else if b == b'#' && !in_quote {
            return &line[..idx];
        }
    }
    line
}

fn strip_line_comments(src: &str) -> String {
    let mut cleaned = String::with_capacity(src.len());
    for line in src.lines() {
        cleaned.push_str(strip_line_comment(line));
        cleaned.push('\n');
    }
    cleaned
}

/// Strip `# ...` line comments, `/* ... */` block comments, and blank out `'' ... ''` indented
/// multiline string interiors (`'' ''`) while respecting double-quoted strings, multi-byte UTF-8
/// characters, and Nix `''` escapes (`'''`, `''$`, `''\`).
#[must_use]
pub fn strip_comments_and_multiline_strings(src: &str) -> String {
    let bytes = src.as_bytes();
    let mut out = String::with_capacity(src.len());
    let mut i = 0usize;
    let mut in_dq = false;
    while i < bytes.len() {
        if in_dq {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                out.push('\\');
                if let Some(next_ch) = src[i + 1..].chars().next() {
                    out.push(next_ch);
                    i += 1 + next_ch.len_utf8();
                } else {
                    i += 1;
                }
                continue;
            }
            if bytes[i] == b'"' {
                in_dq = false;
            }
            let ch = src[i..].chars().next().unwrap_or(' ');
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        // Line comment `# ...`
        if bytes[i] == b'#' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comment `/* ... */`
        if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            out.push(' ');
            continue;
        }
        // Indented multiline string `'' ... ''`
        if bytes[i] == b'\'' && bytes.get(i + 1) == Some(&b'\'') {
            out.push_str("'' ''");
            i += 2;
            while i < bytes.len() {
                if bytes[i] == b'\'' && bytes.get(i + 1) == Some(&b'\'') {
                    match bytes.get(i + 2) {
                        Some(b'\'' | b'$') => {
                            i += 3;
                            continue;
                        }
                        Some(b'\\') => {
                            if let Some(next_ch) = src.get(i + 3..).and_then(|s| s.chars().next()) {
                                i += 3 + next_ch.len_utf8();
                            } else {
                                i = bytes.len();
                            }
                            continue;
                        }
                        _ => {
                            i += 2;
                            break;
                        }
                    }
                }
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            continue;
        }
        if bytes[i] == b'"' {
            in_dq = true;
            out.push('"');
            i += 1;
            continue;
        }
        let ch = src[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// True when `needle` occurs in `haystack` delimited by non-identifier bytes.
fn contains_word(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let bytes = haystack.as_bytes();
    let mut from = 0;
    while let Some(rel) = haystack.get(from..).and_then(|tail| tail.find(needle)) {
        let at = from + rel;
        let end = at + needle.len();
        let left_ok = at == 0 || !is_ident_byte(bytes[at - 1]);
        let right_ok = end >= bytes.len() || !is_ident_byte(bytes[end]);
        if left_ok && right_ok {
            return true;
        }
        from = at + 1;
    }
    false
}

/// Index of the `}` matching the `{` at `open`, bounded by [`MAX_REGION_BYTES`].
fn match_brace(bytes: &[u8], open: usize) -> Option<usize> {
    let limit = open.saturating_add(MAX_REGION_BYTES).min(bytes.len());
    let mut depth = 0usize;
    for (idx, &b) in bytes.iter().enumerate().take(limit).skip(open) {
        match b {
            b'{' => depth += 1,
            b'}' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(idx);
                }
            }
            _ => {}
        }
    }
    None
}

fn skip_ws(bytes: &[u8], mut idx: usize) -> usize {
    while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
        idx += 1;
    }
    idx
}

/// The anchor text (from `anchor_start`) plus the `{ ... }` attrset body following byte `start`,
/// extended over `{ args }: { ... }` lambdas and `.override { ... } { ... }` chains.
fn brace_region_after(text: &str, anchor_start: usize, start: usize) -> Option<&str> {
    let bytes = text.as_bytes();
    let limit = start.saturating_add(MAX_ANCHOR_GAP_BYTES).min(bytes.len());
    let mut idx = start;
    let open = loop {
        if idx >= limit {
            return None;
        }
        match bytes[idx] {
            b'{' => break idx,
            b';' | b'}' | b']' => return None,
            _ => idx += 1,
        }
    };
    let mut close = match_brace(bytes, open)?;
    for _ in 0..MAX_REGION_CONTINUATIONS {
        let mut next = skip_ws(bytes, close + 1);
        if next < bytes.len() && (bytes[next] == b':' || bytes[next] == b')') {
            next = skip_ws(bytes, next + 1);
        }
        if next < bytes.len() && bytes[next] == b'{' && next - open < MAX_REGION_BYTES {
            close = match_brace(bytes, next)?;
        } else {
            break;
        }
    }
    text.get(anchor_start.min(open)..=close)
}

/// Locate devShell bodies: `mkShell*` / `devenv.lib.mkShell` / `<x>Lib.devShell` / `devenv.shells`.
fn find_devshell_regions(text: &str) -> Vec<DevShellRegion<'_>> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();

    let mut from = 0;
    while let Some(rel) = text.get(from..).and_then(|tail| tail.find("mkShell")) {
        let at = from + rel;
        let mut end = at + "mkShell".len();
        from = end;
        if at > 0 && (bytes[at - 1].is_ascii_alphanumeric() || bytes[at - 1] == b'_') {
            continue;
        }
        while end < bytes.len() && is_ident_byte(bytes[end]) {
            end += 1;
        }
        let is_devenv = text[..at].ends_with("devenv.lib.");
        if let Some(body) = brace_region_after(text, at, end) {
            out.push(DevShellRegion { is_devenv, body });
        }
        if out.len() >= MAX_DEVSHELL_REGIONS {
            return out;
        }
    }

    for (anchor, is_devenv) in [("Lib.devShell", false), ("devenv.shells", true)] {
        let mut from = 0;
        while let Some(rel) = text.get(from..).and_then(|tail| tail.find(anchor)) {
            let at = from + rel;
            let end = at + anchor.len();
            from = end;
            if end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
                continue;
            }
            let mut receiver_start = at;
            while receiver_start > 0 && is_ident_byte(bytes[receiver_start - 1]) {
                receiver_start -= 1;
            }
            if let Some(body) = brace_region_after(text, receiver_start, end) {
                out.push(DevShellRegion { is_devenv, body });
            }
            if out.len() >= MAX_DEVSHELL_REGIONS {
                return out;
            }
        }
    }
    out
}

fn declares_packages(text: &str) -> bool {
    const BUILDERS: &[&str] = &[
        "mkDerivation",
        "buildRustPackage",
        "buildGoModule",
        "buildNpmPackage",
        "buildPythonPackage",
        "buildPythonApplication",
        "buildPackage",
        "callPackage",
        "apps.",
    ];
    text.contains("packages.")
        || text.contains("packages =")
        || text.contains("packages=")
        || BUILDERS.iter().any(|needle| text.contains(needle))
}

/// `pkgs.<attr>` references (word-bounded `pkgs`, rejecting deeper attrset selections).
fn extract_pkgs_refs(text: &str, out: &mut BTreeSet<String>) {
    let bytes = text.as_bytes();
    let mut from = 0;
    while let Some(rel) = text.get(from..).and_then(|tail| tail.find("pkgs.")) {
        let at = from + rel;
        let start = at + "pkgs.".len();
        let mut end = start;
        while end < bytes.len() && is_ident_byte(bytes[end]) {
            end += 1;
        }
        from = end.max(start);
        let bounded = at == 0 || !(is_ident_byte(bytes[at - 1]) || bytes[at - 1] == b'\'');
        if !bounded || end == start {
            continue;
        }
        let selects_deeper = if end < bytes.len() && bytes[end] == b'.' {
            let seg_start = end + 1;
            let mut seg_end = seg_start;
            while seg_end < bytes.len() && is_ident_byte(bytes[seg_end]) {
                seg_end += 1;
            }
            !PACKAGE_SELECTOR_SUFFIXES.contains(&&text[seg_start..seg_end])
        } else {
            false
        };
        if !selects_deeper {
            insert_tool(out, &text[start..end]);
        }
    }
}

/// Tools inside one devShell body: `pkgs.<attr>` refs, `inherit (pkgs) ...;` lists, top-level
/// elements of `packages` / `buildInputs` / `nativeBuildInputs` / `checkInputs` chained list
/// expressions (including `++ [ ... ]` and `++ lib.optionals ... [ ... ]`), and referenced
/// `let`-bound package lists.
fn extract_region_tools(
    region: &str,
    let_bindings: &BTreeMap<String, Vec<String>>,
    local_let_names: &BTreeSet<String>,
    out: &mut BTreeSet<String>,
) {
    extract_pkgs_refs(region, out);
    extract_inherit_pkgs(region, out);
    let bytes = region.as_bytes();
    for anchor in [
        "packages",
        "buildInputs",
        "nativeBuildInputs",
        "checkInputs",
        "propagatedBuildInputs",
    ] {
        let mut search_from = 0;
        while let Some(rel_pos) = region.get(search_from..).and_then(|tail| tail.find(anchor)) {
            let at = search_from + rel_pos;
            let pos = at + anchor.len();
            search_from = pos;
            if at > 0 && (is_ident_byte(bytes[at - 1]) || bytes[at - 1] == b'.') {
                continue;
            }
            if pos < bytes.len() && is_ident_byte(bytes[pos]) {
                continue;
            }
            let tail = &region[pos..];
            let Some(eq_pos) = tail.find('=') else {
                break;
            };
            if eq_pos > 24 || tail[..eq_pos].contains(';') || tail[..eq_pos].contains('\n') {
                continue;
            }
            let after_eq = &tail[eq_pos + 1..];
            if after_eq.trim_start().starts_with('(') && after_eq.trim_start().starts_with("()") {
                // Reject bash `local packages=()` lines inside shellHook.
                continue;
            }
            let rhs = slice_nix_statement(after_eq);
            extract_expr_lists_and_refs(rhs, let_bindings, local_let_names, out);
        }
    }
}

/// Slice a Nix attribute assignment RHS up to its terminating `;` at depth 0 (skipping `with ...;`
/// prefixes, strings, and nested brackets/braces/parens).
fn slice_nix_statement(after_eq: &str) -> &str {
    let bytes = after_eq.as_bytes();
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut in_string = false;
    let mut idx = 0usize;
    let limit = bytes.len().min(MAX_REGION_BYTES);
    while idx < limit {
        let b = bytes[idx];
        if in_string {
            if b == b'\\' {
                idx += 2;
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            idx += 1;
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => {
                if brace == 0 && paren == 0 && bracket == 0 {
                    return &after_eq[..idx];
                }
                brace = brace.saturating_sub(1);
            }
            b';' if paren == 0 && bracket == 0 && brace == 0 => {
                // Keep going past `with <scope>;` prefixes (e.g. `packages = with pkgs; [ ... ];`).
                let before = after_eq[..idx].trim_end();
                if ends_with_nix_with_clause(before) {
                    idx += 1;
                    continue;
                }
                return &after_eq[..idx];
            }
            _ => {}
        }
        idx += 1;
    }
    &after_eq[..limit]
}

fn ends_with_nix_with_clause(prefix: &str) -> bool {
    // Check the last segment after `;`, `(`, `:`, or newline for `with <ident(.ident)*>`
    // (handles both `packages = with pkgs; [...]` and `runtimeInputs = pkgs: with pkgs; [...]`).
    let tail = prefix.rsplit(|c| matches!(c, ';' | '(' | ':' | '\n')).next().unwrap_or(prefix).trim();
    let tail = tail.rsplit("++").next().unwrap_or(tail).trim();
    tail.strip_prefix("with ").is_some_and(|scope| {
        let scope = scope.trim();
        !scope.is_empty() && scope.bytes().all(|b| is_ident_byte(b) || b == b'.' || b == b'\'')
    })
}

/// Extract every `[ ... ]` list in a Nix RHS expression (`[ a b ] ++ lib.optionals ... [ c ]`),
/// plus expand any referenced `let`-bound package list variable (`packages = nativeDeps ++ ...`).
fn extract_expr_lists_and_refs(
    rhs: &str,
    let_bindings: &BTreeMap<String, Vec<String>>,
    local_let_names: &BTreeSet<String>,
    out: &mut BTreeSet<String>,
) {
    let bytes = rhs.as_bytes();
    let mut in_string = false;
    let mut idx = 0usize;
    let mut brace = 0usize;
    while idx < bytes.len() {
        let b = bytes[idx];
        if in_string {
            if b == b'\\' {
                idx += 2;
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            idx += 1;
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b'[' if brace == 0 && bytes.get(idx + 1) != Some(&b'[') => {
                let mut local_raw = BTreeSet::new();
                let consumed = extract_list_tools_bounded(&rhs[idx + 1..], &mut local_raw);
                for item in local_raw {
                    if let Some(expanded) = let_bindings.get(&item) {
                        for tool in expanded {
                            if !local_let_names.contains(tool) {
                                insert_tool(out, tool);
                            }
                        }
                    } else if !local_let_names.contains(&item) {
                        insert_tool(out, &item);
                    }
                }
                idx += 1 + consumed;
                continue;
            }
            _ => {}
        }
        idx += 1;
    }

    // Expand `let`-bound package list identifiers referenced at top level of `rhs`
    // (e.g. `packages = packages ++ ...`, `packages = runtimeInputs pkgs`, `++ nativeDeps`).
    for (var, items) in let_bindings {
        if !items.is_empty() && contains_word(rhs, var) {
            for item in items {
                if !local_let_names.contains(item) {
                    insert_tool(out, item);
                }
            }
        }
    }
}

/// Extract `inherit (pkgs) tool1 tool2 ...;` identifiers inside a devShell region.
fn extract_inherit_pkgs(region: &str, out: &mut BTreeSet<String>) {
    let bytes = region.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = region.get(from..).and_then(|tail| tail.find("inherit")) {
        let at = from + rel;
        let after = at + "inherit".len();
        from = after;
        if at > 0 && is_ident_byte(bytes[at - 1]) {
            continue;
        }
        if after < bytes.len() && is_ident_byte(bytes[after]) {
            continue;
        }
        let open = skip_ws(bytes, after);
        if open >= bytes.len() || bytes[open] != b'(' {
            continue;
        }
        let Some(close_rel) = region[open + 1..].find(')') else {
            continue;
        };
        let scope = region[open + 1..open + 1 + close_rel].trim();
        let is_pkg_scope = scope == "pkgs" || scope.ends_with(".pkgs") || scope.starts_with("pkgs.");
        if !is_pkg_scope {
            continue;
        }
        let body_start = open + 1 + close_rel + 1;
        let Some(semi_rel) = region[body_start..].find(';') else {
            continue;
        };
        let names = &region[body_start..body_start + semi_rel];
        for tok in names.split_whitespace() {
            insert_tool(out, tok);
        }
        from = body_start + semi_rel + 1;
    }
}

/// Extract simple `let`-bound variable names and their list-literal items from a Nix source
/// (e.g. `packages = with pkgs; [ ... ];`, `nativeDeps = with pkgs; [ ... ] ++ ...;`,
/// `runtimeInputs = pkgs: with pkgs; [ ... ];`).
fn extract_let_bindings(text: &str, bindings: &mut BTreeMap<String, Vec<String>>, local_names: &mut BTreeSet<String>) {
    let bytes = text.as_bytes();
    let mut from = 0usize;
    while let Some(rel) = text.get(from..).and_then(|tail| tail.find("let")) {
        let at = from + rel;
        let after = at + 3;
        from = after;
        if at > 0 && (is_ident_byte(bytes[at - 1]) || bytes[at - 1] == b'.') {
            continue;
        }
        if after >= bytes.len() || !bytes[after].is_ascii_whitespace() {
            continue;
        }
        let Some(in_pos) = find_matching_let_in(text, after) else {
            continue;
        };
        parse_let_block(&text[after..in_pos], bindings, local_names);
    }
}

/// Find the `in` keyword matching a `let` starting at `start`, tracking nested `let`/`in` and
/// brackets/braces/parens.
fn find_matching_let_in(text: &str, start: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let limit = start.saturating_add(MAX_REGION_BYTES).min(bytes.len());
    let mut let_depth = 1usize;
    let mut bracket_depth = 0usize;
    let mut in_string = false;
    let mut idx = start;
    while idx < limit {
        let b = bytes[idx];
        if in_string {
            if b == b'\\' {
                idx += 2;
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            idx += 1;
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' | b'[' | b'(' => bracket_depth += 1,
            b'}' | b']' | b')' => bracket_depth = bracket_depth.saturating_sub(1),
            _ if bracket_depth == 0 && (b.is_ascii_alphabetic() || b == b'_') => {
                let tok_start = idx;
                while idx < limit && is_ident_byte(bytes[idx]) {
                    idx += 1;
                }
                let word = &text[tok_start..idx];
                if word == "let" {
                    let_depth += 1;
                } else if word == "in" {
                    let_depth -= 1;
                    if let_depth == 0 {
                        return Some(tok_start);
                    }
                }
                continue;
            }
            _ => {}
        }
        idx += 1;
    }
    None
}

fn parse_let_block(block: &str, bindings: &mut BTreeMap<String, Vec<String>>, local_names: &mut BTreeSet<String>) {
    let bytes = block.as_bytes();
    let mut idx = 0usize;
    while idx < bytes.len() && bindings.len() < MAX_LET_BINDINGS {
        idx = skip_ws(bytes, idx);
        if idx >= bytes.len() {
            break;
        }
        if !(bytes[idx].is_ascii_alphabetic() || bytes[idx] == b'_') {
            // Advance past any unexpected token to next statement `;`.
            if let Some(semi) = block[idx..].find(';') {
                idx += semi + 1;
            } else {
                break;
            }
            continue;
        }
        let name_start = idx;
        while idx < bytes.len() && is_ident_byte(bytes[idx]) {
            idx += 1;
        }
        let name = &block[name_start..idx];
        if name == "inherit" {
            if let Some(semi) = block[idx..].find(';') {
                idx += semi + 1;
            } else {
                break;
            }
            continue;
        }
        let eq = skip_ws(bytes, idx);
        if eq >= bytes.len() || bytes[eq] != b'=' {
            if let Some(semi) = block[eq..].find(';') {
                idx = eq + semi + 1;
            } else {
                break;
            }
            continue;
        }
        let after_eq = &block[eq + 1..];
        let rhs = slice_nix_statement(after_eq);
        let consumed = rhs.len();

        if !name.is_empty() && name.len() <= 64 {
            local_names.insert(name.to_string());
            let mut items: BTreeSet<String> = BTreeSet::new();
            extract_all_lists_raw(rhs, &mut items);
            if !items.is_empty() {
                let entry = bindings.entry(name.to_string()).or_default();
                for item in items {
                    if !entry.contains(&item) && entry.len() < MAX_TOOLS {
                        entry.push(item);
                    }
                }
            }
        }

        idx = eq + 1 + consumed;
        if idx < bytes.len() && bytes[idx] == b';' {
            idx += 1;
        }
    }
}

/// Extract raw candidate package tokens from all `[ ... ]` list literals inside `expr` (used for
/// `let`-bound package lists, retaining toolchain identifiers like `rustShellToolchain` so
/// `TOOLCHAIN_INPUTS` can match them before helper filtering).
fn extract_all_lists_raw(expr: &str, out: &mut BTreeSet<String>) {
    let bytes = expr.as_bytes();
    let mut in_string = false;
    let mut brace = 0usize;
    let mut idx = 0usize;
    while idx < bytes.len() {
        let b = bytes[idx];
        if in_string {
            if b == b'\\' {
                idx += 2;
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            idx += 1;
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b'[' if brace == 0 && bytes.get(idx + 1) != Some(&b'[') => {
                let consumed = extract_list_tools_bounded(&expr[idx + 1..], out);
                idx += 1 + consumed;
                continue;
            }
            _ => {}
        }
        idx += 1;
    }
}

/// Extract package names from a `numtide/devshell` `devshell.toml` file (`packages = [ ... ]`,
/// `packagesFrom = [ ... ]`, and `[[commands]] package = "..."`).
fn extract_devshell_toml_tools(text: &str, out: &mut BTreeSet<String>) {
    let mut in_pkg_array = false;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if in_pkg_array {
            extract_quoted_tools(line, out);
            if line.contains(']') {
                in_pkg_array = false;
            }
            continue;
        }
        if let Some((lhs, rhs)) = line.split_once('=') {
            let key = lhs.trim();
            let val = rhs.trim();
            if matches!(key, "packages" | "packagesFrom") && val.starts_with('[') {
                extract_quoted_tools(val, out);
                if !val.contains(']') {
                    in_pkg_array = true;
                }
            } else if key == "package" {
                extract_quoted_tools(val, out);
            }
        }
    }
}

fn extract_quoted_tools(line: &str, out: &mut BTreeSet<String>) {
    let mut rest = line;
    while let Some(open) = rest.find('"') {
        rest = &rest[open + 1..];
        let Some(close) = rest.find('"') else {
            break;
        };
        let candidate = rest[..close].trim();
        let candidate = candidate.strip_prefix("pkgs.").unwrap_or(candidate);
        insert_tool(out, candidate);
        rest = &rest[close + 1..];
    }
}

/// Top-level identifiers of a Nix list body (up to its closing `]`), returning bytes consumed
/// through the closing `]`. Preserves toolchain identifiers so callers can inspect them before
/// helper filtering.
fn extract_list_tools_bounded(list_body: &str, out: &mut BTreeSet<String>) -> usize {
    let bytes = list_body.as_bytes();
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut in_string = false;
    let mut tok_start: Option<usize> = None;
    let mut idx = 0;
    while idx <= bytes.len() {
        let b = bytes.get(idx).copied().unwrap_or(b' ');
        if in_string {
            if b == b'\\' {
                idx += 2;
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            idx += 1;
            continue;
        }
        let is_tok = is_ident_byte(b) || b == b'.' || b == b'\'';
        if is_tok && idx < bytes.len() {
            if tok_start.is_none() {
                tok_start = Some(idx);
            }
            idx += 1;
            continue;
        }
        if let Some(start) = tok_start.take()
            && paren == 0
            && bracket == 0
            && brace == 0
        {
            accept_list_token_raw(&list_body[start..idx], out);
        }
        match b {
            b'"' => in_string = true,
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => {
                if bracket == 0 {
                    return idx + 1;
                }
                bracket -= 1;
            }
            _ => {}
        }
        idx += 1;
    }
    bytes.len()
}

fn accept_list_token_raw(token: &str, out: &mut BTreeSet<String>) {
    let token = match token.strip_prefix('.') {
        Some("dev" | "out" | "bin" | "lib" | "man" | "doc" | "info" | "static") => return,
        Some(rest) => rest,
        None => token,
    };
    let candidate = token.strip_prefix("pkgs.").unwrap_or(token);
    let chosen = match candidate.split_once('.') {
        None => Some(candidate),
        Some((head, tail)) if PACKAGE_SELECTOR_SUFFIXES.contains(&tail) => Some(head),
        Some(_) => None,
    };
    if let Some(ident) = chosen
        && out.len() < MAX_TOOLS
        && is_safe_pkg_ident(ident)
    {
        out.insert(ident.to_string());
    }
}

fn extract_devenv_languages(src: &str, out: &mut BTreeSet<String>) {
    for &(needle, tools) in DEVENV_LANGUAGE_TOOLS {
        if src.contains(needle) {
            for &t in tools {
                insert_tool(out, t);
            }
        }
    }
}

fn is_input_declared(key: &str, declared: &BTreeSet<String>, locked: &[LockedInput]) -> bool {
    declared.contains(key) || locked.iter().any(|l| l.direct && (l.name == key || l.repo.as_deref() == Some(key)))
}

fn extract_env_from_nix(src: &str, env_vars: &mut BTreeMap<String, String>) {
    for raw_line in src.lines() {
        if env_vars.len() >= MAX_ENV_VARS {
            break;
        }
        let line = raw_line.trim();
        if let Some(rest) = line.strip_prefix("export ")
            && let Some((k, v)) = rest.split_once('=')
        {
            let key = k.trim();
            let val = v.trim().trim_end_matches(';').trim_matches('"').trim_matches('\'');
            if is_safe_env_key(key) && !val.is_empty() && !val.contains('$') && !val.contains('`') && val.len() <= 256 {
                env_vars.insert(key.to_string(), val.to_string());
            }
        }
    }
}

fn is_safe_env_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && (key.as_bytes()[0].is_ascii_uppercase() || key.as_bytes()[0] == b'_')
        && key.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

fn insert_input_name(inputs: &mut BTreeSet<String>, name: &str) {
    if !name.is_empty() && name.len() <= 64 && inputs.len() < MAX_LOCKED_INPUTS && name != "self" {
        inputs.insert(name.to_string());
    }
}

/// Input names from `inputs.<name>...` lines and `inputs = { <name> = ...; <name>.url = ...; }`.
fn extract_declared_inputs(text: &str, inputs: &mut BTreeSet<String>) {
    for raw_line in text.lines() {
        if let Some(rest) = raw_line.trim().strip_prefix("inputs.") {
            let name: String =
                rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect();
            insert_input_name(inputs, &name);
        }
    }

    let bytes = text.as_bytes();
    let mut from = 0;
    while let Some(rel) = text.get(from..).and_then(|tail| tail.find("inputs")) {
        let at = from + rel;
        let after = at + "inputs".len();
        from = after;
        if at > 0 && (is_ident_byte(bytes[at - 1]) || bytes[at - 1] == b'.') {
            continue;
        }
        let eq = skip_ws(bytes, after);
        if eq >= bytes.len() || bytes[eq] != b'=' {
            continue;
        }
        let open = skip_ws(bytes, eq + 1);
        if open >= bytes.len() || bytes[open] != b'{' {
            continue;
        }
        let Some(close) = match_brace(bytes, open) else {
            continue;
        };
        collect_top_level_attr_names(&text[open + 1..close], inputs);
        from = close;
    }
}

fn collect_top_level_attr_names(body: &str, out: &mut BTreeSet<String>) {
    let bytes = body.as_bytes();
    let mut depth = 0usize;
    let mut in_string = false;
    let mut at_statement_start = true;
    let mut idx = 0;
    while idx < bytes.len() {
        let b = bytes[idx];
        if in_string {
            if b == b'\\' {
                idx += 2;
                continue;
            }
            if b == b'"' {
                in_string = false;
            }
            idx += 1;
            continue;
        }
        if depth == 0 && at_statement_start && (b.is_ascii_alphabetic() || b == b'_') {
            let start = idx;
            while idx < bytes.len() && is_ident_byte(bytes[idx]) {
                idx += 1;
            }
            let name = &body[start..idx];
            let next = skip_ws(bytes, idx);
            if next < bytes.len() && (bytes[next] == b'.' || bytes[next] == b'=') {
                insert_input_name(out, name);
            }
            at_statement_start = false;
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' | b'[' | b'(' => depth += 1,
            b'}' | b']' | b')' => depth = depth.saturating_sub(1),
            b';' if depth == 0 => at_statement_start = true,
            _ => {}
        }
        idx += 1;
    }
}

fn bounded_lock_str(obj: &serde_json::Map<String, serde_json::Value>, key: &str) -> Option<String> {
    let value = obj.get(key)?.as_str()?;
    if value.is_empty() || value.len() > MAX_LOCK_FIELD_BYTES || value.chars().any(char::is_control) {
        return None;
    }
    Some(value.to_string())
}

/// Per-node provenance from `flake.lock` `nodes.<name>.locked`.
fn parse_lock_provenance(lock_json: &str) -> Vec<LockedInput> {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(lock_json) else {
        return Vec::new();
    };
    let Some(nodes) = val.get("nodes").and_then(serde_json::Value::as_object) else {
        return Vec::new();
    };
    let root_key = val.get("root").and_then(serde_json::Value::as_str).unwrap_or("root");
    let direct_nodes: BTreeSet<&str> = nodes
        .get(root_key)
        .and_then(|root| root.get("inputs"))
        .and_then(serde_json::Value::as_object)
        .map(|inputs| inputs.values().filter_map(serde_json::Value::as_str).collect())
        .unwrap_or_default();

    let mut out = Vec::new();
    for (key, node) in nodes {
        if key == root_key || key.is_empty() || key.len() > 64 || key.chars().any(char::is_control) {
            continue;
        }
        let Some(locked) = node.get("locked").and_then(serde_json::Value::as_object) else {
            continue;
        };
        if out.len() >= MAX_LOCKED_INPUTS {
            break;
        }
        out.push(LockedInput {
            name: key.clone(),
            direct: direct_nodes.contains(key.as_str()),
            source_type: bounded_lock_str(locked, "type"),
            owner: bounded_lock_str(locked, "owner"),
            repo: bounded_lock_str(locked, "repo"),
            url: bounded_lock_str(locked, "url"),
            rev: bounded_lock_str(locked, "rev"),
            nar_hash: bounded_lock_str(locked, "narHash"),
            last_modified: locked.get("lastModified").and_then(serde_json::Value::as_u64),
        });
    }
    out
}

/// `name:rev:narHash` entries (direct inputs first), comma-joined and bounded.
fn render_lock_provenance(locked: &[LockedInput]) -> Option<String> {
    let mut rendered = String::new();
    let ordered = locked.iter().filter(|l| l.direct).chain(locked.iter().filter(|l| !l.direct));
    for input in ordered {
        let entry = format!(
            "{}:{}:{}",
            input.name,
            input.rev.as_deref().unwrap_or("-"),
            input.nar_hash.as_deref().unwrap_or("-")
        );
        let extra = entry.len() + usize::from(!rendered.is_empty());
        if rendered.len() + extra > MAX_PROVENANCE_ENV_BYTES {
            break;
        }
        if !rendered.is_empty() {
            rendered.push(',');
        }
        rendered.push_str(&entry);
    }
    if rendered.is_empty() { None } else { Some(rendered) }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FLAKE_UTILS_LOCK: &str = r#"{
      "nodes": {
        "root": { "inputs": { "systems": "systems" } },
        "systems": {
          "locked": {
            "lastModified": 1681028828,
            "narHash": "sha256-Vy1rq5AaRuLzOxct8nz4T6wlgyUR7zLU309k9mBC768=",
            "owner": "nix-systems",
            "repo": "default",
            "rev": "da67096a3b9bf56a91d16901293e51ba5b49a27e",
            "type": "github"
          },
          "original": { "owner": "nix-systems", "repo": "default", "type": "github" }
        }
      },
      "root": "root",
      "version": 7
    }"#;

    #[test]
    fn analyzes_library_flake_like_flake_utils_without_devshell() {
        let flake = r#"
        {
          description = "Pure Nix flake utility functions";
          inputs.systems.url = "github:nix-systems/default";
          outputs = { self, systems }: { lib = import ./lib.nix { defaultSystems = import systems; }; };
        }
        "#;
        let witness = analyze_static_flake_project(Some(flake), &[], Some(FLAKE_UTILS_LOCK), "default").unwrap();
        assert_eq!(witness.kind(), StaticFlakeKind::LibraryModule);
        assert_eq!(witness.locked_inputs().len(), 1);
        assert_eq!(witness.locked_inputs()[0].name(), "systems");
        assert_eq!(witness.declared_inputs(), &["systems"]);
        assert_eq!(witness.env_vars().get("MANTLE_FLAKE_KIND").map(String::as_str), Some("library_module"));
    }

    #[test]
    fn lock_provenance_keeps_rev_nar_hash_and_forge_coordinates() {
        let witness = analyze_static_flake_project(
            Some("{ inputs.systems.url = \"github:nix-systems/default\"; outputs = _: {}; }"),
            &[],
            Some(FLAKE_UTILS_LOCK),
            "default",
        )
        .unwrap();
        let node = &witness.locked_inputs()[0];
        assert!(node.direct());
        assert_eq!(node.source_type(), Some("github"));
        assert_eq!(node.owner(), Some("nix-systems"));
        assert_eq!(node.repo(), Some("default"));
        assert_eq!(node.rev(), Some("da67096a3b9bf56a91d16901293e51ba5b49a27e"));
        assert_eq!(node.nar_hash(), Some("sha256-Vy1rq5AaRuLzOxct8nz4T6wlgyUR7zLU309k9mBC768="));
        assert_eq!(node.last_modified(), Some(1_681_028_828));
        assert_eq!(
            witness.env_vars().get("MANTLE_FLAKE_LOCK_PROVENANCE").map(String::as_str),
            Some(
                "systems:da67096a3b9bf56a91d16901293e51ba5b49a27e:sha256-Vy1rq5AaRuLzOxct8nz4T6wlgyUR7zLU309k9mBC768="
            )
        );
    }

    #[test]
    fn analyzes_multifile_ghostty_and_devenv_patterns() {
        let flake = r#"
        {
          inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
          inputs.zig.url = "github:mitchellh/zig-overlay";
          outputs = { self, nixpkgs, ... }: { devShells.default = import ./nix/devShell.nix; };
        }
        "#;
        let aux_devshell = r#"
        { pkgs }:
        pkgs.mkShell {
          packages = with pkgs; [ zig pkg-config gtk4 ];
          shellHook = ''
            export GHOSTTY_LOG="info"
          '';
        }
        "#;
        let witness =
            analyze_static_flake_project(Some(flake), &[("nix/devShell.nix", aux_devshell)], None, "default").unwrap();
        assert_eq!(witness.kind(), StaticFlakeKind::DevShell);
        assert!(witness.tools().iter().any(|t| t == "zig"));
        assert!(witness.tools().iter().any(|t| t == "gtk4"));
        assert_eq!(witness.env_vars().get("GHOSTTY_LOG").map(String::as_str), Some("info"));
    }

    #[test]
    fn denylists_nix_helpers_and_library_identifiers() {
        let flake = r#"
        {
          inputs.nixpkgs.url = "github:NixOS/nixpkgs";
          outputs = { self, nixpkgs }: let pkgs = nixpkgs.legacyPackages.x86_64-linux; in {
            devShells.x86_64-linux.default = pkgs.mkShell {
              packages = with pkgs; [
                ripgrep
                jq
                (writeShellScriptBin "hello" "echo hi")
                rustPlatform.rustcSrc
                python3Packages.pip
                "not-a-package"
              ] ++ lib.optionals stdenv.isDarwin [ darwin.apple_sdk.frameworks.Security ];
              buildInputs = [ pkgs.fetchurl pkgs.symlinkJoin pkgs.makeWrapper pkgs.openssl.dev pkgs.git ];
              nativeBuildInputs = [ pkgs.callPackage pkgs.runCommandLocal pkgs.dockerTools pkgs.haskellPackages ];
              shellHook = "${pkgs.writeText "x" "y"} ${pkgs.lib.getExe pkgs.hello}";
            };
          };
        }
        "#;
        let witness = analyze_static_flake_project(Some(flake), &[], None, "default").unwrap();
        assert_eq!(witness.kind(), StaticFlakeKind::DevShell);
        assert_eq!(witness.tools(), &["git", "hello", "jq", "ripgrep"]);
        for helper in [
            "writeShellScriptBin",
            "writeText",
            "fetchurl",
            "rustPlatform",
            "buildRustPackage",
            "mkDerivation",
            "stdenvNoCC",
            "symlinkJoin",
            "makeWrapper",
            "runCommand",
            "runCommandLocal",
            "callPackage",
            "linkFarm",
            "nixosTest",
            "dockerTools",
            "lib",
            "darwin",
            "buildPackages",
            "haskellPackages",
            "python3Packages",
            "nodePackages",
            "mkShellNoCC",
            "fetchFromGitHub",
            "fetchgit",
            "fetchzip",
            "writeShellApplication",
            "writeScriptBin",
            "pkgsStatic",
            "llvmPackages_18",
        ] {
            assert!(!is_real_pkg_ident(helper), "{helper} must be denylisted");
        }
        for real in [
            "ripgrep",
            "libiconv",
            "pkg-config",
            "python3",
            "nodejs_20",
            "fetchmail",
            "mkcert",
        ] {
            assert!(is_real_pkg_ident(real), "{real} must survive");
        }
    }

    #[test]
    fn devshell_without_real_tools_classifies_as_package_flake() {
        let flake = r#"
        {
          description = "uses crane and fenix and rust-overlay words only in prose";
          inputs.nixpkgs.url = "github:NixOS/nixpkgs";
          outputs = { self, nixpkgs }: let pkgs = nixpkgs.legacyPackages.x86_64-linux; in {
            packages.x86_64-linux.default = pkgs.writeShellScriptBin "hello" "echo hi";
            devShells.x86_64-linux.default = pkgs.mkShell {
              inputsFrom = [ self.packages.x86_64-linux.default ];
            };
          };
        }
        "#;
        let witness = analyze_static_flake_project(Some(flake), &[], None, "default").unwrap();
        assert_eq!(witness.kind(), StaticFlakeKind::PackageFlake);
        assert!(!witness.tools().iter().any(|t| t == "rustc" || t == "cargo"));
        assert!(!witness.tools().iter().any(|t| t == "writeShellScriptBin"));
    }

    #[test]
    fn devenv_nix_language_does_not_imply_nickel() {
        let devenv = r#"
        { pkgs, ... }: {
          languages.nix.enable = true;
          packages = [ pkgs.git ];
        }
        "#;
        let witness = analyze_static_flake_project(None, &[("devenv.nix", devenv)], None, "default").unwrap();
        assert_eq!(witness.kind(), StaticFlakeKind::Devenv);
        assert_eq!(witness.tools(), &["git"]);
    }

    #[test]
    fn devenv_without_packages_is_not_an_environment() {
        let devenv = "{ pkgs, ... }: { languages.nix.enable = true; }";
        let witness = analyze_static_flake_project(None, &[("devenv.nix", devenv)], None, "default").unwrap();
        assert_eq!(witness.kind(), StaticFlakeKind::LibraryModule);
        assert!(witness.tools().is_empty());
    }

    #[test]
    fn crane_toolchain_requires_declared_input_and_devshell_reference() {
        let declared_and_used = r#"
        {
          inputs = {
            nixpkgs.url = "github:NixOS/nixpkgs";
            crane.url = "github:ipetkov/crane";
          };
          outputs = { self, nixpkgs, crane }: let craneLib = crane.mkLib pkgs; in {
            devShells.x86_64-linux.default = craneLib.devShell { };
          };
        }
        "#;
        let witness = analyze_static_flake_project(Some(declared_and_used), &[], None, "default").unwrap();
        assert_eq!(witness.kind(), StaticFlakeKind::DevShell);
        assert_eq!(witness.tools(), &["cargo", "rustc"]);
        assert_eq!(witness.declared_inputs(), &["crane", "nixpkgs"]);

        let mentioned_only = r#"
        {
          description = "crane craneLib fenix rust-overlay";
          inputs.nixpkgs.url = "github:NixOS/nixpkgs";
          outputs = { self, nixpkgs }: { lib = { }; };
        }
        "#;
        let witness = analyze_static_flake_project(Some(mentioned_only), &[], None, "default").unwrap();
        assert_eq!(witness.kind(), StaticFlakeKind::LibraryModule);
        assert!(witness.tools().is_empty());
    }

    #[test]
    fn concatenated_lists_and_dynamic_system_selectors_yield_tools() {
        let flake = r#"
        {
          outputs = { self, nixpkgs }: {
            devShells = eachSystem (system: {
              default = pkgsFor.${system}.mkShell.override { inherit stdenv; } {
                packages = [ pkgsFor.${system}.clang-tools pkgsFor.${system}.hyprland.dev ];
              };
            });
          };
        }
        "#;
        let shell = "{ mkShell, yazi, cspell }:\nmkShell { packages = yazi.passthru.runtimePaths ++ [ cspell ]; }";
        let witness = analyze_static_flake_project(Some(flake), &[("nix/shell.nix", shell)], None, "default").unwrap();
        assert_eq!(witness.kind(), StaticFlakeKind::DevShell);
        assert_eq!(witness.tools(), &["clang-tools", "cspell"]);
    }

    #[test]
    fn shell_script_text_in_devshell_body_is_not_a_package_list() {
        let devenv = r#"
        { pkgs, ... }: {
          packages = with pkgs; with lib; [ git ];
          scripts.t.exec = ''
            local packages=() excludes=() filters=()
            while [[ $# -gt 0 ]]; do case $1 in -p) shift ;; esac; done
          '';
        }
        "#;
        let witness = analyze_static_flake_project(None, &[("devenv.nix", devenv)], None, "default").unwrap();
        assert_eq!(witness.kind(), StaticFlakeKind::Devenv);
        assert_eq!(witness.tools(), &["git"]);
    }

    #[test]
    fn resolves_let_bindings_inherit_pkgs_parenthesized_override_and_devshell_toml() {
        let jj_style = r#"
        {
          inputs.rust-overlay.url = "github:oxalica/rust-overlay";
          outputs = { self, nixpkgs, rust-overlay }: {
            devShells.default = let
              packages = with pkgs; [
                rustShellToolchain
                protobuf
                python3
              ] ++ lib.optionals true [
                git
              ];
            in pkgs.mkShell {
              packages = packages ++ jujutsu.nativeBuildInputs;
            };
          };
        }
        "#;
        let w = analyze_static_flake_project(Some(jj_style), &[], None, "default").unwrap();
        assert_eq!(w.kind(), StaticFlakeKind::DevShell);
        assert_eq!(w.tools(), &["cargo", "git", "protobuf", "python3", "rustc"]);

        let inherit_shell = r#"
        { pkgs }:
        pkgs.mkShell {
          packages = builtins.attrValues {
            inherit (pkgs) bats direnv shellcheck;
          };
        }
        "#;
        let w2 = analyze_static_flake_project(None, &[("shell.nix", inherit_shell)], None, "default").unwrap();
        assert_eq!(w2.kind(), StaticFlakeKind::DevShell);
        assert_eq!(w2.tools(), &["bats", "direnv", "shellcheck"]);

        let paren_override = r#"
        { pkgs }:
        let
          wrappedCargo = pkgs.writeShellApplication { name = "cargo"; text = ""; };
        in (pkgs.mkShell.override { inherit stdenv; }) {
          packages = with pkgs; [ wrappedCargo pkg-config openssl ];
        }
        "#;
        let w3 = analyze_static_flake_project(Some(paren_override), &[], None, "default").unwrap();
        assert_eq!(w3.kind(), StaticFlakeKind::DevShell);
        assert_eq!(w3.tools(), &["openssl", "pkg-config"]);

        let toml = r#"
        [devshell]
        packages = [
          "diffutils",
          "hyperfine",
        ]
        packagesFrom = [ "direnv" ]
        [[commands]]
        package = "jq"
        "#;
        let w4 = analyze_static_flake_project(Some("{}"), &[("devshell.toml", toml)], None, "default").unwrap();
        assert_eq!(w4.kind(), StaticFlakeKind::DevShell);
        assert_eq!(w4.tools(), &["diffutils", "direnv", "hyperfine", "jq"]);
        let nurl_style = r#"
        {
          outputs = { self, nixpkgs }:
            let
              runtimeInputs = pkgs: with pkgs; [ gitMinimal mercurial ];
            in {
              devShells.default = pkgs.mkShell { packages = runtimeInputs pkgs; };
            };
        }
        "#;
        let w5 = analyze_static_flake_project(Some(nurl_style), &[], None, "default").unwrap();
        assert_eq!(w5.kind(), StaticFlakeKind::DevShell);
        assert_eq!(w5.tools(), &["gitMinimal", "mercurial"]);

        let option_module = r#"
        { lib, ... }: {
          options.perSystem.devShells = lib.mkOption {
            description = ''
              Example:
              devShells.default = pkgs.mkShell { packages = [ pkgs.bat pkgs.cargo pkgs.wget ]; };
            '';
          };
        }
        "#;
        let w6 = analyze_static_flake_project(
            Some("{ outputs = _: { lib = {}; }; }"),
            &[("modules/devShells.nix", option_module)],
            None,
            "default",
        )
        .unwrap();
        assert!(!w6.kind().is_environment());

        // File with BOTH mkOption AND a real devShell must still extract the real devShell,
        // while ignoring block comments and multiline string interiors.
        let mixed_option_and_shell = r#"
        { pkgs, lib, ... }: {
          options.foo = lib.mkOption { description = '' pkgs.mkShell { packages = [ pkgs.wget ]; } ''; };
          /* pkgs.mkShell { packages = [ pkgs.bat ]; } */
          devShells.default = pkgs.mkShell {
            packages = [ pkgs.ripgrep ];
            shellHook = ''
              let fake = [ pkgs.curl ]; in { [ }
            '';
          };
        }
        "#;
        let w7 = analyze_static_flake_project(Some(mixed_option_and_shell), &[], None, "default").unwrap();
        assert_eq!(w7.kind(), StaticFlakeKind::DevShell);
        assert_eq!(w7.tools(), &["ripgrep"]);

        // Per-file `let` scoping: a `let git = [ ... ];` in aux file A must not strip `git` in file B.
        let file_a = "let git = [ pkgs.bat ]; in { foo = git; }";
        let file_b = "{ pkgs }: pkgs.mkShell { packages = [ pkgs.git ]; }";
        let w8 = analyze_static_flake_project(Some(file_a), &[("shell.nix", file_b)], None, "default").unwrap();
        assert_eq!(w8.kind(), StaticFlakeKind::DevShell);
        assert_eq!(w8.tools(), &["git"]);

        // Multi-byte UTF-8 after backslash inside double-quoted and multiline strings must never panic.
        let utf8_escapes =
            "{ pkgs }: pkgs.mkShell { name = \"\\é\"; shellHook = '' ''\\é ''; packages = [ pkgs.jq ]; }";
        let w9 = analyze_static_flake_project(Some(utf8_escapes), &[], None, "default").unwrap();
        assert_eq!(w9.kind(), StaticFlakeKind::DevShell);
        assert_eq!(w9.tools(), &["jq"]);
    }

    #[test]
    fn rejects_empty_and_nul_inputs_fail_closed() {
        assert_eq!(analyze_static_flake_project(None, &[], None, "default"), Err(StaticFlakeError::EmptyProject));
        assert_eq!(
            analyze_static_flake_project(Some("a\0b"), &[], None, "default"),
            Err(StaticFlakeError::ForbiddenControlByte)
        );
        assert_eq!(
            analyze_static_flake_project(Some("{}"), &[], None, "../evil"),
            Err(StaticFlakeError::InvalidSelector)
        );
    }
}
