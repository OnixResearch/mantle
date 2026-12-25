#![forbid(unsafe_code)]

//! Native Cargo.lock parsing, source closure digests, vendor checksum verification, and captured
//! git source planning.

use super::*;

pub(super) fn native_path_cargo_packages(
    root: &Path,
    options: &RustPlanOptions,
) -> Result<Vec<CargoPackage>, RunError> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    const MAX_NATIVE_PATH_PACKAGES: usize = 4096;
    let mut blockers = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    let mut queued = native_workspace_manifest_paths(root, &mut blockers).into_iter().collect::<VecDeque<_>>();
    if !blockers.is_empty() {
        let messages = blockers
            .iter()
            .map(|blocker| format!("{}: {}", blocker.class, blocker.message))
            .collect::<Vec<_>>()
            .join("; ");
        return Err(RunError::Internal(format!("native Cargo-free manifest discovery failed: {messages}")));
    }
    let mut visited = BTreeSet::new();
    let mut packages = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    while let Some(manifest_path) = queued.pop_front() {
        let normalized_manifest = normalize_path_string(&manifest_path);
        if !visited.insert(normalized_manifest) {
            continue;
        }
        if visited.len() > MAX_NATIVE_PATH_PACKAGES {
            return Err(RunError::Internal(format!(
                "native Cargo-free manifest discovery exceeded {MAX_NATIVE_PATH_PACKAGES} path packages"
            )));
        }
        let manifest = read_native_manifest(&manifest_path).map_err(RunError::Internal)?;
        queued.extend(native_manifest_path_dependency_manifests(&manifest_path, &manifest));
        packages.push(native_path_cargo_package_from_manifest(root, &manifest_path, &manifest, options)?);
    }
    packages.sort_by(|left, right| left.id.cmp(&right.id));
    packages.dedup_by(|left, right| left.id == right.id);
    Ok(packages)
}

pub(super) fn native_reachable_lock_source_cargo_packages(
    vendor_roots: &[PathBuf],
    facts: &NativeLockfileFacts,
    lock_packages: &[LockPackage],
    root_packages: &[CargoPackage],
) -> Vec<CargoPackage> {
    let reachable = reachable_lock_package_keys(facts, root_packages);
    let mut packages = native_lock_source_cargo_packages(vendor_roots, lock_packages)
        .into_iter()
        .filter(|package| {
            reachable.contains(&lock_package_key(LockPackageKeyInputs {
                name: &package.name,
                version: &package.version,
                source: package.source.as_deref(),
            }))
        })
        .collect::<Vec<_>>();
    packages.sort_by(|left, right| left.id.cmp(&right.id));
    packages.dedup_by(|left, right| left.id == right.id);
    packages
}

pub(super) fn reachable_lock_package_keys(
    facts: &NativeLockfileFacts,
    root_packages: &[CargoPackage],
) -> BTreeSet<(String, String, Option<String>)> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let package_by_key = facts
        .packages
        .iter()
        .map(|package| {
            (
                lock_package_key(LockPackageKeyInputs {
                    name: &package.name,
                    version: &package.version,
                    source: package.source.as_deref(),
                }),
                package,
            )
        })
        .collect::<BTreeMap<_, _>>();
    let mut reachable = BTreeSet::new();
    let mut queue = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    for package in root_packages {
        let key = lock_package_key(LockPackageKeyInputs {
            name: &package.name,
            version: &package.version,
            source: package.source.as_deref(),
        });
        if package_by_key.contains_key(&key) && reachable.insert(key.clone()) {
            queue.push(key);
        }
    }
    let mut cursor = 0usize;
    while cursor < queue.len() {
        if cursor >= NATIVE_LOCK_REACHABILITY_MAX_STEPS {
            break;
        }
        let key = queue[cursor].clone();
        cursor += 1;
        let Some(package) = package_by_key.get(&key) else {
            continue;
        };
        for dependency in &package.dependencies {
            for dependency_key in lock_dependency_matching_keys(facts, dependency) {
                if reachable.insert(dependency_key.clone()) {
                    queue.push(dependency_key);
                }
            }
        }
    }
    reachable
}

pub(super) fn lock_dependency_matching_keys(
    facts: &NativeLockfileFacts,
    dependency: &NativeLockDependencyFact,
) -> Vec<(String, String, Option<String>)> {
    let mut keys = facts
        .packages
        .iter()
        .filter(|package| package.name == dependency.name)
        .filter(|package| dependency.version.as_ref().is_none_or(|version| package.version == *version))
        .filter(|package| dependency.source.as_ref().is_none_or(|source| package.source.as_ref() == Some(source)))
        .map(|package| {
            lock_package_key(LockPackageKeyInputs {
                name: &package.name,
                version: &package.version,
                source: package.source.as_deref(),
            })
        })
        .collect::<Vec<_>>();
    keys.sort();
    keys.dedup();
    keys
}

pub(super) struct LockPackageKeyInputs<'a> {
    pub(super) name: &'a str,
    pub(super) version: &'a str,
    pub(super) source: Option<&'a str>,
}

pub(super) fn lock_package_key(inputs: LockPackageKeyInputs<'_>) -> (String, String, Option<String>) {
    (inputs.name.to_string(), inputs.version.to_string(), inputs.source.map(ToString::to_string))
}

pub(super) fn native_lock_source_cargo_packages(
    vendor_roots: &[PathBuf],
    lock_packages: &[LockPackage],
) -> Vec<CargoPackage> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut packages = lock_packages
        .iter()
        .filter_map(|package| native_lock_source_cargo_package(vendor_roots, package))
        .collect::<Vec<_>>();
    packages.sort_by(|left, right| left.id.cmp(&right.id));
    packages.dedup_by(|left, right| left.id == right.id);
    packages
}

pub(super) fn cargo_packages_with_declared_git_manifests(root: &Path, packages: &[CargoPackage]) -> Vec<CargoPackage> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut vendor_blockers = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    let vendor_roots = declared_vendor_roots(root, &mut vendor_blockers);
    debug_assert!(vendor_blockers.len() <= MAX_SOURCE_TREE_ENTRIES);
    packages
        .iter()
        .map(|package| {
            if source_kind(package.source.as_deref()) != SourceKind::Git {
                return package.clone();
            }
            let manifest_path = locate_declared_vendor_manifest(DeclaredVendorManifestInputs {
                vendor_roots: &vendor_roots,
                name: &package.name,
                version: &package.version,
            });
            let Some(manifest_path) = manifest_path else {
                return package.clone();
            };
            let mut normalized = package.clone();
            normalized.manifest_path = normalize_path_string(&manifest_path);
            normalized
        })
        .collect()
}

pub(super) fn native_lock_source_cargo_package(
    vendor_roots: &[PathBuf],
    package: &LockPackage,
) -> Option<CargoPackage> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let source = package.source.as_ref()?;
    let kind = source_kind(Some(source));
    if !matches!(kind, SourceKind::Registry | SourceKind::Git) {
        return None;
    }
    // A git-sourced package resolves inside its captured repository tree when
    // one is present, so intra-repository path dependencies keep their real
    // relative layout. Per-crate vendored copies are the fallback for
    // registry-sourced packages and older git captures.
    let captured = if kind == SourceKind::Git {
        locate_captured_git_manifest(CapturedGitManifestInputs {
            vendor_roots,
            source,
            name: &package.name,
            version: &package.version,
        })
    } else {
        None
    };
    let manifest_path = captured
        .or_else(|| {
            locate_declared_vendor_manifest(DeclaredVendorManifestInputs {
                vendor_roots,
                name: &package.name,
                version: &package.version,
            })
        })
        .map(|path| normalize_path_string(&path))
        .unwrap_or_default();
    Some(CargoPackage {
        id: cargo_source_package_id(CargoSourcePackageIdInputs {
            source,
            name: &package.name,
            version: &package.version,
        }),
        name: package.name.clone(),
        version: package.version.clone(),
        source: Some(source.clone()),
        manifest_path,
        targets: Vec::new(),
        features: BTreeMap::new(),
    })
}

pub(super) fn native_registry_cargo_packages_from_sources(
    sources: &[NativeRegistrySourceSummary],
) -> Vec<CargoPackage> {
    let mut packages = sources
        .iter()
        .map(|source| CargoPackage {
            id: source.package_id.clone(),
            name: source.name.clone(),
            version: source.version.clone(),
            source: Some(source.source.clone()),
            manifest_path: source.manifest_path.clone(),
            targets: Vec::new(),
            features: BTreeMap::new(),
        })
        .collect::<Vec<_>>();
    packages.sort_by(|left, right| left.id.cmp(&right.id));
    packages.dedup_by(|left, right| left.id == right.id);
    packages
}

