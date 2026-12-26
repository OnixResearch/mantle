//! Cargo-free package selection from authenticated Rust release archives.
//! Lockfiles choose registry identities; manifests choose edges and features.
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::io::Read;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use sha2::Digest;
use sha2::Sha256;

use crate::errors::RunError;
use crate::source_built_fixed_point::SourceAuthorityRole;
use crate::source_built_program_authoring::AuthoringRequest;

fn error(message: impl Into<String>) -> RunError {
    RunError::Build(format!("Rust successor source topology: {}", message.into()))
}

pub(crate) struct Sources {
    pub top: String,
    pub manifests: BTreeMap<String, toml::Value>,
    pub locks: BTreeMap<String, toml::Value>,
    pub members: BTreeSet<String>,
    pub policy: BTreeMap<String, String>,
}
const MAX_ARCHIVE_ENTRIES: usize = 4_096;

enum ArchiveMemberKind {
    Manifest,
    Lock,
    Policy,
}

fn find_authenticated_archive(request: &AuthoringRequest<'_>, version: &str) -> Result<PathBuf, RunError> {
    let root = request
        .source_roots
        .get(&SourceAuthorityRole::RustSourceArchiveSet)
        .ok_or_else(|| error("missing original Rust archive authority"))?;
    let route = crate::source_built_rust_programs::source_route(request.source_roots)?;
    let identity = format!("rust-{version}");
    let pin = &route
        .sources
        .iter()
        .find(|source| source.id == identity && source.version == version)
        .ok_or_else(|| error(format!("version {version} is not pinned by the admitted original route")))?
        .sha256_hex;
    let mut pending = Vec::with_capacity(64);
    pending.push(root.to_path_buf());
    let mut authenticated = None;
    let mut count = 0usize;
    let mut buffer = [0u8; 65536];
    while let Some(path) = pending.pop() {
        count += 1;
        if count > MAX_ARCHIVE_ENTRIES {
            return Err(error("archive authority entry bound exceeded"));
        }
        let metadata = std::fs::symlink_metadata(&path).map_err(|e| error(e.to_string()))?;
        if metadata.is_dir() {
            for entry in std::fs::read_dir(path).map_err(|e| error(e.to_string()))? {
                if pending.len() >= MAX_ARCHIVE_ENTRIES {
                    return Err(error("archive authority entry bound exceeded"));
                }
                pending.push(entry.map_err(|e| error(e.to_string()))?.path());
            }
        } else if metadata.is_file() {
            let mut file = std::fs::File::open(&path).map_err(|e| error(e.to_string()))?;
            let mut digest = Sha256::new();
            loop {
                let n = file.read(&mut buffer).map_err(|e| error(e.to_string()))?;
                if n == 0 {
                    break;
                }
                digest.update(&buffer[..n]);
            }
            if format!("{:x}", digest.finalize()) == *pin && authenticated.replace(path).is_some() {
                return Err(error("duplicate authenticated original Rust archive"));
            }
        }
    }
    authenticated.ok_or_else(|| error(format!("original source authority lacks Rust {version} SHA256 {pin}")))
}

fn patch_driver_crate_type(value: &mut toml::Value) -> Result<(), RunError> {
    let kinds = value
        .get_mut("lib")
        .and_then(|lib| lib.get_mut("crate-type"))
        .ok_or_else(|| error("original driver manifest lacks selected crate type"))?;
    if kinds.as_array().map(|kinds| kinds.iter().map(toml::Value::as_str).collect::<Vec<_>>())
        != Some(vec![Some("dylib")])
    {
        return Err(error("original driver crate type differs from selected source patch anchor"));
    }
    *kinds = toml::Value::Array(vec![toml::Value::String("rlib".into())]);
    Ok(())
}

fn record_archive_member(
    result: &mut Sources,
    path: &str,
    text: String,
    kind: ArchiveMemberKind,
) -> Result<(), RunError> {
    match kind {
        ArchiveMemberKind::Policy => {
            result.policy.insert(path.into(), text);
            Ok(())
        }
        ArchiveMemberKind::Manifest => {
            match text.parse::<toml::Value>() {
                Ok(mut value) => {
                    if path == "compiler/rustc_driver/Cargo.toml" {
                        patch_driver_crate_type(&mut value)?;
                    }
                    result.manifests.insert(path.into(), value);
                }
                Err(reason) => {
                    result.policy.insert(format!("invalid-manifest:{path}"), reason.to_string());
                }
            }
            Ok(())
        }
        ArchiveMemberKind::Lock => {
            match text.parse::<toml::Value>() {
                Ok(value) => {
                    result.locks.insert(path.into(), value);
                }
                Err(reason) => {
                    result.policy.insert(format!("invalid-manifest:{path}"), reason.to_string());
                }
            }
            Ok(())
        }
    }
}

