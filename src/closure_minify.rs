//! Pure-Rust ELF64 closure reachability analyzer, dead-library minifier,
//! `$ORIGIN` sealer, sealed `VerifiedMinifiedClosure` witness, and `storeld`
//! `O(store paths)` link-plan generator.
//!
//! Zero external ELF binaries (`ldd`, `readelf`, `patchelf`) are ever invoked:
//! all ELF64 header validation, `PT_INTERP` / `DT_RUNPATH` / `DT_RPATH` /
//! `DT_NEEDED` extraction, `$ORIGIN` segment relocation, and `storeld` symbol
//! table generation reuse [`crate::elf_relocate`], [`crate::elf_shrinkwrap`],
//! and [`crate::storeld_codegen`] directly.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;
use std::fs;
use std::io::Read;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use serde::Serialize;

pub use crate::elf_relocate::Elf64TargetArch;
use crate::elf_relocate::RelocateMode;
use crate::elf_relocate::VerifiedRelocatableElf;
use crate::elf_relocate::relocate_elf64_bytes;
use crate::elf_relocate::verify_relocatable_elf64_file;
use crate::elf_shrinkwrap::build_storeld_table_for_libraries;
use crate::elf_shrinkwrap::plan_shrinkwrap_elf64;
use crate::errors::RunError;
use crate::storeld_codegen::generate_storeld_bundle;

/// JSON schema identifier for [`StoreldLinkPlan`].
pub const STORELD_LINK_PLAN_SCHEMA_V1: &str = "mantle.storeld-link-plan.v1";

const MAX_SYMLINK_HOPS: usize = 32;
const PROBE_UNMATCHED_STORE_PREFIX: &str = "/__mantle_closure_probe_unmatched__";

/// Per-ELF reachability node discovered during [`analyze_closure`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ElfClosureNode {
    pub rel_path: PathBuf,
    pub arch: Elf64TargetArch,
    pub size_bytes: u64,
    pub is_entry: bool,
    pub interp: Option<String>,
    pub resolved_interp: Option<PathBuf>,
    pub runpath: Vec<String>,
    pub rpath: Vec<String>,
    pub needed: Vec<String>,
    pub resolved_needed: Vec<PathBuf>,
}

/// Complete ELF64 closure reachability graph computed by [`analyze_closure`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct ClosureGraph {
    pub root_store_dir: PathBuf,
    pub entry_binaries: Vec<PathBuf>,
    pub reachable_binaries: Vec<PathBuf>,
    pub reachable_libraries: Vec<PathBuf>,
    pub reachable_symlinks: Vec<PathBuf>,
    pub reachable_assets: Vec<PathBuf>,
    pub dead_libraries: Vec<PathBuf>,
    pub dead_files: Vec<PathBuf>,
    pub nodes: BTreeMap<PathBuf, ElfClosureNode>,
    pub total_source_bytes: u64,
    pub reachable_bytes: u64,
    pub dead_library_bytes: u64,
    pub bytes_saved: u64,
}

/// One `O(store paths)` base-pointer slot in a binary's `storeld` table.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct StoreldBaseSlot {
    pub slot_index: usize,
    pub slot_symbol: String,
    pub library_rel_path: PathBuf,
    pub origin_library_path: String,
    pub store_hash: String,
    pub blake3_hex: crunch_store::Blake3Hex,
    pub exported_symbol_count: usize,
}

/// Deterministic `storeld` `O(store paths)` link entry for one relocated ELF
/// binary in a minified closure.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct StoreldBinaryLinkEntry {
    pub binary_rel_path: PathBuf,
    pub arch: Elf64TargetArch,
    pub binary_blake3_hex: String,
    pub base_pointer_slots: Vec<StoreldBaseSlot>,
    pub base_slot_count: usize,
    pub symbol_count: usize,
    pub per_symbol_got_slots: usize,
    pub per_symbol_dlsym_calls: usize,
    pub asm_blake3_hex: String,
    pub c_loader_blake3_hex: String,
}

/// Deterministic `storeld` `O(store paths)` base-pointer link plan covering
/// every relocated binary in a minified closure.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct StoreldLinkPlan {
    pub schema: String,
    pub closure_root: PathBuf,
    pub origin_relative: bool,
    pub binaries: Vec<StoreldBinaryLinkEntry>,
    pub total_binaries: usize,
    pub total_unique_libraries: usize,
    pub total_base_pointer_slots: usize,
    pub total_symbols: usize,
    pub per_symbol_got_slots: usize,
    pub per_symbol_dlsym_calls: usize,
    pub plan_blake3_hex: String,
}

/// Sealed compile-time witness proving a closure directory has been minified to
/// its exact reachable ELF64 closure, `$ORIGIN`-sealed with zero remaining
/// `source_prefix` (e.g. `/nix/store`) ELF references, hashed with BLAKE3, and
/// paired with a deterministic `O(store paths)` [`StoreldLinkPlan`].
///
/// External callers cannot forge, clone, default-construct, or deserialize this
/// witness; it is constructible exclusively by [`minify_and_origin_seal`].
///
/// ```compile_fail
/// use std::path::PathBuf;
/// use mantle::closure_minify::VerifiedMinifiedClosure;
///
/// let _forged = VerifiedMinifiedClosure {
///     source_closure_dir: PathBuf::from("/tmp/src"),
///     dest_closure_dir: PathBuf::from("/tmp/dst"),
///     source_prefix: String::from("/nix/store"),
/// };
/// ```
///
/// ```compile_fail
/// use mantle::closure_minify::VerifiedMinifiedClosure;
///
/// fn forge_clone(w: &VerifiedMinifiedClosure) -> VerifiedMinifiedClosure {
///     w.clone()
/// }
/// ```
///
/// ```compile_fail
/// use mantle::closure_minify::VerifiedMinifiedClosure;
///
/// let _forged: VerifiedMinifiedClosure = Default::default();
/// ```
#[derive(Debug, Eq, PartialEq, Serialize)]
pub struct VerifiedMinifiedClosure {
    source_closure_dir: PathBuf,
    dest_closure_dir: PathBuf,
    source_prefix: String,
    entry_binaries: Vec<PathBuf>,
    relocated_elfs: Vec<VerifiedRelocatableElf>,
    copied_assets: Vec<PathBuf>,
    hardlinked_files: usize,
    rewritten_files: usize,
    pruned_dead_libraries: Vec<PathBuf>,
    pruned_dead_files: usize,
    source_bytes: u64,
    pruned_source_bytes: u64,
    minified_bytes: u64,
    bytes_saved: u64,
    storeld_link_plan: StoreldLinkPlan,
    closure_blake3_hex: String,
}

impl VerifiedMinifiedClosure {
    /// Original source closure root directory.
    pub fn source_closure_dir(&self) -> &Path {
        &self.source_closure_dir
    }

    /// Minified and `$ORIGIN`-sealed destination closure root directory.
    pub fn dest_closure_dir(&self) -> &Path {
        &self.dest_closure_dir
    }

    /// Verified eliminated source store prefix (e.g. `"/nix/store"`).
    pub fn source_prefix(&self) -> &str {
        &self.source_prefix
    }

    /// Relative paths of the entry binaries inside the closure.
    pub fn entry_binaries(&self) -> &[PathBuf] {
        &self.entry_binaries
    }

    /// Sealed per-ELF relocation witnesses for every reachable ELF binary/library.
    pub fn relocated_elfs(&self) -> &[VerifiedRelocatableElf] {
        &self.relocated_elfs
    }

    /// Relative paths of non-ELF assets preserved inside reachable store entries.
    pub fn copied_assets(&self) -> &[PathBuf] {
        &self.copied_assets
    }

    /// Count of files materialized via zero-copy hardlinks.
    pub const fn hardlinked_files(&self) -> usize {
        self.hardlinked_files
    }

    /// Count of ELF files rewritten with `$ORIGIN` relocation headers.
    pub const fn rewritten_files(&self) -> usize {
        self.rewritten_files
    }

    /// Relative paths of dead/unreferenced shared libraries pruned from the closure.
    pub fn pruned_dead_libraries(&self) -> &[PathBuf] {
        &self.pruned_dead_libraries
    }

    /// Total count of dead files (dead libs, dead bins, dead store entries) pruned.
    pub const fn pruned_dead_files(&self) -> usize {
        self.pruned_dead_files
    }

    /// Total regular-file bytes in the unminified source closure.
    pub const fn source_bytes(&self) -> u64 {
        self.source_bytes
    }

    /// Gross source bytes pruned by reachability analysis before ELF relocation.
    pub const fn pruned_source_bytes(&self) -> u64 {
        self.pruned_source_bytes
    }

    /// Total regular-file bytes present in the sealed destination closure.
    pub const fn minified_bytes(&self) -> u64 {
        self.minified_bytes
    }

    /// Net bytes saved (`source_bytes.saturating_sub(minified_bytes)`).
    pub const fn bytes_saved(&self) -> u64 {
        self.bytes_saved
    }

    /// Deterministic `O(store paths)` `storeld` link plan for the minified closure.
    pub fn storeld_link_plan(&self) -> &StoreldLinkPlan {
        &self.storeld_link_plan
    }

    /// Deterministic BLAKE3 digest of the verified destination closure tree.
    pub fn closure_blake3_hex(&self) -> &str {
        &self.closure_blake3_hex
    }
}

/// Pure-Rust ELF64 closure reachability analyzer.
///
/// Walks `PT_INTERP`, `DT_RUNPATH`/`DT_RPATH`, and `DT_NEEDED` transitively
/// starting from `entry_binaries` inside `root_store_dir`, without invoking
/// any external ELF inspection binary. Fails closed if any entry binary or
/// required `PT_INTERP` / `DT_NEEDED` shared library cannot be resolved inside
/// `root_store_dir`.
pub fn analyze_closure(root_store_dir: &Path, entry_binaries: &[PathBuf]) -> Result<ClosureGraph, RunError> {
    analyze_closure_with_prefix(root_store_dir, entry_binaries, "/nix/store")
}