pub(super) fn native_git_cargo_packages_from_lock(lock_source_packages: &[CargoPackage]) -> Vec<CargoPackage> {
    let mut packages = lock_source_packages
        .iter()
        .filter(|package| source_kind(package.source.as_deref()) == SourceKind::Git)
        .cloned()
        .collect::<Vec<_>>();
    packages.sort_by(|left, right| left.id.cmp(&right.id));
    packages.dedup_by(|left, right| left.id == right.id);
    packages
}

/// Directory under a vendor root that holds captured git repositories with
/// their original repository layout.
pub(super) const CAPTURED_GIT_REPOSITORY_DIR: &str = "git-repositories";

pub(super) struct CapturedGitManifestInputs<'a> {
    pub(super) vendor_roots: &'a [PathBuf],
    pub(super) source: &'a str,
    pub(super) name: &'a str,
    pub(super) version: &'a str,
}

pub(super) struct CapturedGitRepositoryRootInputs<'a> {
    pub(super) source: &'a str,
}

/// Deterministic repository directory for a lock source: strip the cargo
/// prefix, any `?rev`/`?branch`/`?tag` query and `#fragment`, drop a trailing
/// `.git`, then split the remaining host and path into directories.
pub(super) fn captured_git_repository_root(inputs: CapturedGitRepositoryRootInputs<'_>) -> Option<PathBuf> {
    let source = inputs.source.strip_prefix("git+")?;
    let without_fragment = source.split('#').next().unwrap_or(source);
    let without_query = without_fragment.split('?').next().unwrap_or(without_fragment);
    let without_scheme = without_query
        .strip_prefix("https://")
        .or_else(|| without_query.strip_prefix("http://"))
        .or_else(|| without_query.strip_prefix("ssh://git@"))
        .or_else(|| without_query.strip_prefix("ssh://"))
        .or_else(|| without_query.strip_prefix("git://"))?;
    let without_user = without_scheme.strip_prefix("git@").unwrap_or(without_scheme);
    let without_suffix = without_user.strip_suffix(".git").unwrap_or(without_user);
    let mut path = PathBuf::new();
    for component in without_suffix.split('/').filter(|component| !component.is_empty()) {
        if component == "." || component == ".." || component.contains('\\') || component.contains('\0') {
            return None;
        }
        path.push(component);
    }
    if path.as_os_str().is_empty() {
        return None;
    }
    Some(path)
}

/// Effective package version of a captured member: a literal, or the nearest
/// ancestor workspace's inherited `[workspace.package] version`, bounded by the
/// repository root.
pub(super) fn captured_git_package_version(
    manifest_path: &Path,
    repository_root: &Path,
    version: &NativeManifestInheritedString,
) -> Option<String> {
    const { assert!(MAX_SOURCE_TREE_ENTRIES > 0) };
    if !version.workspace {
        return version.value.clone();
    }
    let mut current = manifest_path.parent();
    let mut visited = 0usize;
    while let Some(directory) = current {
        visited = visited.saturating_add(1);
        if visited > MAX_SOURCE_TREE_ENTRIES {
            return None;
        }
        let manifest_path = directory.join("Cargo.toml");
        if manifest_path.is_file() {
            let text = fs::read_to_string(&manifest_path).ok()?;
            let manifest: toml::Value = toml::from_str(&text).ok()?;
            if let Some(value) = manifest
                .get("workspace")
                .and_then(|workspace| workspace.get("package"))
                .and_then(|package| package.get("version"))
                .and_then(toml::Value::as_str)
            {
                return Some(value.to_string());
            }
        }
        if directory == repository_root {
            return None;
        }
        current = directory.parent();
    }
    None
}

/// Locate the member manifest of a git package inside its captured repository
/// tree. Exactly one manifest may declare this package name and version;
/// several matches or none leave the package unresolved instead of choosing by
/// traversal order. Traversal is deterministic and bounded.
pub(super) fn locate_captured_git_manifest(inputs: CapturedGitManifestInputs<'_>) -> Option<PathBuf> {
    const { assert!(MAX_SOURCE_TREE_ENTRIES > 0) };
    let relative = captured_git_repository_root(CapturedGitRepositoryRootInputs { source: inputs.source })?;
    for vendor_root in inputs.vendor_roots {
        let root = vendor_root.join(CAPTURED_GIT_REPOSITORY_DIR).join(&relative);
        if !root.is_dir() {
            continue;
        }
        let mut pending = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
        pending.push(root.clone());
        let mut visited = 0usize;
        let mut matches = Vec::with_capacity(UNIQUE_CANDIDATE_COUNT);
        while let Some(directory) = pending.pop() {
            visited = visited.saturating_add(1);
            if visited > MAX_SOURCE_TREE_ENTRIES {
                return None;
            }
            let entries = fs::read_dir(&directory).ok()?;
            let mut children = Vec::new();
            for entry in entries.flatten() {
                let file_type = entry.file_type().ok()?;
                if file_type.is_dir() {
                    let name = entry.file_name();
                    if name == ".git" || name == "target" {
                        continue;
                    }
                    children.push(entry.path());
                    continue;
                }
                if entry.file_name() == "Cargo.toml" && file_type.is_file() {
                    let manifest = read_native_manifest(&entry.path()).ok()?;
                    if manifest.package.as_ref().is_some_and(|package| {
                        package.name == inputs.name
                            && captured_git_package_version(&entry.path(), &root, &package.version).as_deref()
                                == Some(inputs.version)
                    }) {
                        matches.push(entry.path());
                        if matches.len() > UNIQUE_CANDIDATE_COUNT {
                            return None;
                        }
                    }
                }
            }
            children.sort();
            pending.extend(children.into_iter().rev());
        }
        if matches.len() == UNIQUE_CANDIDATE_COUNT {
            return matches.pop();
        }
    }
    None
}

pub(super) struct DeclaredVendorManifestInputs<'a> {
    pub(super) vendor_roots: &'a [PathBuf],
    pub(super) name: &'a str,
    pub(super) version: &'a str,
}

pub(super) fn locate_declared_vendor_manifest(inputs: DeclaredVendorManifestInputs<'_>) -> Option<PathBuf> {
    let DeclaredVendorManifestInputs {
        vendor_roots,
        name,
        version,
    } = inputs;
    for vendor_root in vendor_roots {
        let versioned = vendor_root.join(format!("{name}-{version}")).join("Cargo.toml");
        if versioned.is_file() {
            return Some(versioned);
        }
        let unversioned = vendor_root.join(name).join("Cargo.toml");
        if unversioned.is_file() {
            return Some(unversioned);
        }
    }
    None
}

pub(super) struct CargoSourcePackageIdInputs<'a> {
    pub(super) source: &'a str,
    pub(super) name: &'a str,
    pub(super) version: &'a str,
}

pub(super) fn cargo_source_package_id(inputs: CargoSourcePackageIdInputs<'_>) -> String {
    format!("{}#{}@{}", inputs.source, inputs.name, inputs.version)
}

pub(super) fn native_manifest_path_dependency_manifests(
    manifest_path: &Path,
    manifest: &NativeManifest,
) -> Vec<PathBuf> {
    let Some(source_root) = manifest_path.parent() else {
        return Vec::new();
    };
    let mut manifests = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    manifests.extend(native_dependency_table_path_manifests(source_root, &manifest.dependencies));
    manifests.extend(native_dependency_table_path_manifests(source_root, &manifest.build_dependencies));
    for target in manifest.target.values() {
        manifests.extend(native_dependency_table_path_manifests(source_root, &target.dependencies));
    }
    manifests.sort();
    manifests.dedup();
    manifests
}

pub(super) fn native_dependency_table_path_manifests(
    source_root: &Path,
    dependencies: &BTreeMap<String, toml::Value>,
) -> Vec<PathBuf> {
    dependencies
        .values()
        .filter_map(|dependency| dependency.get("path").and_then(toml::Value::as_str))
        .map(|path| source_root.join(path).join("Cargo.toml"))
        .collect()
}

pub(super) fn native_path_cargo_package_from_manifest(
    root: &Path,
    manifest_path: &Path,
    manifest: &NativeManifest,
    options: &RustPlanOptions,
) -> Result<CargoPackage, RunError> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let package = manifest.package.as_ref().ok_or_else(|| {
        RunError::Internal(format!("Cargo-free native package manifest lacks [package]: {}", manifest_path.display()))
    })?;
    let version = native_package_version(root, &package.name, &package.version).map_err(|blocker| {
        RunError::Internal(format!(
            "Cargo-free native package version failed for {}: {}",
            package.name, blocker.message
        ))
    })?;
    let edition = native_package_edition(root, &package.name, &package.edition).map_err(|blocker| {
        RunError::Internal(format!(
            "Cargo-free native package edition failed for {}: {}",
            package.name, blocker.message
        ))
    })?;
    let source_root = manifest_path.parent().ok_or_else(|| {
        RunError::Internal(format!("Cargo-free manifest path has no parent: {}", manifest_path.display()))
    })?;
    let native_targets = native_targets_for_manifest(NativeTargetsForManifestInputs {
        source_root,
        package_name: &package.name,
        package_version: &version,
        package_edition: &edition,
        manifest,
    })
    .map_err(|blocker| RunError::Internal(format!("Cargo-free native target planning failed: {}", blocker.message)))?;
    let targets = native_targets
        .into_iter()
        .map(|target| CargoTarget {
            name: target.name,
            kind: vec![target.kind],
            src_path: target.source_path,
        })
        .collect::<Vec<_>>();
    let selected_features = native_selected_features(
        options,
        &manifest.features,
        &native_optional_dependency_names(&manifest.dependencies),
    );
    Ok(CargoPackage {
        id: cargo_path_package_id(CargoPathPackageIdInputs {
            name: &package.name,
            version: &version,
        }),
        name: package.name.clone(),
        version,
        source: None,
        manifest_path: normalize_path_string(manifest_path),
        targets,
        features: BTreeMap::from([("default".to_string(), selected_features)]),
    })
}