pub(crate) fn load(request: &AuthoringRequest<'_>, version: &str) -> Result<Sources, RunError> {
    let archive = find_authenticated_archive(request, version)?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(
        std::fs::File::open(archive).map_err(|e| error(e.to_string()))?,
    ));
    let mut result = Sources {
        top: format!("rustc-{version}-src"),
        manifests: BTreeMap::new(),
        locks: BTreeMap::new(),
        members: BTreeSet::new(),
        policy: BTreeMap::new(),
    };
    for entry in archive.entries().map_err(|e| error(e.to_string()))? {
        let mut entry = entry.map_err(|e| error(e.to_string()))?;
        let path = entry.path().map_err(|e| error(e.to_string()))?.into_owned();
        let path = path.to_str().ok_or_else(|| error("non-UTF8 original archive member"))?;
        let Some(path) = path.strip_prefix(&format!("{}/", result.top)) else {
            continue;
        };
        crate::source_built_recipe::relative(path, false)?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        if !result.members.insert(path.into()) {
            return Err(error("duplicate original source member"));
        }
        let is_manifest = path == "Cargo.toml" || path.ends_with("/Cargo.toml");
        let is_lock = path == "Cargo.lock" || path.ends_with("/Cargo.lock");
        let is_policy = path.starts_with("src/bootstrap/") && (path.ends_with(".rs") || path.ends_with(".toml"))
            || path.ends_with("/build.rs")
            || matches!(path, "version" | "git-commit-hash" | "git-commit-info");
        let kind = if is_manifest {
            ArchiveMemberKind::Manifest
        } else if is_lock {
            ArchiveMemberKind::Lock
        } else if is_policy {
            ArchiveMemberKind::Policy
        } else {
            continue;
        };
        if entry.size() > 4 * 1024 * 1024 {
            return Err(error(format!("source planner member exceeds bound: {path}")));
        }
        let mut text = String::new();
        entry.read_to_string(&mut text).map_err(|e| error(e.to_string()))?;
        record_archive_member(&mut result, path, text, kind)?;
    }
    Ok(result)
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Key {
    pub manifest: String,
    pub host: bool,
}
#[derive(Clone)]
pub(crate) struct Edge {
    pub name: String,
    pub key: Key,
}
#[derive(Clone)]
pub(crate) struct Package {
    pub key: Key,
    pub name: String,
    pub version: String,
    pub directory: String,
    pub manifest: toml::Value,
    pub features: BTreeSet<String>,
    pub dependencies: Vec<Edge>,
    pub build_dependencies: Vec<Edge>,
    pub script: Option<String>,
    pub edition: String,
    pub links: Option<String>,
}
pub(crate) struct Topology {
    pub packages: BTreeMap<Key, Package>,
    pub roots: Vec<Key>,
    pub order: Vec<Key>,
}
pub(crate) fn table<'a>(value: &'a toml::Value, name: &str) -> Option<&'a toml::map::Map<String, toml::Value>> {
    value.get(name)?.as_table()
}
pub(crate) fn strings(value: Option<&toml::Value>) -> Vec<String> {
    value
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_str)
        .map(str::to_string)
        .collect()
}
pub(crate) fn normalize(base: &str, path: &str) -> Result<String, RunError> {
    let mut parts = base.split('/').filter(|s| !s.is_empty()).map(str::to_string).collect::<Vec<_>>();
    for part in Path::new(path).components() {
        match part {
            Component::Normal(part) => parts.push(part.to_str().ok_or_else(|| error("non-UTF8 manifest path"))?.into()),
            Component::CurDir => (),
            Component::ParentDir => {
                parts.pop().ok_or_else(|| error("manifest path escapes original archive"))?;
            }
            _ => return Err(error("absolute manifest dependency path")),
        }
    }
    Ok(parts.join("/"))
}
pub(crate) fn directory(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(directory, _)| directory)
}

/// One Cargo resolution invocation has one consuming lock/patch authority.
/// Dependency-local workspace inheritance is deliberately separate.
struct ResolutionContext<'a> {
    directory: &'a str,
    lock: Option<&'a toml::Value>,
    patches: Option<&'a toml::Value>,
}

struct DependencyRequest<'a, 'b> {
    package: &'b Package,
    context: &'b ResolutionContext<'a>,
    selected_owner: Option<&'a toml::Value>,
    alias: &'b str,
    value: &'b toml::Value,
    is_host: bool,
}