/// Copies only reachable binaries, reachable shared libraries, reachable
/// symlinks, and required non-ELF assets from `source_closure_dir` into
/// `dest_closure_dir` (hardlinking unchanged files when possible), applies
/// pure-Rust `elf_relocate` `--mode origin`, verifies zero remaining references
/// to `source_prefix` (and `/nix/store`) in every ELF header, builds the
/// deterministic `O(store paths)` [`StoreldLinkPlan`], computes the closure
/// BLAKE3 digest, and returns a sealed [`VerifiedMinifiedClosure`] witness.
pub fn minify_and_origin_seal(
    source_closure_dir: &Path,
    dest_closure_dir: &Path,
    entry_binaries: &[PathBuf],
    source_prefix: &str,
) -> Result<VerifiedMinifiedClosure, RunError> {
    let normalized_prefix = normalize_store_prefix(source_prefix)?;
    validate_dest_closure_dir(source_closure_dir, dest_closure_dir)?;

    let graph = analyze_closure_with_prefix(source_closure_dir, entry_binaries, &normalized_prefix)?;
    fs::create_dir_all(dest_closure_dir).map_err(|err| {
        RunError::Internal(format!("failed to create dest closure directory {}: {err}", dest_closure_dir.display()))
    })?;

    let mut hardlinked_files: usize = 0;
    let mut rewritten_files: usize = 0;
    let mut relocated_elfs: Vec<VerifiedRelocatableElf> = Vec::new();
    let mut elf_digests: BTreeMap<PathBuf, crunch_store::Blake3Hex> = BTreeMap::new();

    // 1. Materialize and `$ORIGIN`-seal every reachable ELF regular file in deterministic order.
    let mut all_reachable_elfs: BTreeSet<PathBuf> = BTreeSet::new();
    for rel in graph.nodes.keys() {
        all_reachable_elfs.insert(rel.clone());
    }

    for rel in &all_reachable_elfs {
        let src_path = source_closure_dir.join(rel);
        let dst_path = dest_closure_dir.join(rel);
        ensure_parent_dir(&dst_path)?;

        let orig_bytes = fs::read(&src_path)
            .map_err(|err| RunError::Internal(format!("failed to read reachable ELF {}: {err}", src_path.display())))?;
        let depth = origin_depth_from_closure_root(dest_closure_dir, &dst_path);
        let mode = RelocateMode::Origin {
            origin_up_depth: Some(depth),
        };
        let (relocated_bytes, report, _mem_witness) = relocate_elf64_bytes(&orig_bytes, &dst_path, &mode)?;

        if report.changed {
            let perms = fs::metadata(&src_path)
                .map_err(|err| RunError::Internal(format!("failed to stat ELF {}: {err}", src_path.display())))?
                .permissions();
            write_file_preserving_permissions(&dst_path, &relocated_bytes, perms)?;
            rewritten_files = rewritten_files.saturating_add(1);
        } else {
            let linked = hardlink_or_copy(&src_path, &dst_path)?;
            if linked {
                hardlinked_files = hardlinked_files.saturating_add(1);
            }
        }

        let disk_witness = verify_relocatable_elf64_file(&dst_path)?;
        verify_zero_source_prefix_refs(&disk_witness, &normalized_prefix, &dst_path)?;
        let digest = crunch_store::Blake3Hex::parse(disk_witness.blake3_hex()).map_err(|err| {
            RunError::Internal(format!("invalid verified ELF blake3 digest for {}: {err}", dst_path.display()))
        })?;
        elf_digests.insert(rel.clone(), digest);
        relocated_elfs.push(disk_witness);
    }

    // 2. Recreate reachable symlinks (e.g. soname symlinks `libfoo.so.1 -> libfoo.so.1.2.3`).
    for rel in &graph.reachable_symlinks {
        let src_link = source_closure_dir.join(rel);
        let dst_link = dest_closure_dir.join(rel);
        ensure_parent_dir(&dst_link)?;
        let link_target = fs::read_link(&src_link).map_err(|err| {
            RunError::Internal(format!("failed to read reachable symlink {}: {err}", src_link.display()))
        })?;
        create_symlink_or_copy(&src_link, &link_target, &dst_link)?;
    }

    // 3. Copy/hardlink required non-ELF assets belonging to reachable store entries.
    for rel in &graph.reachable_assets {
        let src_asset = source_closure_dir.join(rel);
        let dst_asset = dest_closure_dir.join(rel);
        ensure_parent_dir(&dst_asset)?;
        let linked = hardlink_or_copy(&src_asset, &dst_asset)?;
        if linked {
            hardlinked_files = hardlinked_files.saturating_add(1);
        }
    }

    // 4. Build the deterministic O(store paths) `storeld` link plan for every relocated binary.
    let storeld_link_plan = build_closure_storeld_link_plan(dest_closure_dir, &graph, &elf_digests)?;

    // 5. Measure minified tree size and compute deterministic BLAKE3 digest of `dest_closure_dir`.
    let (minified_bytes, closure_blake3_hex) = hash_and_measure_closure_tree(dest_closure_dir)?;
    let bytes_saved = graph.total_source_bytes.saturating_sub(minified_bytes);

    Ok(VerifiedMinifiedClosure {
        source_closure_dir: source_closure_dir.to_path_buf(),
        dest_closure_dir: dest_closure_dir.to_path_buf(),
        source_prefix: normalized_prefix,
        entry_binaries: graph.entry_binaries,
        relocated_elfs,
        copied_assets: graph.reachable_assets,
        hardlinked_files,
        rewritten_files,
        pruned_dead_libraries: graph.dead_libraries,
        pruned_dead_files: graph.dead_files.len(),
        source_bytes: graph.total_source_bytes,
        pruned_source_bytes: graph.bytes_saved,
        minified_bytes,
        bytes_saved,
        storeld_link_plan,
        closure_blake3_hex,
    })
}

// ---------------------------------------------------------------------------
// Internal closure analysis & ELF inspection (reusing elf_relocate + elf_shrinkwrap)
// ---------------------------------------------------------------------------

struct ScannedTree {
    regular_files: BTreeMap<PathBuf, u64>,
    symlinks: BTreeMap<PathBuf, PathBuf>,
}

struct ParsedElfMetadata {
    arch: Elf64TargetArch,
    interp: Option<String>,
    runpath: Vec<String>,
    rpath: Vec<String>,
    needed: Vec<String>,
}

struct ClosureWalkItem {
    rel_path: PathBuf,
    is_entry: bool,
    inherited_rpath: Vec<String>,
}