pub(super) fn lockfile_identity(root: &Path) -> Result<LockfileIdentity, RunError> {
    let path = root.join("Cargo.lock");
    let bytes = std::fs::read(&path)
        .map_err(|err| RunError::Internal(format!("Rust plan requires a Cargo.lock at {}: {err}", path.display())))?;
    Ok(LockfileIdentity {
        path: normalize_path_string(&path),
        blake3: blake3::hash(&bytes).to_hex().to_string(),
    })
}

pub(super) fn summarize_packages(packages: Vec<CargoPackage>, workspace_members: &[String]) -> Vec<PackageSummary> {
    let workspace_member_set: BTreeSet<&str> = workspace_members.iter().map(String::as_str).collect();
    let mut summaries: Vec<PackageSummary> = packages
        .into_iter()
        .filter(|package| workspace_member_set.contains(package.id.as_str()))
        .map(|package| PackageSummary {
            id: package.id,
            name: package.name,
            version: package.version,
            source: package.source,
            manifest_path: normalize_path_string(Path::new(&package.manifest_path)),
        })
        .collect();
    summaries.sort_by(|left, right| left.id.cmp(&right.id));
    summaries
}

pub(super) fn summarize_source_closure(
    packages: &[CargoPackage],
    lock_packages: &[LockPackage],
) -> Result<SourceClosureSummary, RunError> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut sources = Vec::with_capacity(packages.len());
    let mut blockers = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    for package in packages {
        let kind = source_kind(package.source.as_deref());
        let lockfile_identity = find_lock_package(package, lock_packages).map(|lock_package| LockPackageIdentity {
            name: lock_package.name.clone(),
            version: lock_package.version.clone(),
            source: lock_package.source.clone(),
            checksum: lock_package.checksum.clone(),
        });
        let resolved_revision = package.source.as_deref().and_then(source_revision);
        let digest = source_digest(package, &kind, lockfile_identity.as_ref());
        let source_digest = match digest {
            Ok(source_digest) => source_digest,
            Err(blocker) => {
                blockers.push(blocker);
                SourceDigest {
                    algorithm: "missing".to_string(),
                    value: "missing".to_string(),
                }
            }
        };
        sources.push(SourceInputSummary {
            package_id: package.id.clone(),
            name: package.name.clone(),
            version: package.version.clone(),
            kind,
            source: package.source.clone(),
            manifest_path: normalize_path_string(Path::new(&package.manifest_path)),
            lockfile_identity,
            resolved_revision,
            source_digest,
        });
    }
    sources.sort_by(|left, right| left.package_id.cmp(&right.package_id));
    blockers.sort_by(|left, right| left.package_id.cmp(&right.package_id).then(left.class.cmp(&right.class)));
    let digest_blake3 = source_closure_digest(&sources, &blockers)?;
    Ok(SourceClosureSummary {
        source_count: sources.len(),
        ready: blockers.is_empty(),
        digest_blake3,
        sources,
        blockers,
    })
}

pub(super) fn parse_lockfile_packages(root: &Path) -> Result<Vec<LockPackage>, RunError> {
    let facts = parse_lockfile_facts(root)?;
    Ok(lock_packages_from_facts(&facts))
}

pub(super) fn parse_lockfile_facts(root: &Path) -> Result<NativeLockfileFacts, RunError> {
    let path = root.join("Cargo.lock");
    let text = fs::read_to_string(&path).map_err(|err| {
        RunError::Internal(format!("Rust plan requires a readable Cargo.lock at {}: {err}", path.display()))
    })?;
    parse_native_lockfile_text(NativeTextParseInputs {
        path_label: &path.display().to_string(),
        text: &text,
    })
    .map_err(RunError::Internal)
}

pub(super) struct NativeTextParseInputs<'a> {
    pub(super) path_label: &'a str,
    pub(super) text: &'a str,
}

pub(super) fn parse_native_lockfile_text(inputs: NativeTextParseInputs<'_>) -> Result<NativeLockfileFacts, String> {
    let NativeTextParseInputs { path_label, text } = inputs;
    debug_assert!(!path_label.is_empty());
    let lockfile: CargoLockfile =
        toml::from_str(text).map_err(|err| format!("parsing lockfile {path_label}: {err}"))?;
    let mut packages = lockfile.package.into_iter().map(native_lock_package_fact).collect::<Vec<_>>();
    packages.sort();
    packages.dedup();
    Ok(NativeLockfileFacts { packages })
}

pub(super) fn native_lock_package_fact(package: CargoLockPackageRecord) -> NativeLockfilePackageFact {
    debug_assert!(!package.name.is_empty());
    debug_assert!(!package.version.is_empty());
    let mut dependencies = package
        .dependencies
        .iter()
        .map(|dependency| parse_lock_dependency_fact(dependency))
        .collect::<Vec<_>>();
    dependencies.sort();
    dependencies.dedup();
    NativeLockfilePackageFact {
        name: package.name,
        version: package.version,
        revision: lock_source_revision(package.source.as_deref()),
        source: package.source,
        checksum: package.checksum,
        dependencies,
    }
}

pub(super) fn parse_lock_dependency_fact(raw: &str) -> NativeLockDependencyFact {
    debug_assert!(!raw.is_empty());
    let (name_and_version, source) = split_lock_dependency_source(raw);
    let mut parts = name_and_version.split_whitespace().collect::<Vec<_>>();
    let version = parts
        .last()
        .copied()
        .filter(|candidate| lock_dependency_version_like(candidate))
        .map(str::to_string);
    if version.is_some() {
        let _ = parts.pop();
    }
    NativeLockDependencyFact {
        raw: raw.to_string(),
        name: parts.join(" "),
        version,
        source: source.map(str::to_string),
    }
}

pub(super) fn split_lock_dependency_source(raw: &str) -> (&str, Option<&str>) {
    if let Some((name_and_version, source)) = raw.strip_suffix(')').and_then(|trimmed| trimmed.rsplit_once(" (")) {
        return (name_and_version, Some(source));
    }
    (raw, None)
}

pub(super) fn lock_dependency_version_like(candidate: &str) -> bool {
    candidate.as_bytes().first().is_some_and(u8::is_ascii_digit) && candidate.contains('.')
}

pub(super) fn lock_source_revision(source: Option<&str>) -> Option<String> {
    source
        .and_then(|source| source.split_once('#').map(|(_, revision)| revision.to_string()))
        .filter(|revision| !revision.is_empty())
}

pub(super) fn lock_packages_from_facts(facts: &NativeLockfileFacts) -> Vec<LockPackage> {
    facts
        .packages
        .iter()
        .map(|package| LockPackage {
            name: package.name.clone(),
            version: package.version.clone(),
            source: package.source.clone(),
            checksum: package.checksum.clone(),
        })
        .collect()
}

pub(super) fn find_lock_package<'a>(
    package: &CargoPackage,
    lock_packages: &'a [LockPackage],
) -> Option<&'a LockPackage> {
    lock_packages.iter().find(|lock_package| {
        lock_package.name == package.name
            && lock_package.version == package.version
            && lock_source_matches(lock_package.source.as_deref(), package.source.as_deref())
    })
}

pub(super) fn lock_source_matches(lock_source: Option<&str>, metadata_source: Option<&str>) -> bool {
    match (lock_source, metadata_source) {
        (None, None) => true,
        (Some(lock_source), Some(metadata_source)) => lock_source == metadata_source,
        _ => false,
    }
}

pub(super) fn source_kind(source: Option<&str>) -> SourceKind {
    match source {
        None => SourceKind::Path,
        Some(source) if source.starts_with(CARGO_REGISTRY_SOURCE_PREFIX) => SourceKind::Registry,
        Some(source) if source.starts_with(CARGO_GIT_SOURCE_PREFIX) => SourceKind::Git,
        Some(_) => SourceKind::Other,
    }
}