struct DependencySelection<'a> {
    key: Key,
    features: Vec<String>,
    defaults: bool,
    optional: bool,
    owner: Option<&'a toml::Value>,
}

struct FeatureRequest<'a> {
    features: BTreeSet<String>,
    owner: Option<&'a toml::Value>,
}

fn locked_edge(text: &str) -> Result<(&str, Option<&str>, Option<&str>), RunError> {
    let mut words = text.splitn(3, ' ');
    let name = words.next().filter(|name| !name.is_empty()).ok_or_else(|| error("empty original locked edge"))?;
    let version = words.next();
    let source = words
        .next()
        .map(|word| {
            let source = word
                .strip_prefix('(')
                .and_then(|word| word.strip_suffix(')'))
                .ok_or_else(|| error("malformed original locked source qualifier"))?;
            let (kind, url) = source.split_once('+').ok_or_else(|| error("missing original locked source kind"))?;
            if !matches!(kind, "registry" | "sparse" | "git" | "path") {
                return Err(error("unsupported original locked source kind"));
            }
            url::Url::parse(url).map_err(|_| error("invalid original locked source URL"))?;
            Ok(source)
        })
        .transpose()?;
    debug_assert!(!name.is_empty());
    debug_assert!(source.is_none() || version.is_some());
    Ok((name, version, source))
}