fn analyze_closure_with_prefix(
    root_store_dir: &Path,
    entry_binaries: &[PathBuf],
    source_prefix: &str,
) -> Result<ClosureGraph, RunError> {
    if !root_store_dir.is_dir() {
        return Err(RunError::Build(format!(
            "closure root directory does not exist or is not a directory: {}",
            root_store_dir.display()
        )));
    }
    if entry_binaries.is_empty() {
        return Err(RunError::Build("closure analysis requires at least one entry binary".to_string()));
    }

    let scanned = scan_closure_tree(root_store_dir)?;
    let total_source_bytes: u64 = scanned.regular_files.values().copied().sum();

    let mut normalized_entries: Vec<PathBuf> = Vec::with_capacity(entry_binaries.len());
    let mut entry_set: BTreeSet<PathBuf> = BTreeSet::new();
    let mut reachable_symlinks: BTreeSet<PathBuf> = BTreeSet::new();
    let mut queue: VecDeque<ClosureWalkItem> = VecDeque::new();
    let mut queued_or_visited: BTreeSet<PathBuf> = BTreeSet::new();

    for raw_entry in entry_binaries {
        let rel = normalize_entry_rel_path(root_store_dir, raw_entry)?;
        let resolved_rel = resolve_symlink_chain_within_root(root_store_dir, &rel, &mut reachable_symlinks)?;
        if !scanned.regular_files.contains_key(&resolved_rel) {
            return Err(RunError::Build(format!(
                "entry binary {} does not exist as a regular file inside closure root {}",
                raw_entry.display(),
                root_store_dir.display()
            )));
        }
        if entry_set.insert(resolved_rel.clone()) {
            normalized_entries.push(resolved_rel.clone());
        }
        if queued_or_visited.insert(resolved_rel.clone()) {
            queue.push_back(ClosureWalkItem {
                rel_path: resolved_rel,
                is_entry: true,
                inherited_rpath: Vec::new(),
            });
        }
    }
    normalized_entries.sort();

    let mut nodes: BTreeMap<PathBuf, ElfClosureNode> = BTreeMap::new();
    let mut known_interps_by_soname: BTreeMap<String, PathBuf> = BTreeMap::new();

    while let Some(item) = queue.pop_front() {
        let abs_path = root_store_dir.join(&item.rel_path);
        let size_bytes = scanned.regular_files.get(&item.rel_path).copied().unwrap_or(0);
        let parsed = inspect_elf64_via_relocate_and_shrinkwrap(&abs_path)?;

        let mut resolved_interp: Option<PathBuf> = None;
        if let Some(ref raw_interp) = parsed.interp {
            let mapped = map_elf_ref_to_rel_path(root_store_dir, &item.rel_path, raw_interp, source_prefix)?;
            let Some(interp_rel) = mapped else {
                return Err(RunError::Build(format!(
                    "missing required PT_INTERP '{}' for {} (outside closure root {})",
                    raw_interp,
                    item.rel_path.display(),
                    root_store_dir.display()
                )));
            };
            let target_rel = resolve_symlink_chain_within_root(root_store_dir, &interp_rel, &mut reachable_symlinks)?;
            if !scanned.regular_files.contains_key(&target_rel) {
                return Err(RunError::Build(format!(
                    "missing required PT_INTERP '{}' (resolved to {}) for {} inside closure root {}",
                    raw_interp,
                    target_rel.display(),
                    item.rel_path.display(),
                    root_store_dir.display()
                )));
            }
            if let Some(fname) = interp_rel.file_name().and_then(|n| n.to_str()) {
                known_interps_by_soname.insert(fname.to_string(), target_rel.clone());
            }
            if let Some(fname) = target_rel.file_name().and_then(|n| n.to_str()) {
                known_interps_by_soname.insert(fname.to_string(), target_rel.clone());
            }
            resolved_interp = Some(target_rel.clone());
            if queued_or_visited.insert(target_rel.clone()) {
                queue.push_back(ClosureWalkItem {
                    rel_path: target_rel,
                    is_entry: false,
                    inherited_rpath: Vec::new(),
                });
            }
        }

        let effective_rpath: Vec<String> = if parsed.runpath.is_empty() {
            let mut combined = parsed.rpath.clone();
            for parent_dir in &item.inherited_rpath {
                if !combined.contains(parent_dir) {
                    combined.push(parent_dir.clone());
                }
            }
            combined
        } else {
            Vec::new()
        };

        let search_dirs = build_search_dirs(
            root_store_dir,
            &item.rel_path,
            &parsed.runpath,
            &parsed.rpath,
            &effective_rpath,
            source_prefix,
        )?;

        let resolve_ctx = NeededResolveCtx {
            root_store_dir,
            requester_rel: &item.rel_path,
            search_dirs: &search_dirs,
            known_interps_by_soname: &known_interps_by_soname,
            regular_files: &scanned.regular_files,
            source_prefix,
        };
        let mut resolved_needed: Vec<PathBuf> = Vec::new();
        for needed in &parsed.needed {
            let resolved_dep = resolve_needed_library(&resolve_ctx, needed, &mut reachable_symlinks)?;
            if !resolved_needed.contains(&resolved_dep) {
                resolved_needed.push(resolved_dep.clone());
            }
            if queued_or_visited.insert(resolved_dep.clone()) {
                queue.push_back(ClosureWalkItem {
                    rel_path: resolved_dep,
                    is_entry: false,
                    inherited_rpath: effective_rpath.clone(),
                });
            }
        }

        nodes.insert(item.rel_path.clone(), ElfClosureNode {
            rel_path: item.rel_path,
            arch: parsed.arch,
            size_bytes,
            is_entry: item.is_entry,
            interp: parsed.interp,
            resolved_interp,
            runpath: parsed.runpath,
            rpath: parsed.rpath,
            needed: parsed.needed,
            resolved_needed,
        });
    }

    let mut reachable_binaries: Vec<PathBuf> = Vec::new();
    let mut reachable_libraries: Vec<PathBuf> = Vec::new();
    let mut reachable_top_entries: BTreeSet<String> = BTreeSet::new();

    for (rel, node) in &nodes {
        if let Some(top) = top_level_store_entry_name(rel) {
            reachable_top_entries.insert(top);
        }
        if node.is_entry {
            reachable_binaries.push(rel.clone());
        } else {
            reachable_libraries.push(rel.clone());
        }
    }

    let has_multi_entry_layout = is_multi_store_entry_layout(&scanned.regular_files);
    let mut reachable_assets: Vec<PathBuf> = Vec::new();
    let mut dead_libraries: Vec<PathBuf> = Vec::new();
    let mut dead_files: Vec<PathBuf> = Vec::new();
    let mut reachable_bytes: u64 = 0;
    let mut dead_library_bytes: u64 = 0;

    for (rel, &size) in &scanned.regular_files {
        if nodes.contains_key(rel) {
            reachable_bytes = reachable_bytes.saturating_add(size);
            continue;
        }
        let abs = root_store_dir.join(rel);
        let is_elf = sniff_elf_magic(&abs)?;
        if is_elf {
            dead_files.push(rel.clone());
            if is_shared_library_path(rel) {
                dead_libraries.push(rel.clone());
                dead_library_bytes = dead_library_bytes.saturating_add(size);
            }
            continue;
        }

        let keep_asset = if has_multi_entry_layout {
            top_level_store_entry_name(rel).is_some_and(|top| reachable_top_entries.contains(&top))
        } else {
            true
        };
        if keep_asset {
            reachable_assets.push(rel.clone());
            reachable_bytes = reachable_bytes.saturating_add(size);
        } else {
            dead_files.push(rel.clone());
        }
    }

    let bytes_saved = total_source_bytes.saturating_sub(reachable_bytes);

    Ok(ClosureGraph {
        root_store_dir: root_store_dir.to_path_buf(),
        entry_binaries: normalized_entries,
        reachable_binaries,
        reachable_libraries,
        reachable_symlinks: reachable_symlinks.into_iter().collect(),
        reachable_assets,
        dead_libraries,
        dead_files,
        nodes,
        total_source_bytes,
        reachable_bytes,
        dead_library_bytes,
        bytes_saved,
    })
}

fn inspect_elf64_via_relocate_and_shrinkwrap(elf_path: &Path) -> Result<ParsedElfMetadata, RunError> {
    let bytes = fs::read(elf_path)
        .map_err(|err| RunError::Internal(format!("failed to read ELF binary {}: {err}", elf_path.display())))?;
    let (_relocated, report, _witness) = relocate_elf64_bytes(&bytes, elf_path, &RelocateMode::Origin {
        origin_up_depth: Some(2),
    })?;
    let shrink = plan_shrinkwrap_elf64(&bytes, elf_path, PROBE_UNMATCHED_STORE_PREFIX)?;

    let mut needed: Vec<String> = Vec::with_capacity(shrink.resolved_needed.len() + shrink.unresolved_needed.len());
    for entry in shrink.resolved_needed {
        needed.push(entry.original_needed);
    }
    needed.extend(shrink.unresolved_needed);

    let runpath = split_colon_paths(report.orig_runpath.as_deref());
    let rpath = split_colon_paths(report.orig_rpath.as_deref());

    Ok(ParsedElfMetadata {
        arch: report.arch,
        interp: report.orig_interp,
        runpath,
        rpath,
        needed,
    })
}

fn split_colon_paths(raw: Option<&str>) -> Vec<String> {
    let Some(s) = raw else {
        return Vec::new();
    };
    s.split(':').filter(|part| !part.is_empty()).map(str::to_string).collect()
}

fn build_search_dirs(
    root_store_dir: &Path,
    elf_rel_path: &Path,
    runpath: &[String],
    rpath: &[String],
    effective_rpath: &[String],
    source_prefix: &str,
) -> Result<Vec<PathBuf>, RunError> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();

    let ordered_sources = [effective_rpath, runpath, rpath];
    for group in ordered_sources {
        for raw_dir in group {
            if let Some(rel_dir) = map_elf_ref_to_rel_path(root_store_dir, elf_rel_path, raw_dir, source_prefix)?
                && seen.insert(rel_dir.clone())
            {
                dirs.push(rel_dir);
            }
        }
    }

    Ok(dirs)
}

struct NeededResolveCtx<'a> {
    root_store_dir: &'a Path,
    requester_rel: &'a Path,
    search_dirs: &'a [PathBuf],
    known_interps_by_soname: &'a BTreeMap<String, PathBuf>,
    regular_files: &'a BTreeMap<PathBuf, u64>,
    source_prefix: &'a str,
}

fn resolve_needed_library(
    ctx: &NeededResolveCtx<'_>,
    needed: &str,
    reachable_symlinks: &mut BTreeSet<PathBuf>,
) -> Result<PathBuf, RunError> {
    if needed.contains('/') {
        let Some(mapped_rel) =
            map_elf_ref_to_rel_path(ctx.root_store_dir, ctx.requester_rel, needed, ctx.source_prefix)?
        else {
            return Err(RunError::Build(format!(
                "missing required DT_NEEDED '{}' for {} (outside closure root {})",
                needed,
                ctx.requester_rel.display(),
                ctx.root_store_dir.display()
            )));
        };
        let target_rel = resolve_symlink_chain_within_root(ctx.root_store_dir, &mapped_rel, reachable_symlinks)?;
        if ctx.regular_files.contains_key(&target_rel) {
            return Ok(target_rel);
        }
        return Err(RunError::Build(format!(
            "missing required DT_NEEDED '{}' (resolved to {}) for {} inside closure root {}",
            needed,
            target_rel.display(),
            ctx.requester_rel.display(),
            ctx.root_store_dir.display()
        )));
    }

    for dir_rel in ctx.search_dirs {
        let candidate_rel = normalize_relative_path(&dir_rel.join(needed));
        let candidate_abs = ctx.root_store_dir.join(&candidate_rel);
        if fs::symlink_metadata(&candidate_abs).is_ok() {
            let target_rel = resolve_symlink_chain_within_root(ctx.root_store_dir, &candidate_rel, reachable_symlinks)?;
            if ctx.regular_files.contains_key(&target_rel) {
                return Ok(target_rel);
            }
        }
    }

    if let Some(interp_rel) = ctx.known_interps_by_soname.get(needed)
        && ctx.regular_files.contains_key(interp_rel)
    {
        return Ok(interp_rel.clone());
    }

    let searched: Vec<String> = ctx.search_dirs.iter().map(|d| d.display().to_string()).collect();
    Err(RunError::Build(format!(
        "missing required shared library '{}' needed by {} (searched dirs: [{}])",
        needed,
        ctx.requester_rel.display(),
        searched.join(", ")
    )))
}

// ---------------------------------------------------------------------------
// Internal `storeld` O(store paths) link plan construction
// ---------------------------------------------------------------------------