pub(super) fn source_revision(source: &str) -> Option<String> {
    source
        .rsplit_once('#')
        .and_then(|(_, revision)| (!revision.is_empty()).then(|| revision.to_string()))
}

pub(super) fn source_digest(
    package: &CargoPackage,
    kind: &SourceKind,
    lockfile_identity: Option<&LockPackageIdentity>,
) -> Result<SourceDigest, SourceClosureBlocker> {
    match kind {
        SourceKind::Path => path_source_digest(package),
        SourceKind::Registry => registry_source_digest(package, lockfile_identity),
        SourceKind::Git => git_source_digest(package),
        SourceKind::Other => Err(SourceClosureBlocker {
            package_id: package.id.clone(),
            class: "unsupported-source-kind".to_string(),
            message: "Cargo source kind is not registry, git, or path".to_string(),
        }),
    }
}

pub(super) fn registry_source_digest(
    package: &CargoPackage,
    lockfile_identity: Option<&LockPackageIdentity>,
) -> Result<SourceDigest, SourceClosureBlocker> {
    let Some(checksum) = lockfile_identity.and_then(|identity| identity.checksum.as_ref()) else {
        return Err(SourceClosureBlocker {
            package_id: package.id.clone(),
            class: "missing-registry-checksum".to_string(),
            message: "registry package lacks a Cargo.lock checksum".to_string(),
        });
    };
    Ok(SourceDigest {
        algorithm: REGISTRY_SOURCE_DIGEST_ALGORITHM.to_string(),
        value: checksum.clone(),
    })
}

pub(super) fn git_source_digest(package: &CargoPackage) -> Result<SourceDigest, SourceClosureBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let Some(source) = package.source.as_deref() else {
        return Err(SourceClosureBlocker {
            package_id: package.id.clone(),
            class: "missing-git-source".to_string(),
            message: "git package lacks a source URL".to_string(),
        });
    };
    let Some(revision) = source_revision(source) else {
        return Err(SourceClosureBlocker {
            package_id: package.id.clone(),
            class: "missing-git-revision".to_string(),
            message: "git package lacks a resolved revision".to_string(),
        });
    };
    Ok(SourceDigest {
        algorithm: GIT_SOURCE_DIGEST_ALGORITHM.to_string(),
        value: revision,
    })
}

pub(super) fn path_source_digest(package: &CargoPackage) -> Result<SourceDigest, SourceClosureBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let manifest_path = Path::new(&package.manifest_path);
    let Some(source_root) = manifest_path.parent() else {
        return Err(SourceClosureBlocker {
            package_id: package.id.clone(),
            class: "invalid-path-source".to_string(),
            message: "path package manifest has no parent directory".to_string(),
        });
    };
    hash_path_source_tree(source_root)
        .map(|value| SourceDigest {
            algorithm: PATH_SOURCE_DIGEST_ALGORITHM.to_string(),
            value,
        })
        .map_err(|message| SourceClosureBlocker {
            package_id: package.id.clone(),
            class: "path-source-unreadable".to_string(),
            message,
        })
}

pub(super) fn hash_path_source_tree(root: &Path) -> Result<String, String> {
    let mut files = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    collect_source_files(root, &mut files)?;
    let mut hasher = blake3::Hasher::new();
    for file in files {
        let relative = file.strip_prefix(root).map_err(|err| format!("normalizing {}: {err}", file.display()))?;
        let relative_text = normalize_path_string(relative);
        let bytes = fs::read(&file).map_err(|err| format!("reading path source {}: {err}", file.display()))?;
        hasher.update(b"file\0");
        hasher.update(relative_text.as_bytes());
        hasher.update(b"\0");
        hasher.update(bytes.len().to_string().as_bytes());
        hasher.update(b"\0");
        hasher.update(&bytes);
        hasher.update(b"\0");
    }
    Ok(hasher.finalize().to_hex().to_string())
}

pub(super) fn collect_source_files(root: &Path, files: &mut Vec<PathBuf>) -> Result<(), String> {
    const { assert!(MAX_SOURCE_TREE_ENTRIES > 0) };
    let mut directories = Vec::with_capacity(1);
    directories.push(root.to_path_buf());
    debug_assert_eq!(directories.len(), 1);
    let mut visited_entries = 0usize;

    while let Some(directory) = directories.pop() {
        let entries = fs::read_dir(&directory)
            .map_err(|err| format!("reading path source directory {}: {err}", directory.display()))?;
        for entry in entries {
            visited_entries =
                visited_entries.checked_add(1).ok_or_else(|| "path source entry count overflowed".to_string())?;
            if visited_entries > MAX_SOURCE_TREE_ENTRIES {
                return Err(format!("path source tree exceeds {MAX_SOURCE_TREE_ENTRIES} entries"));
            }
            let entry = entry.map_err(|err| format!("reading path source directory {}: {err}", directory.display()))?;
            let path = entry.path();
            if should_skip_source_entry(root, &directory, entry.file_name().as_os_str()) {
                continue;
            }
            let file_type =
                entry.file_type().map_err(|err| format!("reading path source metadata {}: {err}", path.display()))?;
            if file_type.is_dir() {
                directories.push(path);
            } else if file_type.is_file() {
                files.push(path);
            }
        }
    }
    files.sort();
    debug_assert!(visited_entries <= MAX_SOURCE_TREE_ENTRIES);
    Ok(())
}

pub(super) fn should_skip_source_entry(root: &Path, directory: &Path, file_name: &OsStr) -> bool {
    let Some(name) = file_name.to_str() else {
        return false;
    };
    if PATH_SOURCE_DIGEST_SKIP_ANYWHERE.contains(&name) {
        return true;
    }
    directory == root && PATH_SOURCE_DIGEST_SKIP_AT_ROOT.contains(&name)
}

pub(super) fn source_closure_digest(
    sources: &[SourceInputSummary],
    blockers: &[SourceClosureBlocker],
) -> Result<String, RunError> {
    #[derive(Serialize)]
    struct Hashable<'a> {
        sources: &'a [SourceInputSummary],
        blockers: &'a [SourceClosureBlocker],
    }
    let canonical = serde_json::to_vec(&Hashable { sources, blockers })
        .map_err(|err| RunError::Internal(format!("canonicalizing Rust source closure: {err}")))?;
    Ok(blake3::hash(&canonical).to_hex().to_string())
}

#[derive(Debug, Deserialize)]
pub(super) struct CargoConfigToml {
    #[serde(default = "serde_default_empty_btree_map")]
    pub(super) source: BTreeMap<String, CargoConfigSource>,
}

#[derive(Debug, Deserialize, Default)]
pub(super) struct CargoConfigSource {
    pub(super) directory: Option<String>,
    #[serde(rename = "replace-with")]
    pub(super) replace_with: Option<String>,
}

pub(super) struct NativeRegistryPackageInputs<'a> {
    pub(super) root: &'a Path,
    pub(super) package: &'a CargoPackage,
    pub(super) lock_packages: &'a [LockPackage],
    pub(super) vendor_roots: &'a [PathBuf],
}

pub(super) fn native_registry_source(
    inputs: NativeRegistryPackageInputs<'_>,
) -> Result<NativeRegistrySourceSummary, NativeRegistrySourceBlocker> {
    debug_assert_eq!(source_kind(inputs.package.source.as_deref()), SourceKind::Registry);
    debug_assert!(!inputs.package.id.is_empty());
    let package = inputs.package;
    let lock_identity = find_lock_package(package, inputs.lock_packages)
        .map(|lock_package| LockPackageIdentity {
            name: lock_package.name.clone(),
            version: lock_package.version.clone(),
            source: lock_package.source.clone(),
            checksum: lock_package.checksum.clone(),
        })
        .ok_or_else(|| {
            native_registry_blocker(NativeRegistryBlockerInputs {
                package_id: Some(package.id.clone()),
                class: "missing-lockfile-registry-identity",
                message: "registry package has no matching Cargo.lock package identity",
            })
        })?;
    let source = lock_identity.source.clone().or_else(|| package.source.clone()).ok_or_else(|| {
        native_registry_blocker(NativeRegistryBlockerInputs {
            package_id: Some(package.id.clone()),
            class: "missing-registry-source",
            message: "registry package lacks lockfile source material",
        })
    })?;
    if !source.starts_with(CARGO_REGISTRY_SOURCE_PREFIX) {
        return Err(native_registry_blocker(NativeRegistryBlockerInputs {
            package_id: Some(package.id.clone()),
            class: "unsupported-registry-source-kind",
            message: "native registry source planning supports only registry+ lockfile sources",
        }));
    }
    let checksum = lock_identity.checksum.clone().ok_or_else(|| {
        native_registry_blocker(NativeRegistryBlockerInputs {
            package_id: Some(package.id.clone()),
            class: "missing-registry-checksum",
            message: "registry package lacks Cargo.lock checksum material",
        })
    })?;
    let has_identity_mismatch = lock_identity.name != package.name
        || lock_identity.version != package.version
        || Some(source.clone()) != package.source;
    if has_identity_mismatch {
        return Err(native_registry_blocker(NativeRegistryBlockerInputs {
            package_id: Some(package.id.clone()),
            class: "cargo-oracle-registry-identity-mismatch",
            message: "Cargo oracle registry package identity differs from Cargo.lock identity",
        }));
    }
    let (vendor_root, manifest_path, source_digest) =
        bind_declared_vendor_source(inputs.root, package, &checksum, inputs.vendor_roots)?;
    Ok(NativeRegistrySourceSummary {
        package_id: package.id.clone(),
        name: package.name.clone(),
        version: package.version.clone(),
        source,
        source_class: "registry".to_string(),
        checksum,
        vendor_root: normalize_path_string(&vendor_root),
        manifest_path: normalize_path_string(&manifest_path),
        source_digest,
        lockfile_identity: lock_identity,
    })
}