fn locked_package<'a>(
    packages: &'a [toml::Value],
    name: &str,
    version: Option<&str>,
    source: Option<&str>,
) -> Result<&'a toml::Value, RunError> {
    let ambiguous = || error(format!("ambiguous original locked identity {name}"));
    let mut candidate = None;
    let mut has_multiple = false;
    let mut local = None;
    let mut has_multiple_local = false;
    let mut observed_version = None;
    for package in packages {
        if package.get("name").and_then(toml::Value::as_str) != Some(name) {
            continue;
        }
        let package_version = package
            .get("version")
            .and_then(toml::Value::as_str)
            .ok_or_else(|| error("locked package lacks version"))?;
        if version.is_some_and(|version| version != package_version) {
            continue;
        }
        if version.is_none() {
            if observed_version.is_some_and(|previous| previous != package_version) {
                return Err(ambiguous());
            }
            observed_version = Some(package_version);
        }
        let package_source = package
            .get("source")
            .map(|source| source.as_str().ok_or_else(|| error("invalid original locked package source")))
            .transpose()?;
        if source.is_some_and(|source| package_source != Some(source)) {
            continue;
        }
        if candidate.replace(package).is_some() {
            has_multiple = true;
        }
        if package_source.is_none() && local.replace(package).is_some() {
            has_multiple_local = true;
        }
    }
    debug_assert!(local.is_none() || candidate.is_some());
    if source.is_none() {
        if has_multiple_local {
            return Err(ambiguous());
        }
        if let Some(local) = local {
            return Ok(local);
        }
    }
    debug_assert!(!has_multiple || candidate.is_some());
    if has_multiple {
        return Err(ambiguous());
    }
    candidate.ok_or_else(ambiguous)
}
impl Sources {
    pub(crate) fn workspace(&self, manifest: &str) -> Option<(&str, &toml::Value)> {
        let mut path = PathBuf::from(directory(manifest));
        loop {
            let member = if path.as_os_str().is_empty() {
                "Cargo.toml".into()
            } else {
                format!("{}/Cargo.toml", path.display())
            };
            if let Some((manifest, value)) = self.manifests.get_key_value(&member) {
                if value.get("workspace").is_some() {
                    return Some((directory(manifest), value));
                }
                // An explicit workspace root is authoritative; do not inherit
                // from the enclosing compiler workspace when this package
                // belongs to the separate standard-library/Cargo workspace.
                if let Some(workspace) =
                    value.get("package").and_then(|package| package.get("workspace")).and_then(toml::Value::as_str)
                {
                    let root = normalize(directory(manifest), workspace).ok()?;
                    let manifest = if root.is_empty() {
                        "Cargo.toml".into()
                    } else {
                        format!("{root}/Cargo.toml")
                    };
                    let (manifest, value) = self.manifests.get_key_value(&manifest)?;
                    return value.get("workspace").map(|_| (directory(manifest), value));
                }
            }
            if !path.pop() {
                return None;
            }
        }
    }
    fn resolution_context(&self, roots: &[Key]) -> Result<Option<ResolutionContext<'_>>, RunError> {
        let mut context: Option<ResolutionContext<'_>> = None;
        for key in roots {
            let (root_directory, manifest) = self
                .workspace(&key.manifest)
                .or_else(|| self.manifests.get_key_value(&key.manifest).map(|(path, value)| (directory(path), value)))
                .ok_or_else(|| error(format!("missing resolution-root manifest {}", key.manifest)))?;
            debug_assert!(manifest.is_table(), "source loader admits parsed TOML root tables");
            if let Some(existing) = &context {
                if existing.directory != root_directory {
                    return Err(error("topology goals have different resolution workspaces"));
                }
                continue;
            }
            let lock_path = if root_directory.is_empty() {
                "Cargo.lock".into()
            } else {
                format!("{root_directory}/Cargo.lock")
            };
            context = Some(ResolutionContext {
                directory: root_directory,
                lock: self.locks.get(&lock_path),
                patches: manifest.get("patch").and_then(|patch| patch.get("crates-io")),
            });
        }
        debug_assert_eq!(context.is_none(), roots.is_empty());
        Ok(context)
    }
    pub(crate) fn package(&self, key: &Key) -> Result<Package, RunError> {
        let manifest = self.manifests.get(&key.manifest).ok_or_else(|| {
            error(match self.policy.get(&format!("invalid-manifest:{}", key.manifest)) {
                Some(reason) => format!("selected original manifest {}: {reason}", key.manifest),
                None => format!("missing original manifest {}", key.manifest),
            })
        })?;
        let package =
            table(manifest, "package").ok_or_else(|| error(format!("manifest {} has no package", key.manifest)))?;
        let inherited = |field: &str, fallback: &str| -> Result<String, RunError> {
            if let Some(value) = package.get(field).and_then(toml::Value::as_str) {
                return Ok(value.into());
            }
            if package.get(field).and_then(|v| v.get("workspace")).and_then(toml::Value::as_bool) == Some(true) {
                return self
                    .workspace(&key.manifest)
                    .and_then(|(_, v)| v.get("workspace")?.get("package")?.get(field)?.as_str())
                    .map(str::to_string)
                    .ok_or_else(|| error(format!("unresolved workspace package {field}")));
            }
            Ok(fallback.into())
        };
        let directory = directory(&key.manifest).to_string();
        let script = match package.get("build") {
            Some(toml::Value::Boolean(false)) => None,
            Some(toml::Value::String(path)) => Some(normalize(&directory, path)?),
            None if self.members.contains(&format!("{directory}/build.rs")) => Some(format!("{directory}/build.rs")),
            None => None,
            _ => return Err(error("invalid original package build field")),
        };
        Ok(Package {
            key: key.clone(),
            name: inherited("name", "")?,
            version: inherited("version", "0.0.0")?,
            edition: inherited("edition", "2015")?,
            links: package.get("links").and_then(toml::Value::as_str).map(str::to_string),
            directory,
            manifest: manifest.clone(),
            features: BTreeSet::new(),
            dependencies: Vec::new(),
            build_dependencies: Vec::new(),
            script,
        })
    }
    fn expand_inherited_dependency(
        &self,
        package: &Package,
        alias: &str,
        value: &toml::Value,
    ) -> Result<(String, toml::Value), RunError> {
        if value.get("workspace").and_then(toml::Value::as_bool) != Some(true) {
            return Ok((package.directory.clone(), value.clone()));
        }
        let (workspace_dir, workspace) =
            self.workspace(&package.key.manifest).ok_or_else(|| error("missing dependency workspace"))?;
        let inherited = workspace
            .get("workspace")
            .and_then(|v| v.get("dependencies"))
            .and_then(|v| v.get(alias))
            .ok_or_else(|| error(format!("missing inherited dependency {alias}")))?;
        let mut inherited = match inherited {
            toml::Value::String(version) => {
                toml::map::Map::from_iter([("version".into(), toml::Value::String(version.clone()))])
            }
            toml::Value::Table(table) => table.clone(),
            _ => return Err(error("invalid inherited dependency")),
        };
        let mut features = strings(inherited.get("features"));
        features.extend(strings(value.get("features")));
        inherited
            .insert("features".into(), toml::Value::Array(features.into_iter().map(toml::Value::String).collect()));
        for field in ["optional", "default-features", "public"] {
            if let Some(v) = value.get(field) {
                inherited.insert(field.into(), v.clone());
            }
        }
        Ok((workspace_dir.into(), toml::Value::Table(inherited)))
    }
    fn select_locked_vendor<'a>(
        &self,
        request: &DependencyRequest<'a, '_>,
        name: &str,
    ) -> Result<(String, Option<&'a toml::Value>), RunError> {
        let package = request.package;
        let lock = request.context.lock.ok_or_else(|| error(format!("no original lockfile for {}", package.name)))?;
        let locked = lock
            .get("package")
            .and_then(toml::Value::as_array)
            .ok_or_else(|| error("missing original lock package table"))?;
        let owner = match request.selected_owner {
            Some(owner) => owner,
            None => locked_package(locked, &package.name, Some(&package.version), None)?,
        };
        debug_assert_eq!(owner.get("name").and_then(toml::Value::as_str), Some(package.name.as_str()));
        debug_assert_eq!(owner.get("version").and_then(toml::Value::as_str), Some(package.version.as_str()));
        let mut edges = owner
            .get("dependencies")
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(toml::Value::as_str)
            .filter(|edge| edge.split(' ').next() == Some(name));
        let edge = edges.next().ok_or_else(|| error(format!("missing locked edge {} -> {name}", package.name)))?;
        if edges.next().is_some() {
            return Err(error(format!("ambiguous locked edge {} -> {name}", package.name)));
        }
        let (_, version, source) = locked_edge(edge)?;
        let selected = locked_package(locked, name, version, source)?;
        let version = selected
            .get("version")
            .and_then(toml::Value::as_str)
            .ok_or_else(|| error("locked package lacks version"))?;
        let mut candidates = self
            .manifests
            .iter()
            .filter(|(path, value)| {
                path.starts_with("vendor/")
                    && value.get("package").and_then(|package| package.get("name")).and_then(toml::Value::as_str)
                        == Some(name)
                    && value.get("package").and_then(|package| package.get("version")).and_then(toml::Value::as_str)
                        == Some(version)
            })
            .map(|(path, _)| path);
        let path = candidates
            .next()
            .ok_or_else(|| error(format!("original vendor identity {name} {version} is not unique")))?;
        if candidates.next().is_some() {
            return Err(error(format!("original vendor identity {name} {version} is not unique")));
        }
        Ok((path.clone(), Some(selected)))
    }
    fn resolve_dependency<'a>(&self, request: &DependencyRequest<'a, '_>) -> Result<DependencySelection<'a>, RunError> {
        let (base, value) = self.expand_inherited_dependency(request.package, request.alias, request.value)?;
        let name = value.get("package").and_then(toml::Value::as_str).unwrap_or(request.alias);
        let (path, owner) = if let Some(path) = value.get("path").and_then(toml::Value::as_str) {
            (format!("{}/Cargo.toml", normalize(&base, path)?), None)
        } else if let Some(patch) = request.context.patches.and_then(|patches| patches.get(name)) {
            let path = patch
                .get("path")
                .and_then(toml::Value::as_str)
                .ok_or_else(|| error("nonlocal original dependency patch"))?;
            (format!("{}/Cargo.toml", normalize(request.context.directory, path)?), None)
        } else {
            self.select_locked_vendor(request, name)?
        };
        Ok(DependencySelection {
            key: Key {
                manifest: path,
                host: request.is_host,
            },
            features: strings(value.get("features")),
            defaults: value.get("default-features").and_then(toml::Value::as_bool).unwrap_or(true),
            optional: value.get("optional").and_then(toml::Value::as_bool).unwrap_or(false),
            owner,
        })
    }
}