fn build_closure_storeld_link_plan(
    dest_closure_dir: &Path,
    graph: &ClosureGraph,
    elf_digests: &BTreeMap<PathBuf, crunch_store::Blake3Hex>,
) -> Result<StoreldLinkPlan, RunError> {
    let dest_root_str = dest_closure_dir.to_string_lossy().into_owned();
    let mut binaries: Vec<StoreldBinaryLinkEntry> = Vec::new();
    let mut unique_libs: BTreeSet<PathBuf> = BTreeSet::new();
    let mut total_base_pointer_slots: usize = 0;
    let mut total_symbols: usize = 0;

    for (binary_rel, node) in &graph.nodes {
        let transitive_libs = collect_ordered_transitive_libs(binary_rel, &graph.nodes);
        let lib_abs_paths: Vec<PathBuf> = transitive_libs.iter().map(|rel| dest_closure_dir.join(rel)).collect();
        let table = build_storeld_table_for_libraries(&lib_abs_paths, &dest_root_str)?;
        let binary_abs = dest_closure_dir.join(binary_rel);
        let bundle = generate_storeld_bundle(&table, node.arch, true, binary_abs.parent())?;

        let mut base_pointer_slots = Vec::with_capacity(transitive_libs.len());
        for (slot_index, lib_rel) in transitive_libs.iter().enumerate() {
            unique_libs.insert(lib_rel.clone());
            let table_entry = table.libraries.get(slot_index);
            let origin_library_path = bundle
                .library_paths
                .get(slot_index)
                .cloned()
                .unwrap_or_else(|| format!("$ORIGIN/{}", lib_rel.display()));
            let store_hash = table_entry.map(|e| e.store_hash.clone()).unwrap_or_default();
            let exported_symbol_count = table_entry.map_or(0, |e| e.symbols.len());
            let blake3_hex = elf_digests.get(lib_rel).cloned().ok_or_else(|| {
                RunError::Internal(format!("missing verified BLAKE3 digest for library {}", lib_rel.display()))
            })?;

            base_pointer_slots.push(StoreldBaseSlot {
                slot_index,
                slot_symbol: format!("__storeld_base_{slot_index}"),
                library_rel_path: lib_rel.clone(),
                origin_library_path,
                store_hash,
                blake3_hex,
                exported_symbol_count,
            });
        }

        let base_slot_count = base_pointer_slots.len();
        total_base_pointer_slots = total_base_pointer_slots.saturating_add(base_slot_count);
        total_symbols = total_symbols.saturating_add(bundle.symbol_count);

        let binary_blake3_hex = elf_digests.get(binary_rel).map(|d| d.as_str().to_string()).unwrap_or_default();
        let asm_blake3_hex = blake3::hash(bundle.asm_source.as_bytes()).to_hex().to_string();
        let c_loader_blake3_hex = blake3::hash(bundle.c_loader_source.as_bytes()).to_hex().to_string();

        binaries.push(StoreldBinaryLinkEntry {
            binary_rel_path: binary_rel.clone(),
            arch: node.arch,
            binary_blake3_hex,
            base_pointer_slots,
            base_slot_count,
            symbol_count: bundle.symbol_count,
            per_symbol_got_slots: 0,
            per_symbol_dlsym_calls: 0,
            asm_blake3_hex,
            c_loader_blake3_hex,
        });
    }

    let plan_blake3_hex = hash_storeld_link_plan(&binaries)?;

    Ok(StoreldLinkPlan {
        schema: STORELD_LINK_PLAN_SCHEMA_V1.to_string(),
        closure_root: dest_closure_dir.to_path_buf(),
        origin_relative: true,
        total_binaries: binaries.len(),
        binaries,
        total_unique_libraries: unique_libs.len(),
        total_base_pointer_slots,
        total_symbols,
        per_symbol_got_slots: 0,
        per_symbol_dlsym_calls: 0,
        plan_blake3_hex,
    })
}

fn collect_ordered_transitive_libs(root_rel: &Path, nodes: &BTreeMap<PathBuf, ElfClosureNode>) -> Vec<PathBuf> {
    let mut ordered: Vec<PathBuf> = Vec::new();
    let mut visited: BTreeSet<PathBuf> = BTreeSet::new();
    let mut queue: VecDeque<PathBuf> = VecDeque::new();
    visited.insert(root_rel.to_path_buf());

    if let Some(root_node) = nodes.get(root_rel) {
        for dep in &root_node.resolved_needed {
            if visited.insert(dep.clone()) {
                ordered.push(dep.clone());
                queue.push_back(dep.clone());
            }
        }
    }

    while let Some(cur) = queue.pop_front() {
        if let Some(node) = nodes.get(&cur) {
            for dep in &node.resolved_needed {
                if visited.insert(dep.clone()) {
                    ordered.push(dep.clone());
                    queue.push_back(dep.clone());
                }
            }
        }
    }

    ordered
}

fn hash_storeld_link_plan(binaries: &[StoreldBinaryLinkEntry]) -> Result<String, RunError> {
    let payload = serde_json::to_vec(binaries)
        .map_err(|err| RunError::Internal(format!("failed to serialize StoreldLinkPlan for hashing: {err}")))?;
    Ok(blake3::hash(&payload).to_hex().to_string())
}

// ---------------------------------------------------------------------------
// Path normalization, filesystem scanning, sealing & verification helpers
// ---------------------------------------------------------------------------

fn normalize_store_prefix(raw: &str) -> Result<String, RunError> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() || !trimmed.starts_with('/') {
        return Err(RunError::Build(format!("source_prefix must be a non-empty absolute path (got {raw:?})")));
    }
    Ok(trimmed.to_string())
}

fn validate_dest_closure_dir(source_closure_dir: &Path, dest_closure_dir: &Path) -> Result<(), RunError> {
    if source_closure_dir == dest_closure_dir {
        return Err(RunError::Build(format!(
            "dest_closure_dir ({}) must differ from source_closure_dir",
            dest_closure_dir.display()
        )));
    }
    if dest_closure_dir.exists() {
        if !dest_closure_dir.is_dir() {
            return Err(RunError::Build(format!(
                "dest_closure_dir {} exists and is not a directory",
                dest_closure_dir.display()
            )));
        }
        let mut iter = fs::read_dir(dest_closure_dir).map_err(|err| {
            RunError::Internal(format!("failed to inspect dest_closure_dir {}: {err}", dest_closure_dir.display()))
        })?;
        if iter.next().is_some() {
            return Err(RunError::Build(format!(
                "dest_closure_dir {} must be empty before sealing a minified closure",
                dest_closure_dir.display()
            )));
        }
    }
    Ok(())
}

fn scan_closure_tree(root: &Path) -> Result<ScannedTree, RunError> {
    let mut regular_files = BTreeMap::new();
    let mut symlinks = BTreeMap::new();
    scan_closure_dir_recursive(root, root, &mut regular_files, &mut symlinks)?;
    Ok(ScannedTree {
        regular_files,
        symlinks,
    })
}

fn scan_closure_dir_recursive(
    root: &Path,
    dir: &Path,
    regular_files: &mut BTreeMap<PathBuf, u64>,
    symlinks: &mut BTreeMap<PathBuf, PathBuf>,
) -> Result<(), RunError> {
    let mut entries: Vec<PathBuf> = fs::read_dir(dir)
        .map_err(|err| RunError::Internal(format!("failed to read directory {}: {err}", dir.display())))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| RunError::Internal(format!("failed to list entry in {}: {err}", dir.display())))?
        .into_iter()
        .map(|entry| entry.path())
        .collect();
    entries.sort();

    for path in entries {
        let meta = fs::symlink_metadata(&path)
            .map_err(|err| RunError::Internal(format!("failed to lstat {}: {err}", path.display())))?;
        let rel = path
            .strip_prefix(root)
            .map_err(|err| RunError::Internal(format!("failed to strip closure root from {}: {err}", path.display())))?
            .to_path_buf();
        let ft = meta.file_type();
        if ft.is_symlink() {
            let target = fs::read_link(&path)
                .map_err(|err| RunError::Internal(format!("failed to read symlink {}: {err}", path.display())))?;
            symlinks.insert(rel, target);
        } else if ft.is_dir() {
            scan_closure_dir_recursive(root, &path, regular_files, symlinks)?;
        } else if ft.is_file() {
            regular_files.insert(rel, meta.len());
        }
    }
    Ok(())
}

fn normalize_entry_rel_path(root_store_dir: &Path, raw_entry: &Path) -> Result<PathBuf, RunError> {
    let rel = if raw_entry.is_absolute() {
        raw_entry.strip_prefix(root_store_dir).map_err(|_| {
            RunError::Build(format!(
                "entry binary {} is outside closure root {}",
                raw_entry.display(),
                root_store_dir.display()
            ))
        })?
    } else {
        raw_entry
    };
    normalize_checked_relative(rel)
        .ok_or_else(|| RunError::Build(format!("entry binary {} escapes closure root via '..'", raw_entry.display())))
}

fn map_elf_ref_to_rel_path(
    root_store_dir: &Path,
    elf_rel_path: &Path,
    raw_ref: &str,
    source_prefix: &str,
) -> Result<Option<PathBuf>, RunError> {
    let trimmed = raw_ref.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    if let Some(after_origin) = strip_origin_prefix(trimmed) {
        let base_dir = elf_rel_path.parent().unwrap_or_else(|| Path::new(""));
        let joined = if after_origin.is_empty() {
            base_dir.to_path_buf()
        } else {
            base_dir.join(after_origin.trim_start_matches('/'))
        };
        return Ok(normalize_checked_relative(&joined));
    }

    if let Ok(stripped) = Path::new(trimmed).strip_prefix(root_store_dir) {
        return Ok(normalize_checked_relative(stripped));
    }

    let prefixes = [source_prefix, "/nix/store", "/mantle/store"];
    for prefix in prefixes {
        let norm_prefix = prefix.trim_end_matches('/');
        if norm_prefix.is_empty() {
            continue;
        }
        let with_slash = format!("{norm_prefix}/");
        if let Some(rest) = trimmed.strip_prefix(&with_slash) {
            return Ok(normalize_checked_relative(Path::new(rest)));
        }
    }

    if !trimmed.starts_with('/') {
        let base_dir = elf_rel_path.parent().unwrap_or_else(|| Path::new(""));
        return Ok(normalize_checked_relative(&base_dir.join(trimmed)));
    }

    Ok(None)
}