pub(super) fn summarize_native_registry_source_planning(
    root: &Path,
    cargo_packages: &[CargoPackage],
    lock_packages: &[LockPackage],
    lockfile: &LockfileIdentity,
) -> Result<NativeRegistrySourcePlanningSummary, RunError> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut blockers = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    let vendor_roots = declared_vendor_roots(root, &mut blockers);
    summarize_native_registry_source_planning_with_roots(
        root,
        cargo_packages,
        lock_packages,
        lockfile,
        &vendor_roots,
        blockers,
    )
}

pub(super) fn summarize_native_registry_source_planning_with_roots(
    root: &Path,
    cargo_packages: &[CargoPackage],
    lock_packages: &[LockPackage],
    lockfile: &LockfileIdentity,
    vendor_roots: &[PathBuf],
    mut blockers: Vec<NativeRegistrySourceBlocker>,
) -> Result<NativeRegistrySourcePlanningSummary, RunError> {
    let mut sources = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    for package in cargo_packages
        .iter()
        .filter(|package| source_kind(package.source.as_deref()) == SourceKind::Registry)
    {
        match native_registry_source(NativeRegistryPackageInputs {
            root,
            package,
            lock_packages,
            vendor_roots,
        }) {
            Ok(source) => sources.push(source),
            Err(blocker) => blockers.push(blocker),
        }
    }
    append_native_patch_sources(root, cargo_packages, &mut sources, &mut blockers);
    sources.sort();
    blockers.sort();
    blockers.dedup();
    let comparison_status = if blockers.is_empty() { "matched" } else { "blocked" }.to_string();
    let digest_blake3 = native_registry_source_digest(NativeRegistrySourceDigestInputs {
        sources: &sources,
        blockers: &blockers,
        comparison_status: &comparison_status,
        lockfile_digest_blake3: &lockfile.blake3,
    })?;
    Ok(NativeRegistrySourcePlanningSummary {
        ready: blockers.is_empty(),
        comparison_status,
        lockfile_digest_blake3: lockfile.blake3.clone(),
        digest_blake3,
        sources,
        blockers,
        non_claims: vec![
            "declared-local-vendor-source-only".to_string(),
            "no-network-fetch".to_string(),
            "no-version-solving".to_string(),
            "no-ambient-cargo-cache".to_string(),
            "not-general-cargo-registry-compatibility".to_string(),
        ],
    })
}

pub(super) struct NativePatchSourceInputs<'a> {
    pub(super) root: &'a Path,
    pub(super) registry: &'a str,
    pub(super) dependency_key: &'a str,
    pub(super) value: &'a toml::Value,
    pub(super) cargo_packages: &'a [CargoPackage],
}

pub(super) fn native_patch_source(
    inputs: NativePatchSourceInputs<'_>,
) -> Result<NativeRegistrySourceSummary, NativeRegistrySourceBlocker> {
    debug_assert_eq!(inputs.registry, "crates-io");
    debug_assert!(!inputs.dependency_key.is_empty());
    let path = dependency_path(inputs.value).ok_or_else(|| {
        native_registry_blocker(NativeRegistryBlockerInputs {
            package_id: None,
            class: "unsupported-patch-source-kind",
            message: &format!("patch `{}` is outside the bounded local path patch fragment", inputs.dependency_key),
        })
    })?;
    let package_name = dependency_package_name(inputs.dependency_key, inputs.value);
    let patch_manifest = inputs.root.join(path).join("Cargo.toml");
    if !patch_manifest.is_file() {
        return Err(native_registry_blocker(NativeRegistryBlockerInputs {
            package_id: None,
            class: "missing-patch-source-manifest",
            message: &format!(
                "patch `{}` manifest {} is not readable",
                inputs.dependency_key,
                patch_manifest.display()
            ),
        }));
    }
    let package = inputs
        .cargo_packages
        .iter()
        .find(|package| package.name == package_name && manifest_paths_same(&package.manifest_path, &patch_manifest))
        .ok_or_else(|| {
            native_registry_blocker(NativeRegistryBlockerInputs {
                package_id: None,
                class: "missing-patch-source-cargo-package",
                message: &format!("patch `{}` has no matching Cargo metadata package", inputs.dependency_key),
            })
        })?;
    if source_kind(package.source.as_deref()) != SourceKind::Path {
        return Err(native_registry_blocker(NativeRegistryBlockerInputs {
            package_id: Some(package.id.clone()),
            class: "unsupported-patch-source-cargo-kind",
            message: "patched package must resolve to a local path package in Cargo metadata",
        }));
    }
    let source_digest = path_source_digest(package).map_err(|blocker| {
        native_registry_blocker(NativeRegistryBlockerInputs {
            package_id: Some(package.id.clone()),
            class: &blocker.class,
            message: &blocker.message,
        })
    })?;
    Ok(NativeRegistrySourceSummary {
        package_id: package.id.clone(),
        name: package.name.clone(),
        version: package.version.clone(),
        source: format!("patch+{}", inputs.registry),
        source_class: "patch-path".to_string(),
        checksum: format!("patch-path:{}", source_digest.value),
        vendor_root: normalize_path_string(&inputs.root.join(path)),
        manifest_path: normalize_path_string(&patch_manifest),
        source_digest,
        lockfile_identity: LockPackageIdentity {
            name: package.name.clone(),
            version: package.version.clone(),
            source: None,
            checksum: None,
        },
    })
}

pub(super) fn append_native_patch_sources(
    root: &Path,
    cargo_packages: &[CargoPackage],
    sources: &mut Vec<NativeRegistrySourceSummary>,
    blockers: &mut Vec<NativeRegistrySourceBlocker>,
) {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let manifest_path = root.join("Cargo.toml");
    let manifest = match read_native_manifest(&manifest_path) {
        Ok(manifest) => manifest,
        Err(message) => {
            blockers.push(native_registry_blocker(NativeRegistryBlockerInputs {
                package_id: None,
                class: "unreadable-patch-source-manifest",
                message: &message,
            }));
            return;
        }
    };
    if manifest.patch.is_empty() {
        return;
    }
    for (registry, patches) in &manifest.patch {
        if registry != "crates-io" {
            blockers.push(native_registry_blocker(NativeRegistryBlockerInputs {
                package_id: None,
                class: "unsupported-patch-source-registry",
                message: &format!("patch registry `{registry}` is outside the bounded crates-io patch fragment"),
            }));
            continue;
        }
        for (dependency_key, value) in patches {
            match native_patch_source(NativePatchSourceInputs {
                root,
                registry,
                dependency_key,
                value,
                cargo_packages,
            }) {
                Ok(source) => sources.push(source),
                Err(blocker) => blockers.push(blocker),
            }
        }
    }
}

pub(super) fn declared_vendor_roots(root: &Path, blockers: &mut Vec<NativeRegistrySourceBlocker>) -> Vec<PathBuf> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut roots = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    for config_path in [root.join(".cargo/config.toml"), root.join(".cargo/config")] {
        if !config_path.is_file() {
            continue;
        }
        let config_text = match fs::read_to_string(&config_path) {
            Ok(text) => text,
            Err(err) => {
                blockers.push(native_registry_blocker(NativeRegistryBlockerInputs {
                    package_id: None,
                    class: "unreadable-cargo-source-config",
                    message: &format!("reading declared Cargo source config {}: {err}", config_path.display()),
                }));
                continue;
            }
        };
        let config: CargoConfigToml = match toml::from_str(&config_text) {
            Ok(config) => config,
            Err(err) => {
                blockers.push(native_registry_blocker(NativeRegistryBlockerInputs {
                    package_id: None,
                    class: "invalid-cargo-source-config",
                    message: &format!("parsing declared Cargo source config {}: {err}", config_path.display()),
                }));
                continue;
            }
        };
        for source in config.source.values() {
            let declared_directory = source.directory.as_deref().or_else(|| {
                source
                    .replace_with
                    .as_ref()
                    .and_then(|replace_with| config.source.get(replace_with))
                    .and_then(|replacement| replacement.directory.as_deref())
            });
            let Some(directory) = declared_directory else {
                continue;
            };
            let path = Path::new(directory);
            let vendor_root = if path.is_absolute() {
                path.to_path_buf()
            } else {
                root.join(path)
            };
            roots.push(fs::canonicalize(&vendor_root).unwrap_or(vendor_root));
        }
    }
    let conventional_vendor_deps = root.join("vendor-deps");
    if conventional_vendor_deps.is_dir() {
        roots.push(fs::canonicalize(&conventional_vendor_deps).unwrap_or(conventional_vendor_deps));
    }
    roots.sort();
    roots.dedup();
    roots
}