// Evaluate source cfg syntax, not a host rustc observation. All selected route
// host/target triples are x86_64-unknown-linux-musl.
fn split_arguments(text: &str) -> Vec<&str> {
    let mut depth = 0;
    let mut is_quoted = false;
    let mut start = 0;
    let max_args = text.bytes().filter(|b| *b == b',').count().saturating_add(1);
    let mut result = Vec::with_capacity(max_args);
    for (i, c) in text.char_indices() {
        match c {
            '"' => is_quoted = !is_quoted,
            '(' if !is_quoted => depth += 1,
            ')' if !is_quoted => depth -= 1,
            ',' if !is_quoted && depth == 0 => {
                result.push(text[start..i].trim());
                start = i + 1;
            }
            _ => (),
        }
    }
    if !text[start..].trim().is_empty() {
        result.push(text[start..].trim());
    }
    result
}
pub(crate) fn cfg(text: &str) -> Result<bool, RunError> {
    let text = text.trim();
    for op in ["cfg", "all", "any", "not"] {
        if let Some(inner) = text.strip_prefix(&format!("{op}(")).and_then(|v| v.strip_suffix(')')) {
            let values = split_arguments(inner).into_iter().map(cfg).collect::<Result<Vec<_>, _>>()?;
            return match op {
                "any" => Ok(values.into_iter().any(|v| v)),
                "not" if values.len() == 1 => Ok(!values[0]),
                "not" => Err(error("malformed original not cfg")),
                _ => Ok(values.into_iter().all(|v| v)),
            };
        }
    }
    if let Some((key, value)) = text.split_once('=') {
        let key = key.trim();
        let value = value.trim().trim_matches('"');
        return Ok(match key {
            "target_arch" => value == "x86_64",
            "target_os" => value == "linux",
            "target_env" => value == "musl",
            "target_vendor" => value == "unknown",
            "target_family" => value == "unix",
            "target_pointer_width" => value == "64",
            "target_endian" => value == "little",
            "target_abi" => value.is_empty(),
            "target_feature" => ["fxsr", "sse", "sse2"].contains(&value),
            // Original x86_64-unknown-linux-musl target: max_atomic_width = 64.
            "target_has_atomic" => ["8", "16", "32", "64", "ptr"].contains(&value),
            // Cargo selects dependencies before per-crate build-script cfgs;
            // the sealed native profile supplies no global backend override.
            "getrandom_backend" => false,
            // Package features are not global Cargo target-selection cfgs.
            "feature" => false,
            _ => return Err(error(format!("unclassified original target cfg {text}"))),
        });
    }
    Ok(match text {
        "unix" => true,
        "windows" => false,
        // ADR 0142: these reviewed mode cfgs are unset in the sealed native
        // profiles. Cargo features and per-crate build scripts do not enable
        // global dependency-selection modes; unreviewed names still fail.
        "rustix_use_libc"
        | "miri"
        | "rustix_use_experimental_asm"
        | "tracing_unstable"
        | "tokio_unstable"
        | "tokio_taskdump"
        | "tokio_uring"
        | "loom"
        | "crossbeam_loom"
        | "fuzzing"
        | "aes_armv8"
        | "windows_raw_dylib" => false,
        "x86_64-unknown-linux-musl" => true,
        v if !v.starts_with("cfg(") && v.contains('-') => false,
        _ => return Err(error(format!("unclassified original target predicate {text}"))),
    })
}