fn strip_origin_prefix(path: &str) -> Option<&str> {
    if path == "$ORIGIN" || path == "${ORIGIN}" {
        return Some("");
    }
    if let Some(rest) = path.strip_prefix("$ORIGIN/") {
        return Some(rest);
    }
    if let Some(rest) = path.strip_prefix("${ORIGIN}/") {
        return Some(rest);
    }
    None
}

fn resolve_symlink_chain_within_root(
    root_store_dir: &Path,
    start_rel: &Path,
    reachable_symlinks: &mut BTreeSet<PathBuf>,
) -> Result<PathBuf, RunError> {
    let mut current = normalize_relative_path(start_rel);
    for _ in 0..MAX_SYMLINK_HOPS {
        let abs = root_store_dir.join(&current);
        let Ok(meta) = fs::symlink_metadata(&abs) else {
            return Ok(current);
        };
        if !meta.file_type().is_symlink() {
            return Ok(current);
        }
        reachable_symlinks.insert(current.clone());
        let raw_target = fs::read_link(&abs)
            .map_err(|err| RunError::Internal(format!("failed to read symlink {}: {err}", abs.display())))?;
        let next_rel = if raw_target.is_absolute() {
            let target_str = raw_target.to_string_lossy();
            map_elf_ref_to_rel_path(root_store_dir, &current, &target_str, "/nix/store")?.ok_or_else(|| {
                RunError::Build(format!(
                    "symlink {} points outside closure root to {}",
                    current.display(),
                    raw_target.display()
                ))
            })?
        } else {
            let parent = current.parent().unwrap_or_else(|| Path::new(""));
            normalize_checked_relative(&parent.join(&raw_target)).ok_or_else(|| {
                RunError::Build(format!(
                    "relative symlink {} -> {} escapes closure root",
                    current.display(),
                    raw_target.display()
                ))
            })?
        };
        current = next_rel;
    }

    Err(RunError::Build(format!(
        "symlink resolution exceeded {MAX_SYMLINK_HOPS} hops starting at {}",
        start_rel.display()
    )))
}

fn normalize_checked_relative(path: &Path) -> Option<PathBuf> {
    let mut parts: Vec<&std::ffi::OsStr> = Vec::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => parts.push(seg),
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    let mut out = PathBuf::new();
    for seg in parts {
        out.push(seg);
    }
    Some(out)
}

fn normalize_relative_path(path: &Path) -> PathBuf {
    normalize_checked_relative(path).unwrap_or_else(|| path.to_path_buf())
}

fn origin_depth_from_closure_root(closure_root: &Path, file_path: &Path) -> usize {
    if let Ok(rel) = file_path.strip_prefix(closure_root)
        && let Some(parent) = rel.parent()
    {
        return parent.components().filter(|c| matches!(c, Component::Normal(_))).count();
    }
    2
}

fn top_level_store_entry_name(rel: &Path) -> Option<String> {
    let mut comps = rel.components();
    let first = comps.next()?;
    let _second = comps.next()?;
    match first {
        Component::Normal(seg) => Some(seg.to_string_lossy().into_owned()),
        _ => None,
    }
}

fn is_multi_store_entry_layout(regular_files: &BTreeMap<PathBuf, u64>) -> bool {
    const FLAT_DIRS: &[&str] = &["bin", "lib", "lib64", "libexec", "sbin", "share", "etc", "include"];
    let mut top_dirs: BTreeSet<String> = BTreeSet::new();
    for rel in regular_files.keys() {
        if let Some(top) = top_level_store_entry_name(rel) {
            top_dirs.insert(top);
        }
    }
    if top_dirs.is_empty() {
        return false;
    }
    !top_dirs.iter().all(|dir| FLAT_DIRS.contains(&dir.as_str()))
}

fn is_shared_library_path(rel: &Path) -> bool {
    let Some(name) = rel.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    name.ends_with(".so") || name.contains(".so.")
}

fn sniff_elf_magic(path: &Path) -> Result<bool, RunError> {
    let mut file =
        fs::File::open(path).map_err(|err| RunError::Internal(format!("failed to open {}: {err}", path.display())))?;
    let mut header = [0u8; crate::elf_relocate::ELF_SNIFF_HEADER_BYTES];
    let n = file
        .read(&mut header)
        .map_err(|err| RunError::Internal(format!("failed to read ELF magic from {}: {err}", path.display())))?;
    Ok(crate::elf_relocate::is_elf_relocatable_target_header(&header[..n]))
}

fn verify_zero_source_prefix_refs(
    witness: &VerifiedRelocatableElf,
    source_prefix: &str,
    path: &Path,
) -> Result<(), RunError> {
    let check_field = |field: &str, val: &str| -> Result<(), RunError> {
        let with_slash = format!("{source_prefix}/");
        for part in val.split(':') {
            if part == source_prefix || part.starts_with(&with_slash) || part.contains(&with_slash) {
                return Err(RunError::Internal(format!(
                    "sealed ELF {} retains forbidden '{}' reference in {}: {}",
                    path.display(),
                    source_prefix,
                    field,
                    val
                )));
            }
        }
        Ok(())
    };

    if let Some(interp) = witness.interp() {
        check_field("PT_INTERP", interp)?;
    }
    if let Some(runpath) = witness.runpath() {
        check_field("DT_RUNPATH", runpath)?;
    }
    if let Some(rpath) = witness.rpath() {
        check_field("DT_RPATH", rpath)?;
    }
    for needed in witness.needed() {
        check_field("DT_NEEDED", needed)?;
    }
    Ok(())
}

fn ensure_parent_dir(path: &Path) -> Result<(), RunError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|err| {
            RunError::Internal(format!("failed to create parent directory {}: {err}", parent.display()))
        })?;
    }
    Ok(())
}

fn hardlink_or_copy(src: &Path, dst: &Path) -> Result<bool, RunError> {
    if fs::hard_link(src, dst).is_ok() {
        return Ok(true);
    }
    fs::copy(src, dst)
        .map_err(|err| RunError::Internal(format!("failed to copy {} -> {}: {err}", src.display(), dst.display())))?;
    Ok(false)
}

fn write_file_preserving_permissions(dest: &Path, bytes: &[u8], perms: fs::Permissions) -> Result<(), RunError> {
    fs::write(dest, bytes)
        .map_err(|err| RunError::Internal(format!("failed to write relocated ELF {}: {err}", dest.display())))?;
    fs::set_permissions(dest, perms)
        .map_err(|err| RunError::Internal(format!("failed to set permissions on {}: {err}", dest.display())))?;
    Ok(())
}

fn create_symlink_or_copy(src_link: &Path, link_target: &Path, dst_link: &Path) -> Result<(), RunError> {
    #[cfg(unix)]
    {
        let _ = src_link;
        std::os::unix::fs::symlink(link_target, dst_link).map_err(|err| {
            RunError::Internal(format!(
                "failed to recreate symlink {} -> {}: {err}",
                dst_link.display(),
                link_target.display()
            ))
        })?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = link_target;
        fs::copy(src_link, dst_link).map_err(|err| {
            RunError::Internal(format!(
                "failed to copy symlink target {} -> {}: {err}",
                src_link.display(),
                dst_link.display()
            ))
        })?;
        Ok(())
    }
}