pub(super) fn bind_declared_vendor_source(
    _root: &Path,
    package: &CargoPackage,
    checksum: &str,
    vendor_roots: &[PathBuf],
) -> Result<(PathBuf, PathBuf, SourceDigest), NativeRegistrySourceBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    if vendor_roots.is_empty() {
        return Err(native_registry_blocker(NativeRegistryBlockerInputs {
            package_id: Some(package.id.clone()),
            class: "missing-declared-vendor-root",
            message: "registry package requires a declared local vendor/source root; ambient Cargo caches are not accepted",
        }));
    }
    let manifest_path = PathBuf::from(&package.manifest_path);
    let manifest_parent = manifest_path.parent();
    for vendor_root in vendor_roots {
        let candidate_roots = [
            vendor_root.join(format!("{}-{}", package.name, package.version)),
            vendor_root.join(&package.name),
        ];
        for package_root in candidate_roots {
            let candidate_manifest = package_root.join("Cargo.toml");
            let manifest_candidate = if candidate_manifest.is_file() {
                Some(candidate_manifest)
            } else if manifest_parent.is_some_and(|parent| parent.starts_with(vendor_root)) && manifest_path.is_file() {
                Some(manifest_path.clone())
            } else {
                None
            };
            let Some(manifest_candidate) = manifest_candidate else {
                continue;
            };
            let source_root = manifest_candidate.parent().ok_or_else(|| {
                native_registry_blocker(NativeRegistryBlockerInputs {
                    package_id: Some(package.id.clone()),
                    class: "invalid-vendor-source-root",
                    message: "declared vendor manifest path has no parent directory",
                })
            })?;
            validate_vendor_checksum(package, source_root, checksum)?;
            let digest = hash_path_source_tree(source_root).map_err(|message| {
                native_registry_blocker(NativeRegistryBlockerInputs {
                    package_id: Some(package.id.clone()),
                    class: "vendor-source-unreadable",
                    message: &message,
                })
            })?;
            return Ok((vendor_root.clone(), manifest_candidate, SourceDigest {
                algorithm: PATH_SOURCE_DIGEST_ALGORITHM.to_string(),
                value: digest,
            }));
        }
    }
    Err(native_registry_blocker(NativeRegistryBlockerInputs {
        package_id: Some(package.id.clone()),
        class: "missing-vendor-source-root",
        message: "declared vendor/source roots do not contain the registry package source tree",
    }))
}

#[derive(Debug, Deserialize)]
pub(super) struct CargoVendorChecksumManifest {
    pub(super) package: Option<String>,
    #[serde(default = "serde_default_empty_btree_map")]
    pub(super) files: BTreeMap<String, String>,
}

pub(super) fn validate_vendor_checksum(
    package: &CargoPackage,
    source_root: &Path,
    expected_checksum: &str,
) -> Result<(), NativeRegistrySourceBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let checksum_path = source_root.join(CARGO_VENDOR_CHECKSUM_FILE_NAME);
    let text = fs::read_to_string(&checksum_path).map_err(|err| {
        native_registry_blocker(NativeRegistryBlockerInputs {
            package_id: Some(package.id.clone()),
            class: "missing-vendor-checksum-manifest",
            message: &format!("reading vendor checksum manifest {}: {err}", checksum_path.display()),
        })
    })?;
    let manifest: CargoVendorChecksumManifest = serde_json::from_str(&text).map_err(|err| {
        native_registry_blocker(NativeRegistryBlockerInputs {
            package_id: Some(package.id.clone()),
            class: "invalid-vendor-checksum-manifest",
            message: &format!("parsing vendor checksum manifest {}: {err}", checksum_path.display()),
        })
    })?;
    let actual = manifest.package.as_deref().ok_or_else(|| {
        native_registry_blocker(NativeRegistryBlockerInputs {
            package_id: Some(package.id.clone()),
            class: "missing-vendor-package-checksum",
            message: "vendor checksum manifest lacks package checksum material",
        })
    })?;
    if actual != expected_checksum {
        return Err(native_registry_checksum_evidence_blocker(NativeRegistryChecksumBlockerInputs {
            package_id: Some(package.id.clone()),
            class: "vendor-checksum-mismatch",
            message: "vendor package checksum does not match Cargo.lock checksum material",
            checksum_manifest_path: &checksum_path,
            digest_algorithm: CARGO_VENDOR_PACKAGE_DIGEST_ALGORITHM,
            digest_subject: "package",
            expected_digest: Some(expected_checksum),
            actual_digest: Some(actual),
        }));
    }
    validate_vendor_checksum_files(package, source_root, &checksum_path, &manifest.files)
}

pub(super) fn validate_vendor_checksum_files(
    package: &CargoPackage,
    source_root: &Path,
    checksum_path: &Path,
    files: &BTreeMap<String, String>,
) -> Result<(), NativeRegistrySourceBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    if files.is_empty() {
        return Err(native_registry_checksum_evidence_blocker(NativeRegistryChecksumBlockerInputs {
            package_id: Some(package.id.clone()),
            class: "missing-vendor-file-checksums",
            message: "vendor checksum manifest lacks file checksum material",
            checksum_manifest_path: checksum_path,
            digest_algorithm: CARGO_VENDOR_FILE_DIGEST_ALGORITHM,
            digest_subject: "files",
            expected_digest: None,
            actual_digest: None,
        }));
    }
    for (relative_path, expected_digest) in files {
        validate_vendor_checksum_file(VendorChecksumFileInputs {
            package,
            source_root,
            checksum_path,
            relative_path,
            expected_digest,
        })?;
    }
    validate_vendor_checksum_no_extra_files(package, source_root, checksum_path, files)
}

pub(super) struct VendorChecksumFileInputs<'a> {
    pub(super) package: &'a CargoPackage,
    pub(super) source_root: &'a Path,
    pub(super) checksum_path: &'a Path,
    pub(super) relative_path: &'a str,
    pub(super) expected_digest: &'a str,
}

pub(super) fn validate_vendor_checksum_file(
    inputs: VendorChecksumFileInputs<'_>,
) -> Result<(), NativeRegistrySourceBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let VendorChecksumFileInputs {
        package,
        source_root,
        checksum_path,
        relative_path,
        expected_digest,
    } = inputs;
    if !is_lowercase_sha256_hex(expected_digest) {
        return Err(native_registry_checksum_evidence_blocker(NativeRegistryChecksumBlockerInputs {
            package_id: Some(package.id.clone()),
            class: "invalid-vendor-file-checksum",
            message: "vendor file checksum is not lowercase SHA-256 hex",
            checksum_manifest_path: checksum_path,
            digest_algorithm: CARGO_VENDOR_FILE_DIGEST_ALGORITHM,
            digest_subject: relative_path,
            expected_digest: Some(expected_digest),
            actual_digest: None,
        }));
    }
    let file_path = vendor_checksum_entry_path(VendorChecksumFileInputs {
        package,
        source_root,
        checksum_path,
        relative_path,
        expected_digest,
    })?;
    if !file_path.is_file() {
        return Err(native_registry_checksum_evidence_blocker(NativeRegistryChecksumBlockerInputs {
            package_id: Some(package.id.clone()),
            class: "missing-vendor-file-material",
            message: "vendor checksum manifest names a file that is not present",
            checksum_manifest_path: checksum_path,
            digest_algorithm: CARGO_VENDOR_FILE_DIGEST_ALGORITHM,
            digest_subject: relative_path,
            expected_digest: Some(expected_digest),
            actual_digest: None,
        }));
    }
    let actual_digest = cargo_sha256_file_hex(&file_path).map_err(|message| {
        native_registry_blocker(NativeRegistryBlockerInputs {
            package_id: Some(package.id.clone()),
            class: "vendor-file-unreadable",
            message: &message,
        })
    })?;
    if actual_digest != expected_digest {
        return Err(native_registry_checksum_evidence_blocker(NativeRegistryChecksumBlockerInputs {
            package_id: Some(package.id.clone()),
            class: "vendor-file-checksum-mismatch",
            message: "vendor file checksum does not match Cargo checksum metadata",
            checksum_manifest_path: checksum_path,
            digest_algorithm: CARGO_VENDOR_FILE_DIGEST_ALGORITHM,
            digest_subject: relative_path,
            expected_digest: Some(expected_digest),
            actual_digest: Some(&actual_digest),
        }));
    }
    Ok(())
}