const MAX_PACKAGES: usize = 4_096;
const MAX_WEAK_FEATURES: usize = 4_096;
const MAX_PACKAGE_EDGES: usize = 4_096;
const MAX_TOPO_STACK: usize = 65_536;

type PendingPackage<'a> = (Key, Vec<String>, bool, Option<&'a toml::Value>);

struct ExpandedPackageFeatures {
    active: BTreeSet<String>,
    optional: BTreeSet<String>,
    forwarded: BTreeMap<String, BTreeSet<String>>,
    weak: Vec<(String, String)>,
}

struct EdgeWiringInput<'a, 'b> {
    context: &'b ResolutionContext<'a>,
    owner: Option<&'a toml::Value>,
    expanded: &'b ExpandedPackageFeatures,
    edges: Vec<(&'static str, String, toml::Value)>,
}

fn push_weak_feature(weak: &mut Vec<(String, String)>, dependency: &str, feature: &str) -> Result<(), RunError> {
    let pair = (dependency.to_string(), feature.to_string());
    if weak.contains(&pair) {
        return Ok(());
    }
    if weak.len() >= MAX_WEAK_FEATURES {
        return Err(error("package weak-feature expansion exceeds bound"));
    }
    weak.push(pair);
    Ok(())
}

fn expand_package_features(
    manifest: &toml::Value,
    requested: &BTreeSet<String>,
) -> Result<ExpandedPackageFeatures, RunError> {
    let feature_defs = table(manifest, "features");
    let mut active = requested.clone();
    let mut optional = BTreeSet::new();
    let mut forwarded: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut weak = Vec::with_capacity(16);
    loop {
        let before = (active.clone(), optional.clone(), forwarded.clone());
        for feature in active.clone() {
            if let Some((dependency, f)) = feature.split_once('/') {
                if let Some(dependency) = dependency.strip_suffix('?') {
                    push_weak_feature(&mut weak, dependency, f)?;
                } else {
                    optional.insert(dependency.to_string());
                    forwarded.entry(dependency.into()).or_default().insert(f.into());
                }
            } else if let Some(dependency) = feature.strip_prefix("dep:") {
                optional.insert(dependency.into());
            } else if let Some(definition) = feature_defs.and_then(|v| v.get(&feature)) {
                active.extend(strings(Some(definition)));
            } else {
                optional.insert(feature);
            }
        }
        if before == (active.clone(), optional.clone(), forwarded.clone()) {
            break;
        }
    }
    active.retain(|f| !f.starts_with("dep:") && !f.contains('/'));
    Ok(ExpandedPackageFeatures {
        active,
        optional,
        forwarded,
        weak,
    })
}

fn append_target_edges(
    manifest: &toml::Value,
    kind: &'static str,
    optional: &BTreeSet<String>,
    edges: &mut Vec<(&'static str, String, toml::Value)>,
) -> Result<(), RunError> {
    let Some(targets) = table(manifest, "target") else {
        return Ok(());
    };
    for (predicate, target) in targets {
        let Some(deps) = table(target, kind) else { continue };
        let mut selected = deps
            .iter()
            .filter(|(name, value)| {
                value.get("optional").and_then(toml::Value::as_bool) != Some(true) || optional.contains(name.as_str())
            })
            .peekable();
        if selected.peek().is_none() || !cfg(predicate)? {
            continue;
        }
        for (name, value) in selected {
            if edges.len() >= MAX_PACKAGE_EDGES {
                return Err(error("package dependency edge count exceeds bound"));
            }
            edges.push((kind, name.clone(), value.clone()));
        }
    }
    Ok(())
}

fn collect_manifest_edges(
    package: &Package,
    optional: &BTreeSet<String>,
    has_build_scripts: bool,
) -> Result<Vec<(&'static str, String, toml::Value)>, RunError> {
    let mut edges = Vec::with_capacity(16);
    for kind in ["dependencies", "build-dependencies"] {
        if kind == "build-dependencies" && (!has_build_scripts || package.script.is_none()) {
            continue;
        }
        if let Some(deps) = table(&package.manifest, kind) {
            for (name, value) in deps {
                if edges.len() >= MAX_PACKAGE_EDGES {
                    return Err(error("package dependency edge count exceeds bound"));
                }
                edges.push((kind, name.clone(), value.clone()));
            }
        }
        append_target_edges(&package.manifest, kind, optional, &mut edges)?;
    }
    Ok(edges)
}

fn wire_package_edges<'a>(
    sources: &Sources,
    package: &mut Package,
    input: EdgeWiringInput<'a, '_>,
) -> Result<Vec<PendingPackage<'a>>, RunError> {
    package.dependencies.clear();
    package.build_dependencies.clear();
    let mut queued = Vec::with_capacity(input.edges.len());
    for (kind, alias, value) in input.edges {
        // Cargo does not resolve disabled optional edges. In particular,
        // an absent lockfile edge for an unselected target/feature is not
        // an ambiguous dependency identity.
        if value.get("optional").and_then(toml::Value::as_bool) == Some(true)
            && !input.expanded.optional.contains(&alias)
        {
            continue;
        }
        let DependencySelection {
            key: mut dependency,
            mut features,
            defaults: has_defaults,
            optional: is_optional,
            owner,
        } = sources.resolve_dependency(&DependencyRequest {
            package,
            context: input.context,
            selected_owner: input.owner,
            alias: &alias,
            value: &value,
            is_host: package.key.host || kind == "build-dependencies",
        })?;
        if is_optional && !input.expanded.optional.contains(&alias) {
            continue;
        }
        if let Some(lib) = sources.manifests.get(&dependency.manifest).and_then(|m| m.get("lib"))
            && lib.get("proc-macro").and_then(toml::Value::as_bool) == Some(true)
        {
            dependency.host = true;
        }
        if let Some(f) = input.expanded.forwarded.get(&alias) {
            features.extend(f.iter().cloned());
        }
        features.reserve(input.expanded.weak.len());
        for (name, feature) in &input.expanded.weak {
            if name == &alias {
                features.push(feature.clone());
            }
        }
        let edge = Edge {
            name: alias.replace('-', "_"),
            key: dependency.clone(),
        };
        if kind == "dependencies" {
            package.dependencies.push(edge);
        } else {
            package.build_dependencies.push(edge);
        }
        if queued.len() >= MAX_PACKAGE_EDGES {
            return Err(error("package dependency edge count exceeds bound"));
        }
        queued.push((dependency, features, has_defaults, owner));
    }
    Ok(queued)
}