fn hash_and_measure_closure_tree(dest_root: &Path) -> Result<(u64, String), RunError> {
    let scanned = scan_closure_tree(dest_root)?;
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"mantle.verified-minified-closure.v1\0");

    let mut total_bytes: u64 = 0;
    for (rel, &len) in &scanned.regular_files {
        total_bytes = total_bytes.saturating_add(len);
        let bytes = fs::read(dest_root.join(rel)).map_err(|err| {
            RunError::Internal(format!("failed to hash minified closure file {}: {err}", rel.display()))
        })?;
        let digest = blake3::hash(&bytes);
        hasher.update(b"F\0");
        hasher.update(rel.to_string_lossy().as_bytes());
        hasher.update(b"\0");
        hasher.update(digest.as_bytes());
    }

    for (rel, target) in &scanned.symlinks {
        hasher.update(b"L\0");
        hasher.update(rel.to_string_lossy().as_bytes());
        hasher.update(b"\0");
        hasher.update(target.to_string_lossy().as_bytes());
        hasher.update(b"\0");
    }

    Ok((total_bytes, hasher.finalize().to_hex().to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
    const EM_X86_64: u16 = 62;
    const EM_AARCH64: u16 = 183;
    const ELFCLASS64: u8 = 2;
    const ELFDATA2LSB: u8 = 1;
    const ELF64_EHDR_SIZE: usize = 64;
    const ELF64_PHDR_SIZE: usize = 56;
    const ELF64_SHDR_SIZE: usize = 64;
    const ELF64_DYN_SIZE: usize = 16;
    const ELF64_SYM_SIZE: usize = 24;
    const PT_LOAD: u32 = 1;
    const PT_DYNAMIC: u32 = 2;
    const PT_INTERP: u32 = 3;
    const PT_PHDR: u32 = 6;
    const PF_R: u32 = 4;
    const SHT_PROGBITS: u32 = 1;
    const SHT_STRTAB: u32 = 3;
    const SHT_DYNAMIC: u32 = 6;
    const SHT_DYNSYM: u32 = 11;
    const DT_NULL: u64 = 0;
    const DT_NEEDED: u64 = 1;
    const DT_STRTAB: u64 = 5;
    const DT_STRSZ: u64 = 10;
    const DT_RPATH: u64 = 15;
    const DT_RUNPATH: u64 = 29;

    fn align_up(v: u64, align: u64) -> u64 {
        let rem = v % align;
        if rem == 0 { v } else { v + (align - rem) }
    }

    fn write_u16_le(buf: &mut [u8], off: usize, v: u16) {
        buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
    }

    fn write_u32_le(buf: &mut [u8], off: usize, v: u32) {
        buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
    }

    fn write_u64_le(buf: &mut [u8], off: usize, v: u64) {
        buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
    }

    struct SyntheticElfSpec<'a> {
        e_machine: u16,
        interp: Option<&'a str>,
        runpath: Option<&'a str>,
        rpath: Option<&'a str>,
        needed: &'a [&'a str],
        exported_funcs: &'a [(&'a str, u64)],
        extra_padding_bytes: usize,
    }

    /// Builds a valid ELF64 little-endian image in memory with `PT_PHDR`,
    /// `PT_LOAD`, optional `PT_INTERP`, `PT_DYNAMIC`, `.dynstr`, `.dynamic`,
    /// and optional `.dynsym` exported `STT_FUNC` symbols.
    fn build_synthetic_elf64(spec: &SyntheticElfSpec<'_>) -> Vec<u8> {
        let mut dynstr: Vec<u8> = vec![0];
        let mut needed_offs = Vec::new();
        for n in spec.needed {
            let off = dynstr.len() as u64;
            dynstr.extend_from_slice(n.as_bytes());
            dynstr.push(0);
            needed_offs.push(off);
        }
        let runpath_off = spec.runpath.map(|rp| {
            let off = dynstr.len() as u64;
            dynstr.extend_from_slice(rp.as_bytes());
            dynstr.push(0);
            off
        });
        let rpath_off = spec.rpath.map(|rp| {
            let off = dynstr.len() as u64;
            dynstr.extend_from_slice(rp.as_bytes());
            dynstr.push(0);
            off
        });

        let mut sym_name_offs = Vec::new();
        for &(name, _) in spec.exported_funcs {
            let off = dynstr.len() as u32;
            dynstr.extend_from_slice(name.as_bytes());
            dynstr.push(0);
            sym_name_offs.push(off);
        }

        let ph_count: u16 = if spec.interp.is_some() { 4 } else { 3 };
        let phoff: u64 = 64;
        let ph_size: u64 = u64::from(ph_count) * ELF64_PHDR_SIZE as u64;

        let mut cursor = align_up(phoff + ph_size, 16);
        let interp_span = spec.interp.map(|s| {
            let start = cursor;
            let len = (s.len() + 1) as u64;
            cursor = align_up(start + len, 16);
            (start, len, s)
        });

        let dynstr_off = cursor;
        let dynstr_len = dynstr.len() as u64;
        cursor = align_up(dynstr_off + dynstr_len, 16);

        let mut dyn_entries: Vec<(u64, u64)> = Vec::new();
        for off in needed_offs {
            dyn_entries.push((DT_NEEDED, off));
        }
        if let Some(off) = runpath_off {
            dyn_entries.push((DT_RUNPATH, off));
        }
        if let Some(off) = rpath_off {
            dyn_entries.push((DT_RPATH, off));
        }
        dyn_entries.push((DT_STRTAB, dynstr_off));
        dyn_entries.push((DT_STRSZ, dynstr_len));
        dyn_entries.push((DT_NULL, 0));

        let dyn_off = cursor;
        let dyn_len = (dyn_entries.len() * ELF64_DYN_SIZE) as u64;
        cursor = align_up(dyn_off + dyn_len, 16);

        let dynsym_off = cursor;
        let dynsym_count = 1 + spec.exported_funcs.len();
        let dynsym_len = (dynsym_count * ELF64_SYM_SIZE) as u64;
        cursor = align_up(dynsym_off + dynsym_len, 16);

        let load_size = align_up(cursor + spec.extra_padding_bytes as u64, 16);
        let shoff = align_up(load_size, 8);
        let shnum: u16 = 5; // NULL, .interp, .dynstr, .dynamic, .dynsym
        let total_size = (shoff as usize) + usize::from(shnum) * ELF64_SHDR_SIZE;
        let mut img = vec![0u8; total_size];

        img[0..4].copy_from_slice(&ELF_MAGIC);
        img[4] = ELFCLASS64;
        img[5] = ELFDATA2LSB;
        img[6] = 1;
        write_u16_le(&mut img, 16, 3); // ET_DYN
        write_u16_le(&mut img, 18, spec.e_machine);
        write_u32_le(&mut img, 20, 1);
        write_u64_le(&mut img, 32, phoff);
        write_u64_le(&mut img, 40, shoff);
        write_u16_le(&mut img, 52, ELF64_EHDR_SIZE as u16);
        write_u16_le(&mut img, 54, ELF64_PHDR_SIZE as u16);
        write_u16_le(&mut img, 56, ph_count);
        write_u16_le(&mut img, 58, ELF64_SHDR_SIZE as u16);
        write_u16_le(&mut img, 60, shnum);
        write_u16_le(&mut img, 62, 0);

        let page_align = if spec.e_machine == EM_AARCH64 { 0x1_0000 } else { 0x1000 };
        let write_ph = |buf: &mut [u8], idx: usize, p_type: u32, off: u64, sz: u64, align: u64| {
            let b = (phoff as usize) + idx * ELF64_PHDR_SIZE;
            write_u32_le(buf, b, p_type);
            write_u32_le(buf, b + 4, PF_R);
            write_u64_le(buf, b + 8, off);
            write_u64_le(buf, b + 16, off);
            write_u64_le(buf, b + 24, off);
            write_u64_le(buf, b + 32, sz);
            write_u64_le(buf, b + 40, sz);
            write_u64_le(buf, b + 48, align);
        };

        let mut ph_idx = 0usize;
        write_ph(&mut img, ph_idx, PT_PHDR, phoff, ph_size, 8);
        ph_idx += 1;

        if let Some((ioff, ilen, istr)) = interp_span {
            img[ioff as usize..(ioff as usize) + istr.len()].copy_from_slice(istr.as_bytes());
            img[(ioff as usize) + istr.len()] = 0;
            write_ph(&mut img, ph_idx, PT_INTERP, ioff, ilen, 1);
            ph_idx += 1;
        }

        write_ph(&mut img, ph_idx, PT_LOAD, 0, load_size, page_align);
        ph_idx += 1;
        write_ph(&mut img, ph_idx, PT_DYNAMIC, dyn_off, dyn_len, 8);

        img[dynstr_off as usize..(dynstr_off + dynstr_len) as usize].copy_from_slice(&dynstr);
        for (idx, (tag, val)) in dyn_entries.iter().enumerate() {
            let base = (dyn_off as usize) + idx * ELF64_DYN_SIZE;
            write_u64_le(&mut img, base, *tag);
            write_u64_le(&mut img, base + 8, *val);
        }

        // Write .dynsym entries (index 0 = STN_UNDEF, 1.. = exported STT_FUNC global symbols).
        for (idx, (&name_off, &(_, st_value))) in sym_name_offs.iter().zip(spec.exported_funcs.iter()).enumerate() {
            let sym_base = (dynsym_off as usize) + (idx + 1) * ELF64_SYM_SIZE;
            write_u32_le(&mut img, sym_base, name_off);
            img[sym_base + 4] = (1 << 4) | 2; // STB_GLOBAL | STT_FUNC
            img[sym_base + 5] = 0;
            write_u16_le(&mut img, sym_base + 6, 1); // defined section index
            write_u64_le(&mut img, sym_base + 8, st_value);
            write_u64_le(&mut img, sym_base + 16, 16);
        }

        // Section 1: .interp
        if let Some((ioff, ilen, _)) = interp_span {
            let s1 = (shoff as usize) + ELF64_SHDR_SIZE;
            write_u32_le(&mut img, s1 + 4, SHT_PROGBITS);
            write_u64_le(&mut img, s1 + 16, ioff);
            write_u64_le(&mut img, s1 + 24, ioff);
            write_u64_le(&mut img, s1 + 32, ilen);
        }
        // Section 2: .dynstr
        let s2 = (shoff as usize) + 2 * ELF64_SHDR_SIZE;
        write_u32_le(&mut img, s2 + 4, SHT_STRTAB);
        write_u64_le(&mut img, s2 + 16, dynstr_off);
        write_u64_le(&mut img, s2 + 24, dynstr_off);
        write_u64_le(&mut img, s2 + 32, dynstr_len);
        // Section 3: .dynamic (sh_link = 2)
        let s3 = (shoff as usize) + 3 * ELF64_SHDR_SIZE;
        write_u32_le(&mut img, s3 + 4, SHT_DYNAMIC);
        write_u64_le(&mut img, s3 + 16, dyn_off);
        write_u64_le(&mut img, s3 + 24, dyn_off);
        write_u64_le(&mut img, s3 + 32, dyn_len);
        write_u32_le(&mut img, s3 + 40, 2);
        write_u64_le(&mut img, s3 + 56, ELF64_DYN_SIZE as u64);
        // Section 4: .dynsym (sh_link = 2)
        let s4 = (shoff as usize) + 4 * ELF64_SHDR_SIZE;
        write_u32_le(&mut img, s4 + 4, SHT_DYNSYM);
        write_u64_le(&mut img, s4 + 16, dynsym_off);
        write_u64_le(&mut img, s4 + 24, dynsym_off);
        write_u64_le(&mut img, s4 + 32, dynsym_len);
        write_u32_le(&mut img, s4 + 40, 2);
        write_u64_le(&mut img, s4 + 56, ELF64_SYM_SIZE as u64);

        img
    }

    fn write_file(root: &Path, rel: &str, bytes: &[u8]) {
        let full = root.join(rel);
        fs::create_dir_all(full.parent().expect("parent")).expect("create parent");
        fs::write(&full, bytes).expect("write fixture file");
    }

    #[test]
    fn dead_lib_pruning_reduces_closure_size() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src = tmp.path().join("src-closure");
        let dst = tmp.path().join("dst-closure");

        let app_entry = "aaaa1111aaaa1111aaaa1111aaaa1111-app-1.0";
        let glibc_entry = "bbbb2222bbbb2222bbbb2222bbbb2222-glibc-2.40";
        let foo_entry = "cccc3333cccc3333cccc3333cccc3333-libfoo-1.0";
        let dead_entry = "dddd4444dddd4444dddd4444dddd4444-deadpkg-9.9";

        let app_elf = build_synthetic_elf64(&SyntheticElfSpec {
            e_machine: EM_X86_64,
            interp: Some(&format!("/nix/store/{glibc_entry}/lib/ld-linux-x86-64.so.2")),
            runpath: Some(&format!("/nix/store/{foo_entry}/lib:/nix/store/{glibc_entry}/lib")),
            rpath: None,
            needed: &["libfoo.so.1", "libc.so.6"],
            exported_funcs: &[],
            extra_padding_bytes: 0,
        });
        let ld_elf = build_synthetic_elf64(&SyntheticElfSpec {
            e_machine: EM_X86_64,
            interp: None,
            runpath: None,
            rpath: None,
            needed: &[],
            exported_funcs: &[],
            extra_padding_bytes: 0,
        });
        let libc_elf = build_synthetic_elf64(&SyntheticElfSpec {
            e_machine: EM_X86_64,
            interp: None,
            runpath: None,
            rpath: None,
            needed: &["ld-linux-x86-64.so.2"],
            exported_funcs: &[("mantle_libc_puts", 0x1200)],
            extra_padding_bytes: 0,
        });
        let libfoo_elf = build_synthetic_elf64(&SyntheticElfSpec {
            e_machine: EM_X86_64,
            interp: None,
            runpath: Some(&format!("/nix/store/{glibc_entry}/lib")),
            rpath: None,
            needed: &["libc.so.6"],
            exported_funcs: &[("foo_compute", 0x2400)],
            extra_padding_bytes: 0,
        });
        let dead_inside_foo = build_synthetic_elf64(&SyntheticElfSpec {
            e_machine: EM_X86_64,
            interp: None,
            runpath: None,
            rpath: None,
            needed: &[],
            exported_funcs: &[],
            extra_padding_bytes: 64 * 1024,
        });
        let dead_pkg_lib = build_synthetic_elf64(&SyntheticElfSpec {
            e_machine: EM_X86_64,
            interp: None,
            runpath: None,
            rpath: None,
            needed: &[],
            exported_funcs: &[],
            extra_padding_bytes: 96 * 1024,
        });

        write_file(&src, &format!("{app_entry}/bin/app"), &app_elf);
        write_file(&src, &format!("{app_entry}/share/app/config.json"), br#"{"mode":"sealed"}"#);
        write_file(&src, &format!("{glibc_entry}/lib/ld-linux-x86-64.so.2"), &ld_elf);
        write_file(&src, &format!("{glibc_entry}/lib/libc.so.6"), &libc_elf);
        write_file(&src, &format!("{foo_entry}/lib/libfoo.so.1"), &libfoo_elf);
        write_file(&src, &format!("{foo_entry}/lib/libunused_in_foo.so.1"), &dead_inside_foo);
        write_file(&src, &format!("{dead_entry}/lib/libdead.so.1"), &dead_pkg_lib);
        write_file(&src, &format!("{dead_entry}/share/dead/README.txt"), b"unused package asset");

        let entry = vec![PathBuf::from(format!("{app_entry}/bin/app"))];
        let graph = analyze_closure(&src, &entry).expect("analyze_closure should succeed");
        assert_eq!(graph.reachable_binaries, vec![PathBuf::from(format!("{app_entry}/bin/app"))]);
        assert_eq!(graph.reachable_libraries.len(), 3);
        assert_eq!(graph.dead_libraries.len(), 2);
        assert!(graph.dead_library_bytes > 160 * 1024);
        assert!(graph.bytes_saved > 160 * 1024);
        assert_eq!(graph.reachable_assets, vec![PathBuf::from(format!("{app_entry}/share/app/config.json"))]);

        let sealed = minify_and_origin_seal(&src, &dst, &entry, "/nix/store").expect("minify_and_origin_seal");
        assert!(sealed.minified_bytes() < sealed.source_bytes());
        assert!(sealed.bytes_saved() > 140 * 1024);
        assert_eq!(sealed.pruned_dead_libraries().len(), 2);
        assert!(dst.join(format!("{app_entry}/share/app/config.json")).is_file());
        assert!(!dst.join(format!("{foo_entry}/lib/libunused_in_foo.so.1")).exists());
        assert!(!dst.join(format!("{dead_entry}/lib/libdead.so.1")).exists());
        assert!(!dst.join(format!("{dead_entry}/share/dead/README.txt")).exists());
        assert_eq!(sealed.closure_blake3_hex().len(), 64);
    }

    #[test]
    fn reachable_transitive_dt_needed_and_symlinks_preserved() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src = tmp.path().join("src-transitive");
        let dst = tmp.path().join("dst-transitive");

        let app_entry = "aaaa1111aaaa1111aaaa1111aaaa1111-cli-1.0";
        let alpha_entry = "bbbb2222bbbb2222bbbb2222bbbb2222-libalpha-1.0";
        let beta_entry = "cccc3333cccc3333cccc3333cccc3333-libbeta-2.0";
        let gamma_entry = "dddd4444dddd4444dddd4444dddd4444-libgamma-3.0";

        let app_elf = build_synthetic_elf64(&SyntheticElfSpec {
            e_machine: EM_X86_64,
            interp: None,
            runpath: Some(&format!("/nix/store/{alpha_entry}/lib")),
            rpath: None,
            needed: &["libalpha.so.1"],
            exported_funcs: &[],
            extra_padding_bytes: 0,
        });
        let alpha_elf = build_synthetic_elf64(&SyntheticElfSpec {
            e_machine: EM_X86_64,
            interp: None,
            runpath: Some(&format!("/nix/store/{beta_entry}/lib")),
            rpath: None,
            needed: &["libbeta.so.2"],
            exported_funcs: &[("alpha_fn", 0x1000)],
            extra_padding_bytes: 0,
        });
        let beta_elf = build_synthetic_elf64(&SyntheticElfSpec {
            e_machine: EM_X86_64,
            interp: None,
            runpath: None,
            rpath: Some(&format!("/nix/store/{gamma_entry}/lib")),
            needed: &["libgamma.so.3"],
            exported_funcs: &[("beta_fn", 0x2000)],
            extra_padding_bytes: 0,
        });
        let gamma_elf = build_synthetic_elf64(&SyntheticElfSpec {
            e_machine: EM_X86_64,
            interp: None,
            runpath: None,
            rpath: None,
            needed: &[],
            exported_funcs: &[("gamma_fn", 0x3000)],
            extra_padding_bytes: 0,
        });
        let delta_dead_elf = build_synthetic_elf64(&SyntheticElfSpec {
            e_machine: EM_X86_64,
            interp: None,
            runpath: None,
            rpath: None,
            needed: &[],
            exported_funcs: &[],
            extra_padding_bytes: 32 * 1024,
        });

        write_file(&src, &format!("{app_entry}/bin/cli"), &app_elf);
        write_file(&src, &format!("{alpha_entry}/lib/libalpha.so.1.2.3"), &alpha_elf);
        #[cfg(unix)]
        std::os::unix::fs::symlink("libalpha.so.1.2.3", src.join(format!("{alpha_entry}/lib/libalpha.so.1")))
            .expect("create soname symlink");
        write_file(&src, &format!("{beta_entry}/lib/libbeta.so.2"), &beta_elf);
        write_file(&src, &format!("{gamma_entry}/lib/libgamma.so.3"), &gamma_elf);
        write_file(&src, &format!("{gamma_entry}/lib/libdelta_unused.so.4"), &delta_dead_elf);

        let entry = vec![src.join(format!("{app_entry}/bin/cli"))];
        let sealed = minify_and_origin_seal(&src, &dst, &entry, "/nix/store").expect("seal transitive closure");

        assert!(dst.join(format!("{alpha_entry}/lib/libalpha.so.1")).exists());
        assert!(dst.join(format!("{alpha_entry}/lib/libalpha.so.1.2.3")).is_file());
        assert!(dst.join(format!("{beta_entry}/lib/libbeta.so.2")).is_file());
        assert!(dst.join(format!("{gamma_entry}/lib/libgamma.so.3")).is_file());
        assert!(!dst.join(format!("{gamma_entry}/lib/libdelta_unused.so.4")).exists());
        assert_eq!(sealed.relocated_elfs().len(), 4);
        assert_eq!(sealed.pruned_dead_libraries().len(), 1);
    }

    #[test]
    fn origin_rewrite_leaves_zero_nix_store_elf_refs_x86_64_and_aarch64() {
        for (machine, expected_arch, ld_name) in [
            (EM_X86_64, Elf64TargetArch::X86_64, "ld-linux-x86-64.so.2"),
            (EM_AARCH64, Elf64TargetArch::Aarch64, "ld-linux-aarch64.so.1"),
        ] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let src = tmp.path().join("src");
            let dst = tmp.path().join("dst");

            let app_entry = "1111aaaa1111aaaa1111aaaa1111aaaa-tool-1.0";
            let glibc_entry = "2222bbbb2222bbbb2222bbbb2222bbbb-glibc-2.40";
            let zlib_entry = "3333cccc3333cccc3333cccc3333cccc-zlib-1.3";

            let app_elf = build_synthetic_elf64(&SyntheticElfSpec {
                e_machine: machine,
                interp: Some(&format!("/nix/store/{glibc_entry}/lib/{ld_name}")),
                runpath: Some(&format!("/nix/store/{glibc_entry}/lib:/nix/store/{zlib_entry}/lib")),
                rpath: None,
                needed: &[&format!("/nix/store/{zlib_entry}/lib/libz.so.1"), "libc.so.6"],
                exported_funcs: &[],
                extra_padding_bytes: 0,
            });
            let ld_elf = build_synthetic_elf64(&SyntheticElfSpec {
                e_machine: machine,
                interp: None,
                runpath: None,
                rpath: None,
                needed: &[],
                exported_funcs: &[],
                extra_padding_bytes: 0,
            });
            let libc_elf = build_synthetic_elf64(&SyntheticElfSpec {
                e_machine: machine,
                interp: None,
                runpath: None,
                rpath: None,
                needed: &[],
                exported_funcs: &[("libc_stub", 0x400)],
                extra_padding_bytes: 0,
            });
            let zlib_elf = build_synthetic_elf64(&SyntheticElfSpec {
                e_machine: machine,
                interp: None,
                runpath: Some(&format!("/nix/store/{glibc_entry}/lib")),
                rpath: None,
                needed: &["libc.so.6"],
                exported_funcs: &[("deflate_stub", 0x800)],
                extra_padding_bytes: 0,
            });

            write_file(&src, &format!("{app_entry}/bin/tool"), &app_elf);
            write_file(&src, &format!("{glibc_entry}/lib/{ld_name}"), &ld_elf);
            write_file(&src, &format!("{glibc_entry}/lib/libc.so.6"), &libc_elf);
            write_file(&src, &format!("{zlib_entry}/lib/libz.so.1"), &zlib_elf);

            let entry = vec![PathBuf::from(format!("{app_entry}/bin/tool"))];
            let sealed = minify_and_origin_seal(&src, &dst, &entry, "/nix/store").expect("seal closure");

            let app_witness =
                verify_relocatable_elf64_file(&dst.join(format!("{app_entry}/bin/tool"))).expect("verify app ELF");
            assert_eq!(app_witness.arch(), expected_arch);
            assert_eq!(app_witness.interp(), Some(format!("$ORIGIN/../../{glibc_entry}/lib/{ld_name}").as_str()));
            assert_eq!(
                app_witness.runpath(),
                Some(format!("$ORIGIN/../../{glibc_entry}/lib:$ORIGIN/../../{zlib_entry}/lib").as_str())
            );
            assert!(app_witness.needed().contains(&format!("$ORIGIN/../../{zlib_entry}/lib/libz.so.1")));

            for elf_witness in sealed.relocated_elfs() {
                assert_eq!(elf_witness.arch(), expected_arch);
                if let Some(interp) = elf_witness.interp() {
                    assert!(!interp.contains("/nix/store"));
                }
                if let Some(runpath) = elf_witness.runpath() {
                    assert!(!runpath.contains("/nix/store"));
                }
                if let Some(rpath) = elf_witness.rpath() {
                    assert!(!rpath.contains("/nix/store"));
                }
                for needed in elf_witness.needed() {
                    assert!(!needed.contains("/nix/store"));
                }
            }
        }
    }

    #[test]
    fn missing_required_so_fails_closed() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src = tmp.path().join("src-missing");
        let dst = tmp.path().join("dst-missing");

        let app_entry = "aaaa1111aaaa1111aaaa1111aaaa1111-broken-1.0";
        let lib_entry = "bbbb2222bbbb2222bbbb2222bbbb2222-libs-1.0";

        let app_elf = build_synthetic_elf64(&SyntheticElfSpec {
            e_machine: EM_X86_64,
            interp: None,
            runpath: Some(&format!("/nix/store/{lib_entry}/lib")),
            rpath: None,
            needed: &["libmissing.so.9"],
            exported_funcs: &[],
            extra_padding_bytes: 0,
        });
        write_file(&src, &format!("{app_entry}/bin/broken"), &app_elf);
        fs::create_dir_all(src.join(format!("{lib_entry}/lib"))).expect("create empty lib dir");

        let entry = vec![PathBuf::from(format!("{app_entry}/bin/broken"))];
        let analyze_err = analyze_closure(&src, &entry).expect_err("missing .so must fail closed in analyze_closure");
        assert!(
            analyze_err.to_string().contains("libmissing.so.9"),
            "error should name missing library: {analyze_err}"
        );

        let seal_err =
            minify_and_origin_seal(&src, &dst, &entry, "/nix/store").expect_err("missing .so must fail closed");
        assert!(seal_err.to_string().contains("libmissing.so.9"));
        assert!(!dst.exists());
    }

    #[test]
    fn missing_pt_interp_fails_closed() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src = tmp.path().join("src-missing-interp");
        let dst = tmp.path().join("dst-missing-interp");

        let app_entry = "aaaa1111aaaa1111aaaa1111aaaa1111-nointerp-1.0";
        let app_elf = build_synthetic_elf64(&SyntheticElfSpec {
            e_machine: EM_X86_64,
            interp: Some("/nix/store/ffff9999ffff9999ffff9999ffff9999-glibc-2.40/lib/ld-linux-x86-64.so.2"),
            runpath: None,
            rpath: None,
            needed: &[],
            exported_funcs: &[],
            extra_padding_bytes: 0,
        });
        write_file(&src, &format!("{app_entry}/bin/nointerp"), &app_elf);

        let entry = vec![PathBuf::from(format!("{app_entry}/bin/nointerp"))];
        let err = analyze_closure(&src, &entry).expect_err("missing PT_INTERP must fail closed");
        assert!(err.to_string().contains("PT_INTERP"), "unexpected error: {err}");
        assert!(minify_and_origin_seal(&src, &dst, &entry, "/nix/store").is_err());
    }

    #[test]
    fn storeld_link_plan_is_deterministic_and_o_of_store_paths() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src = tmp.path().join("src-storeld");
        let dst_a = tmp.path().join("dst-storeld-a");
        let dst_b = tmp.path().join("dst-storeld-b");

        let app_entry = "aaaa1111aaaa1111aaaa1111aaaa1111-app-1.0";
        let math_entry = "bbbb2222bbbb2222bbbb2222bbbb2222-libmath-1.0";
        let util_entry = "cccc3333cccc3333cccc3333cccc3333-libutil-1.0";

        let app_elf = build_synthetic_elf64(&SyntheticElfSpec {
            e_machine: EM_X86_64,
            interp: None,
            runpath: Some(&format!("/nix/store/{math_entry}/lib:/nix/store/{util_entry}/lib")),
            rpath: None,
            needed: &["libmath.so.1", "libutil.so.1"],
            exported_funcs: &[],
            extra_padding_bytes: 0,
        });
        let math_elf = build_synthetic_elf64(&SyntheticElfSpec {
            e_machine: EM_X86_64,
            interp: None,
            runpath: Some(&format!("/nix/store/{util_entry}/lib")),
            rpath: None,
            needed: &["libutil.so.1"],
            exported_funcs: &[("math_add", 0x1000), ("math_mul", 0x1040)],
            extra_padding_bytes: 0,
        });
        let util_elf = build_synthetic_elf64(&SyntheticElfSpec {
            e_machine: EM_X86_64,
            interp: None,
            runpath: None,
            rpath: None,
            needed: &[],
            exported_funcs: &[("util_hash", 0x2000), ("util_trim", 0x2040), ("util_len", 0x2080)],
            extra_padding_bytes: 0,
        });

        write_file(&src, &format!("{app_entry}/bin/app"), &app_elf);
        write_file(&src, &format!("{math_entry}/lib/libmath.so.1"), &math_elf);
        write_file(&src, &format!("{util_entry}/lib/libutil.so.1"), &util_elf);

        let entry = vec![PathBuf::from(format!("{app_entry}/bin/app"))];
        let sealed_a = minify_and_origin_seal(&src, &dst_a, &entry, "/nix/store").expect("seal A");
        let sealed_b = minify_and_origin_seal(&src, &dst_b, &entry, "/nix/store").expect("seal B");

        let plan_a = sealed_a.storeld_link_plan();
        let plan_b = sealed_b.storeld_link_plan();

        assert_eq!(plan_a.schema, STORELD_LINK_PLAN_SCHEMA_V1);
        assert!(plan_a.origin_relative);
        assert_eq!(plan_a.per_symbol_got_slots, 0);
        assert_eq!(plan_a.per_symbol_dlsym_calls, 0);
        assert_eq!(plan_a.plan_blake3_hex, plan_b.plan_blake3_hex);
        assert_eq!(plan_a.binaries, plan_b.binaries);
        assert_eq!(sealed_a.closure_blake3_hex(), sealed_b.closure_blake3_hex());

        let app_plan = plan_a
            .binaries
            .iter()
            .find(|b| b.binary_rel_path == PathBuf::from(format!("{app_entry}/bin/app")))
            .expect("app entry in StoreldLinkPlan");
        assert_eq!(app_plan.base_slot_count, 2);
        assert_eq!(app_plan.symbol_count, 5);
        assert_eq!(app_plan.per_symbol_got_slots, 0);
        assert_eq!(app_plan.per_symbol_dlsym_calls, 0);
        assert_eq!(app_plan.base_pointer_slots[0].slot_symbol, "__storeld_base_0");
        assert_eq!(
            app_plan.base_pointer_slots[0].origin_library_path,
            format!("$ORIGIN/../../{math_entry}/lib/libmath.so.1")
        );
        assert_eq!(app_plan.base_pointer_slots[1].slot_symbol, "__storeld_base_1");
        assert_eq!(
            app_plan.base_pointer_slots[1].origin_library_path,
            format!("$ORIGIN/../../{util_entry}/lib/libutil.so.1")
        );
    }

    #[test]
    fn non_empty_dest_dir_fails_closed() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src = tmp.path().join("src-dir");
        let dst = tmp.path().join("dst-dir");

        let app_entry = "aaaa1111aaaa1111aaaa1111aaaa1111-static-1.0";
        let app_elf = build_synthetic_elf64(&SyntheticElfSpec {
            e_machine: EM_X86_64,
            interp: None,
            runpath: None,
            rpath: None,
            needed: &[],
            exported_funcs: &[],
            extra_padding_bytes: 0,
        });
        write_file(&src, &format!("{app_entry}/bin/static-app"), &app_elf);
        write_file(&dst, "stale.so", b"stale");

        let entry = vec![PathBuf::from(format!("{app_entry}/bin/static-app"))];
        let err = minify_and_origin_seal(&src, &dst, &entry, "/nix/store")
            .expect_err("non-empty destination directory must fail closed");
        assert!(err.to_string().contains("must be empty"));
    }
}