pub(super) fn validate_vendor_checksum_no_extra_files(
    package: &CargoPackage,
    source_root: &Path,
    checksum_path: &Path,
    files: &BTreeMap<String, String>,
) -> Result<(), NativeRegistrySourceBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut actual_files = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    collect_source_files(source_root, &mut actual_files).map_err(|message| {
        native_registry_blocker(NativeRegistryBlockerInputs {
            package_id: Some(package.id.clone()),
            class: "vendor-source-unreadable",
            message: &message,
        })
    })?;
    for file in actual_files {
        let relative = file.strip_prefix(source_root).map_err(|err| {
            native_registry_blocker(NativeRegistryBlockerInputs {
                package_id: Some(package.id.clone()),
                class: "vendor-source-unreadable",
                message: &format!("normalizing vendor source file {}: {err}", file.display()),
            })
        })?;
        let relative_text = normalize_path_string(relative);
        if relative_text == CARGO_VENDOR_CHECKSUM_FILE_NAME || files.contains_key(&relative_text) {
            continue;
        }
        let actual_digest = cargo_sha256_file_hex(&file).ok();
        return Err(native_registry_checksum_evidence_blocker(NativeRegistryChecksumBlockerInputs {
            package_id: Some(package.id.clone()),
            class: "vendor-file-not-in-checksum-manifest",
            message: "vendor source contains a file not recorded in Cargo checksum metadata",
            checksum_manifest_path: checksum_path,
            digest_algorithm: CARGO_VENDOR_FILE_DIGEST_ALGORITHM,
            digest_subject: &relative_text,
            expected_digest: None,
            actual_digest: actual_digest.as_deref(),
        }));
    }
    Ok(())
}

pub(super) fn vendor_checksum_entry_path(
    inputs: VendorChecksumFileInputs<'_>,
) -> Result<PathBuf, NativeRegistrySourceBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let VendorChecksumFileInputs {
        package,
        source_root,
        checksum_path,
        relative_path,
        expected_digest,
    } = inputs;
    let relative = Path::new(relative_path);
    if !vendor_checksum_relative_path_is_safe(relative) {
        return Err(native_registry_checksum_evidence_blocker(NativeRegistryChecksumBlockerInputs {
            package_id: Some(package.id.clone()),
            class: "invalid-vendor-file-checksum-path",
            message: "vendor checksum manifest contains an unsafe relative file path",
            checksum_manifest_path: checksum_path,
            digest_algorithm: CARGO_VENDOR_FILE_DIGEST_ALGORITHM,
            digest_subject: relative_path,
            expected_digest: Some(expected_digest),
            actual_digest: None,
        }));
    }
    Ok(source_root.join(relative))
}

pub(super) fn vendor_checksum_relative_path_is_safe(relative: &Path) -> bool {
    let mut has_component = false;
    for component in relative.components() {
        match component {
            std::path::Component::Normal(_) => has_component = true,
            _ => return false,
        }
    }
    has_component
}

pub(super) fn cargo_sha256_file_hex(path: &Path) -> Result<String, String> {
    const { assert!(CARGO_VENDOR_CHECKSUM_READ_BUFFER_BYTES > 0) };
    const { assert!(MAX_VENDOR_SOURCE_FILE_BYTES >= CARGO_VENDOR_CHECKSUM_READ_BUFFER_BYTES) };
    let mut file =
        fs::File::open(path).map_err(|err| format!("opening vendor source file {}: {err}", path.display()))?;
    let mut hasher = <sha2::Sha256 as sha2::Digest>::new();
    let mut buffer = [0_u8; CARGO_VENDOR_CHECKSUM_READ_BUFFER_BYTES];
    let read_iterations = MAX_VENDOR_SOURCE_FILE_BYTES.div_ceil(CARGO_VENDOR_CHECKSUM_READ_BUFFER_BYTES);
    let mut read_bytes_total = 0usize;
    let mut has_reached_eof = false;
    for _ in 0..read_iterations {
        let read_bytes = file
            .read(&mut buffer)
            .map_err(|err| format!("reading vendor source file {}: {err}", path.display()))?;
        if read_bytes == 0 {
            has_reached_eof = true;
            break;
        }
        read_bytes_total = read_bytes_total
            .checked_add(read_bytes)
            .ok_or_else(|| format!("vendor source file size overflowed: {}", path.display()))?;
        <sha2::Sha256 as sha2::Digest>::update(&mut hasher, &buffer[..read_bytes]);
    }
    if !has_reached_eof {
        return Err(format!("vendor source file exceeds {MAX_VENDOR_SOURCE_FILE_BYTES} bytes: {}", path.display()));
    }
    debug_assert!(read_bytes_total <= MAX_VENDOR_SOURCE_FILE_BYTES);
    let digest = <sha2::Sha256 as sha2::Digest>::finalize(hasher);
    Ok(data_encoding::HEXLOWER.encode(&digest))
}

pub(super) fn is_lowercase_sha256_hex(value: &str) -> bool {
    value.len() == CARGO_SHA256_HEX_CHARS
        && value.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

pub(super) fn summarize_native_git_source_planning(
    cargo_packages: &[CargoPackage],
    lock_packages: &[LockPackage],
    lockfile: &LockfileIdentity,
    source_closure: &SourceClosureSummary,
) -> Result<NativeGitSourcePlanningSummary, RunError> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let mut sources = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    let mut blockers = Vec::with_capacity(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS);
    for package in cargo_packages.iter().filter(|package| source_kind(package.source.as_deref()) == SourceKind::Git) {
        match bind_captured_git_source(package, lock_packages, source_closure) {
            Ok(source) => sources.push(source),
            Err(blocker) => blockers.push(blocker),
        }
    }
    sources.sort();
    blockers.sort();
    blockers.dedup();
    let comparison_status = if blockers.is_empty() { "matched" } else { "blocked" }.to_string();
    let digest_blake3 = native_git_source_digest(NativeGitSourceDigestInputs {
        sources: &sources,
        blockers: &blockers,
        comparison_status: &comparison_status,
        lockfile_digest_blake3: &lockfile.blake3,
        source_closure_digest_blake3: &source_closure.digest_blake3,
    })?;
    Ok(NativeGitSourcePlanningSummary {
        ready: blockers.is_empty(),
        comparison_status,
        lockfile_digest_blake3: lockfile.blake3.clone(),
        source_closure_digest_blake3: source_closure.digest_blake3.clone(),
        digest_blake3,
        sources,
        blockers,
        non_claims: vec![
            "captured-source-closure-only".to_string(),
            "source-material-provider-agnostic".to_string(),
            "content-addressed-source-by-blake3".to_string(),
            "no-network-fetch".to_string(),
            "no-version-solving".to_string(),
            "no-ambient-cargo-git-scan".to_string(),
            "not-general-cargo-git-compatibility".to_string(),
        ],
    })
}

pub(super) struct CapturedGitSourceInputs<'a> {
    pub(super) package: &'a CargoPackage,
    pub(super) source_closure: &'a SourceClosureSummary,
    pub(super) source: &'a str,
    pub(super) resolved_revision: &'a str,
}

pub(super) struct CapturedGitSourceMaterial {
    pub(super) source_root: String,
    pub(super) manifest_path: String,
    pub(super) source_digest: SourceDigest,
}

pub(super) fn captured_git_source_material(
    inputs: CapturedGitSourceInputs<'_>,
) -> Result<CapturedGitSourceMaterial, NativeGitSourceBlocker> {
    debug_assert!(!inputs.source.is_empty());
    debug_assert!(!inputs.resolved_revision.is_empty());
    let matching_sources = inputs
        .source_closure
        .sources
        .iter()
        .filter(|source| source.package_id == inputs.package.id && source.kind == SourceKind::Git)
        .collect::<Vec<_>>();
    if matching_sources.len() != UNIQUE_CANDIDATE_COUNT {
        return Err(native_git_blocker(NativeGitBlockerInputs {
            package_id: Some(inputs.package.id.clone()),
            class: "ambiguous-git-source-closure-material",
            message: "git package requires exactly one captured source-closure record",
        }));
    }
    let closure_source = matching_sources[0];
    let has_identity_mismatch = closure_source.source.as_deref() != Some(inputs.source)
        || closure_source.resolved_revision.as_deref() != Some(inputs.resolved_revision);
    if has_identity_mismatch {
        return Err(native_git_blocker(NativeGitBlockerInputs {
            package_id: Some(inputs.package.id.clone()),
            class: "source-closure-git-identity-mismatch",
            message: "captured source-closure git identity differs from Cargo.lock identity",
        }));
    }
    let manifest_path = PathBuf::from(&closure_source.manifest_path);
    if !manifest_path.is_file() {
        return Err(native_git_blocker(NativeGitBlockerInputs {
            package_id: Some(inputs.package.id.clone()),
            class: "missing-git-source-manifest",
            message: &format!("captured git source manifest {} is not readable", manifest_path.display()),
        }));
    }
    let source_root = manifest_path.parent().ok_or_else(|| {
        native_git_blocker(NativeGitBlockerInputs {
            package_id: Some(inputs.package.id.clone()),
            class: "invalid-git-source-root",
            message: "captured git source manifest has no parent directory",
        })
    })?;
    let source_digest = hash_path_source_tree(source_root)
        .map(|value| SourceDigest {
            algorithm: PATH_SOURCE_DIGEST_ALGORITHM.to_string(),
            value,
        })
        .map_err(|message| {
            native_git_blocker(NativeGitBlockerInputs {
                package_id: Some(inputs.package.id.clone()),
                class: "git-source-unreadable",
                message: &message,
            })
        })?;
    Ok(CapturedGitSourceMaterial {
        source_root: normalize_path_string(source_root),
        manifest_path: normalize_path_string(&manifest_path),
        source_digest,
    })
}