fn topological_order(roots: &[Key], packages: &BTreeMap<Key, Package>) -> Result<Vec<Key>, RunError> {
    let max_packages = packages.len();
    let mut order = Vec::with_capacity(max_packages);
    let mut visited = BTreeSet::new();
    let mut active = BTreeSet::new();
    let mut stack = Vec::with_capacity(max_packages.saturating_mul(2).max(16));
    for root in roots {
        if stack.len() >= MAX_TOPO_STACK {
            return Err(error("original source package stack bound exceeded"));
        }
        stack.push((root.clone(), false));
        while let Some((key, is_exiting)) = stack.pop() {
            if is_exiting {
                active.remove(&key);
                if visited.len() >= max_packages || order.len() >= max_packages {
                    return Err(error("source package graph exceeds bound"));
                }
                visited.insert(key.clone());
                order.push(key);
                continue;
            }
            if visited.contains(&key) {
                continue;
            }
            if active.contains(&key) {
                return Err(error(format!("original source package cycle at {}", key.manifest)));
            }
            if active.len() >= max_packages {
                return Err(error("source package graph exceeds bound"));
            }
            active.insert(key.clone());
            let package =
                packages.get(&key).ok_or_else(|| error(format!("missing resolved package {}", key.manifest)))?;
            if stack.len() >= MAX_TOPO_STACK {
                return Err(error("original source package stack bound exceeded"));
            }
            stack.push((key, true));
            for edge in package.dependencies.iter().chain(&package.build_dependencies).rev() {
                if stack.len() >= MAX_TOPO_STACK {
                    return Err(error("original source package stack bound exceeded"));
                }
                stack.push((edge.key.clone(), false));
            }
        }
    }
    Ok(order)
}

fn merge_feature_request<'a>(
    feature_requests: &mut BTreeMap<Key, FeatureRequest<'a>>,
    package: &Package,
    features: Vec<String>,
    has_defaults: bool,
    owner: Option<&'a toml::Value>,
) -> Result<Option<BTreeSet<String>>, RunError> {
    let key = &package.key;
    let before = feature_requests.get(key).map(|request| request.features.clone());
    let request = feature_requests.entry(key.clone()).or_insert_with(|| FeatureRequest {
        features: BTreeSet::new(),
        owner,
    });
    if request.owner.map(std::ptr::from_ref) != owner.map(std::ptr::from_ref) {
        return Err(error(format!("original manifest selected with different locked identities: {}", key.manifest)));
    }
    let requested = &mut request.features;
    requested.extend(features);
    if has_defaults && table(&package.manifest, "features").is_some_and(|features| features.contains_key("default")) {
        requested.insert("default".into());
    }
    if before.as_ref() == Some(requested) {
        return Ok(None);
    }
    Ok(Some(requested.clone()))
}

pub(crate) fn resolve(sources: &Sources, goals: &[(&str, &[&str])]) -> Result<Topology, RunError> {
    resolve_with_scripts(sources, goals, true)
}
pub(crate) fn resolve_with_scripts(
    sources: &Sources,
    goals: &[(&str, &[&str])],
    build_scripts: bool,
) -> Result<Topology, RunError> {
    let roots = goals
        .iter()
        .map(|(path, _)| Key {
            manifest: (*path).into(),
            host: false,
        })
        .collect::<Vec<_>>();
    let Some(context) = sources.resolution_context(&roots)? else {
        return Ok(Topology {
            packages: BTreeMap::new(),
            roots,
            order: Vec::new(),
        });
    };
    let mut packages = BTreeMap::new();
    let mut pending = VecDeque::with_capacity(roots.len().max(16));
    for ((_, features), key) in goals.iter().zip(&roots) {
        pending.push_back((key.clone(), features.iter().map(|v| (*v).to_string()).collect::<Vec<_>>(), true, None));
    }
    let mut feature_requests: BTreeMap<Key, FeatureRequest<'_>> = BTreeMap::new();
    while let Some((key, features, has_defaults, owner)) = pending.pop_front() {
        if packages.len() >= MAX_PACKAGES && !packages.contains_key(&key) {
            return Err(error("source package graph exceeds bound"));
        }
        let mut package = match packages.remove(&key) {
            Some(package) => package,
            None => sources.package(&key)?,
        };
        let Some(requested) = merge_feature_request(&mut feature_requests, &package, features, has_defaults, owner)?
        else {
            if packages.len() >= MAX_PACKAGES {
                return Err(error("source package graph exceeds bound"));
            }
            packages.insert(key, package);
            continue;
        };
        let expanded = expand_package_features(&package.manifest, &requested)?;
        package.features = expanded.active.clone();
        let edges = collect_manifest_edges(&package, &expanded.optional, build_scripts)?;
        let queued = wire_package_edges(sources, &mut package, EdgeWiringInput {
            context: &context,
            owner,
            expanded: &expanded,
            edges,
        })?;
        pending.extend(queued);
        if packages.len() >= MAX_PACKAGES {
            return Err(error("source package graph exceeds bound"));
        }
        packages.insert(key, package);
    }
    let order = topological_order(&roots, &packages)?;
    Ok(Topology { packages, roots, order })
}

#[cfg(test)]
#[path = "source_built_rust_resolve_tests.rs"]
mod tests;