pub(super) fn bind_captured_git_source(
    package: &CargoPackage,
    lock_packages: &[LockPackage],
    source_closure: &SourceClosureSummary,
) -> Result<NativeGitSourceSummary, NativeGitSourceBlocker> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let package_id = package.id.clone();
    let lock_identity = find_lock_package(package, lock_packages)
        .map(|lock_package| LockPackageIdentity {
            name: lock_package.name.clone(),
            version: lock_package.version.clone(),
            source: lock_package.source.clone(),
            checksum: lock_package.checksum.clone(),
        })
        .ok_or_else(|| {
            native_git_blocker(NativeGitBlockerInputs {
                package_id: Some(package_id.clone()),
                class: "missing-lockfile-git-identity",
                message: "git package has no matching Cargo.lock package identity",
            })
        })?;
    let source = lock_identity.source.clone().or_else(|| package.source.clone()).ok_or_else(|| {
        native_git_blocker(NativeGitBlockerInputs {
            package_id: Some(package_id.clone()),
            class: "missing-git-source",
            message: "git package lacks lockfile source material",
        })
    })?;
    if !source.starts_with(CARGO_GIT_SOURCE_PREFIX) {
        return Err(native_git_blocker(NativeGitBlockerInputs {
            package_id: Some(package_id),
            class: "unsupported-git-source-kind",
            message: "native git source planning supports only git+ lockfile sources",
        }));
    }
    let resolved_revision = source_revision(&source).ok_or_else(|| {
        native_git_blocker(NativeGitBlockerInputs {
            package_id: Some(package_id.clone()),
            class: "missing-git-revision",
            message: "git package lacks a resolved revision",
        })
    })?;
    if lock_identity.name != package.name
        || lock_identity.version != package.version
        || Some(source.clone()) != package.source
    {
        return Err(native_git_blocker(NativeGitBlockerInputs {
            package_id: Some(package_id),
            class: "cargo-oracle-git-identity-mismatch",
            message: "Cargo oracle git package identity differs from Cargo.lock identity",
        }));
    }
    let material = captured_git_source_material(CapturedGitSourceInputs {
        package,
        source_closure,
        source: &source,
        resolved_revision: &resolved_revision,
    })?;
    Ok(NativeGitSourceSummary {
        package_id: package.id.clone(),
        name: package.name.clone(),
        version: package.version.clone(),
        source,
        source_class: "git".to_string(),
        resolved_revision,
        source_root: material.source_root,
        manifest_path: material.manifest_path,
        source_digest: material.source_digest,
        lockfile_identity: lock_identity,
    })
}

pub(super) struct NativeGitSourceDigestInputs<'a> {
    pub(super) sources: &'a [NativeGitSourceSummary],
    pub(super) blockers: &'a [NativeGitSourceBlocker],
    pub(super) comparison_status: &'a str,
    pub(super) lockfile_digest_blake3: &'a str,
    pub(super) source_closure_digest_blake3: &'a str,
}

pub(super) fn native_git_source_digest(inputs: NativeGitSourceDigestInputs<'_>) -> Result<String, RunError> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let NativeGitSourceDigestInputs {
        sources,
        blockers,
        comparison_status,
        lockfile_digest_blake3,
        source_closure_digest_blake3,
    } = inputs;
    #[derive(Serialize)]
    struct Hashable<'a> {
        comparison_status: &'a str,
        lockfile_digest_blake3: &'a str,
        source_closure_digest_blake3: &'a str,
        sources: &'a [NativeGitSourceSummary],
        blockers: &'a [NativeGitSourceBlocker],
    }
    let canonical = serde_json::to_vec(&Hashable {
        comparison_status,
        lockfile_digest_blake3,
        source_closure_digest_blake3,
        sources,
        blockers,
    })
    .map_err(|err| RunError::Internal(format!("canonicalizing native git source planning fragment: {err}")))?;
    Ok(blake3::hash(&canonical).to_hex().to_string())
}

pub(super) struct NativeRegistrySourceDigestInputs<'a> {
    pub(super) sources: &'a [NativeRegistrySourceSummary],
    pub(super) blockers: &'a [NativeRegistrySourceBlocker],
    pub(super) comparison_status: &'a str,
    pub(super) lockfile_digest_blake3: &'a str,
}

pub(super) fn native_registry_source_digest(inputs: NativeRegistrySourceDigestInputs<'_>) -> Result<String, RunError> {
    const { assert!(INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS > 0) };
    const { assert!(MAX_SOURCE_TREE_ENTRIES >= INITIAL_PLAN_COLLECTION_CAPACITY_ITEMS) };
    let NativeRegistrySourceDigestInputs {
        sources,
        blockers,
        comparison_status,
        lockfile_digest_blake3,
    } = inputs;
    #[derive(Serialize)]
    struct Hashable<'a> {
        comparison_status: &'a str,
        lockfile_digest_blake3: &'a str,
        sources: &'a [NativeRegistrySourceSummary],
        blockers: &'a [NativeRegistrySourceBlocker],
    }
    let canonical = serde_json::to_vec(&Hashable {
        comparison_status,
        lockfile_digest_blake3,
        sources,
        blockers,
    })
    .map_err(|err| RunError::Internal(format!("canonicalizing native registry source planning fragment: {err}")))?;
    Ok(blake3::hash(&canonical).to_hex().to_string())
}

pub(super) struct NativeRegistryBlockerInputs<'a> {
    pub(super) package_id: Option<String>,
    pub(super) class: &'a str,
    pub(super) message: &'a str,
}

pub(super) fn native_registry_blocker(inputs: NativeRegistryBlockerInputs<'_>) -> NativeRegistrySourceBlocker {
    NativeRegistrySourceBlocker {
        package_id: inputs.package_id,
        class: inputs.class.to_string(),
        message: inputs.message.to_string(),
        planning_path: None,
        checksum_manifest_path: None,
        digest_algorithm: None,
        digest_subject: None,
        expected_digest: None,
        actual_digest: None,
    }
}

pub(super) struct NativeRegistryChecksumBlockerInputs<'a> {
    pub(super) package_id: Option<String>,
    pub(super) class: &'a str,
    pub(super) message: &'a str,
    pub(super) checksum_manifest_path: &'a Path,
    pub(super) digest_algorithm: &'a str,
    pub(super) digest_subject: &'a str,
    pub(super) expected_digest: Option<&'a str>,
    pub(super) actual_digest: Option<&'a str>,
}

pub(super) fn native_registry_checksum_evidence_blocker(
    inputs: NativeRegistryChecksumBlockerInputs<'_>,
) -> NativeRegistrySourceBlocker {
    let mut blocker = native_registry_blocker(NativeRegistryBlockerInputs {
        package_id: inputs.package_id,
        class: inputs.class,
        message: inputs.message,
    });
    blocker.planning_path = Some(VENDOR_CHECKSUM_PLANNING_PATH.to_string());
    blocker.checksum_manifest_path = Some(normalize_path_string(inputs.checksum_manifest_path));
    blocker.digest_algorithm = Some(inputs.digest_algorithm.to_string());
    blocker.digest_subject = Some(inputs.digest_subject.to_string());
    blocker.expected_digest = inputs.expected_digest.map(ToOwned::to_owned);
    blocker.actual_digest = inputs.actual_digest.map(ToOwned::to_owned);
    blocker
}

pub(super) struct NativeGitBlockerInputs<'a> {
    pub(super) package_id: Option<String>,
    pub(super) class: &'a str,
    pub(super) message: &'a str,
}

pub(super) fn native_git_blocker(inputs: NativeGitBlockerInputs<'_>) -> NativeGitSourceBlocker {
    NativeGitSourceBlocker {
        package_id: inputs.package_id,
        class: inputs.class.to_string(),
        message: inputs.message.to_string(),
    }
}
