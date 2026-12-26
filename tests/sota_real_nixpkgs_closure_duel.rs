//! SOTA Benchmark #4 / Duel 21 — Live Real `/nix/store` Multi-Hundred-MiB Toolchain
//! Closure Graduation & O(1) Composefs Materialization Duel:
//!
//! Auto-discovers a real large upstream `/nix/store` toolchain closure on the host
//! (preferring native `gcc-16.*` / `gcc-15.*` >= 100 MiB, or honoring
//! `MANTLE_SOTA_CLOSURE_ROOT`), stages an immutable ephemeral mirror inside
//! `tempfile::tempdir()` without ever mutating `/nix/store`, and measures three
//! real materialization paths head-to-head on that identical upstream closure:
//!
//! 1. **Path A — Nix-style Full Copy/Unpack Baseline:** recursive buffered byte-by-byte copy of
//!    every regular file, directory, and symlink with canonical `0444`/`0555` permissions.
//! 2. **Path B — Mantle L1 CoW `graduate_closure` (`VerifiedClosureGraduation`):** real parallel
//!    pure-Rust ELF64 `$ORIGIN`/prefix relocation, RUNPATH & `PT_INTERP` completeness verification,
//!    and zero-copy `FICLONE`/hardlink CoW staging while proving every source inode remains
//!    untouched.
//! 3. **Path C — Mantle L4 `O(1)` Composefs `fs-verity` Mount Plan (`VerifiedComposefsImage`):**
//!    builds a deterministic Linux EROFS v1 superblock + 4 KiB SHA-256/BLAKE3 Merkle trees over the
//!    real upstream closure, measures `build_o1_mount_plan` (`< 1 ms`, 0 files extracted, 0 bytes
//!    copied), and proves 1-bit tamper rejection across 4 KiB page, Aspen CAS blob, and binary
//!    EROFS superblock on a real upstream ELF64 binary.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::time::Instant;

use crunch_store::store_prefix::MANTLE_STORE_ROOT;
use mantle::closure_graduate::DEFAULT_MAX_CLOSURE_ENTRIES;
use mantle::closure_graduate::DiscoveredClosureGraph;
use mantle::closure_graduate::GraduateClosureRequest;
use mantle::closure_graduate::MAX_BPF_LSM_ALLOWLIST_DIGESTS;
use mantle::closure_graduate::default_worker_jobs;
use mantle::closure_graduate::discover_transitive_closure;
use mantle::closure_graduate::graduate_closure;
use mantle::composefs_store::COMPOSEFS_MANIFEST_SCHEMA;
use mantle::composefs_store::COMPOSEFS_MOUNT_PLAN_SCHEMA;
use mantle::composefs_store::COMPOSEFS_SUPERBLOCK_SCHEMA;
use mantle::composefs_store::EROFS_SUPER_MAGIC_V1;
use mantle::composefs_store::EROFS_SUPER_OFFSET_BYTES;
use mantle::composefs_store::FSVERITY_BLOCK_SIZE_BYTES;
use mantle::composefs_store::FsverityHashAlgorithm;
use mantle::composefs_store::build_composefs_closure_image;
use mantle::composefs_store::build_o1_mount_plan;
use mantle::composefs_store::compute_fsverity_merkle_tree;
use mantle::composefs_store::verify_composefs_manifest;
use mantle::composefs_store::verify_composefs_superblock_image;
use mantle::composefs_store::verify_entry_page_against_image;
use serde::Serialize;
use tempfile::TempDir;

const NIX_STORE_DIR: &str = "/nix/store";
const ENV_CLOSURE_ROOT: &str = "MANTLE_SOTA_CLOSURE_ROOT";
const COPY_BUF_BYTES: usize = 65_536;
const MAX_O1_MOUNT_PLAN_MS: f64 = 1.0;
const TARGET_LARGE_CLOSURE_BYTES: u64 = 100 * 1024 * 1024;
const TARGET_LARGE_CLOSURE_FILES: u64 = 200;
const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
const MIN_TAMPER_ELF_BYTES: u64 = 32 * 1024;
const MAX_TAMPER_ELF_BYTES: u64 = 16 * 1024 * 1024;
const MAX_CANDIDATES_PER_TIER: usize = 12;

struct UnlockOnDrop(PathBuf);

impl Drop for UnlockOnDrop {
    fn drop(&mut self) {
        unlock_writable_recursive(&self.0);
    }
}

#[derive(Debug, Eq, PartialEq)]
struct FileInodeStamp {
    ino: u64,
    mode: u32,
    size: u64,
    blake3: [u8; 32],
}

#[derive(Debug, Default)]
struct TreeStats {
    regular_files: u64,
    symlinks: u64,
    dirs: u64,
    total_bytes: u64,
}

#[derive(Debug)]
struct SelectedClosure {
    real_root_path: PathBuf,
    root_entry_name: String,
    graph: DiscoveredClosureGraph,
    total_bytes: u64,
    total_files: u64,
}

#[derive(Debug)]
struct RealElfProbe {
    rel_path: String,
    bytes: Vec<u8>,
}

#[derive(Debug, Serialize)]
struct Duel21Output {
    real_nix_closure_root: String,
    root_entry_name: String,
    closure_entries: usize,
    closure_entry_names: Vec<String>,
    closure_files: u64,
    closure_symlinks: u64,
    closure_dirs: u64,
    closure_bytes: u64,
    closure_mib: f64,
    nix_unpack_wall_ms: f64,
    nix_unpack_copied_bytes: u64,
    nix_unpack_files_written: u64,
    nix_unpack_dirs_created: u64,
    nix_unpack_symlinks_created: u64,
    cow_graduate_wall_ms: f64,
    cow_total_entries: usize,
    cow_graduated_count: usize,
    cow_elf_files_processed: usize,
    cow_elf_files_relocated: usize,
    cow_elf_files_verified: usize,
    cow_runpath_dirs_verified: usize,
    cow_interp_paths_verified: usize,
    cow_reflinked_files: u64,
    cow_hardlinked_files: u64,
    cow_copied_files: u64,
    cow_bytes_saved: u64,
    cow_bytes_saved_mib: f64,
    cow_bytes_saved_pct: f64,
    cow_speedup_vs_unpack: f64,
    cow_source_inodes_untouched: bool,
    composefs_image_build_ms: f64,
    composefs_mount_plan_ms: f64,
    composefs_speedup_vs_unpack: f64,
    composefs_indexed_file_count: u64,
    composefs_unique_cas_blob_count: u64,
    composefs_deduplicated_file_count: u64,
    composefs_extracted_file_count: u64,
    composefs_copied_bytes: u64,
    composefs_superblock_image_bytes: u64,
    composefs_fsverity_root_digest: String,
    tamper_probe_elf_rel_path: String,
    tamper_probe_elf_bytes: u64,
    composefs_tamper_1bit_page_rejected: bool,
    composefs_tamper_1bit_cas_blob_rejected: bool,
    composefs_tamper_1bit_superblock_rejected: bool,
    passed: bool,
}

#[cfg(unix)]
fn file_mode(meta: &fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o777
}

#[cfg(not(unix))]
fn file_mode(_meta: &fs::Metadata) -> u32 {
    0
}

#[cfg(unix)]
fn file_ino(meta: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    meta.ino()
}

#[cfg(not(unix))]
fn file_ino(_meta: &fs::Metadata) -> u64 {
    0
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("set_permissions");
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) {}

#[cfg(unix)]
fn create_symlink(target: &Path, link_path: &Path) {
    std::os::unix::fs::symlink(target, link_path).expect("create symlink");
}

#[cfg(not(unix))]
fn create_symlink(_target: &Path, _link_path: &Path) {}

fn unlock_writable_recursive(path: &Path) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_symlink() {
        return;
    }
    if meta.file_type().is_dir() {
        set_mode(path, 0o755);
        if let Ok(entries) = fs::read_dir(path) {
            for entry in entries.flatten() {
                unlock_writable_recursive(&entry.path());
            }
        }
    } else {
        set_mode(path, 0o644);
    }
}

fn is_valid_store_basename(name: &str) -> bool {
    let Some((hash, pkg)) = name.split_once('-') else {
        return false;
    };
    hash.len() == 32
        && hash.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && !pkg.is_empty()
        && !pkg.ends_with(".drv")
}

fn candidate_tier(pkg_name: &str, path: &Path) -> Option<u8> {
    let is_excluded_suffix = pkg_name.ends_with("-lib")
        || pkg_name.ends_with("-libgcc")
        || pkg_name.ends_with("-checksum")
        || pkg_name.ends_with("-debug")
        || pkg_name.ends_with("-man")
        || pkg_name.ends_with("-info")
        || pkg_name.ends_with("-dev")
        || pkg_name.ends_with("-doc")
        || pkg_name.ends_with("-wrapper")
        || pkg_name.contains("-source")
        || pkg_name.contains("-vendor")
        || pkg_name.contains("completions");
    if is_excluded_suffix {
        return None;
    }
    if pkg_name.starts_with("gcc-16.") && path.join("bin/gcc").is_file() {
        return Some(0);
    }
    if pkg_name.starts_with("gcc-15.") && path.join("bin/gcc").is_file() {
        return Some(1);
    }
    if (pkg_name.starts_with("gcc-14.") || pkg_name.starts_with("gcc-13.")) && path.join("bin/gcc").is_file() {
        return Some(2);
    }
    if (pkg_name.starts_with("bash-interactive-") || pkg_name.starts_with("ripgrep-") || pkg_name.starts_with("jq-"))
        && path.join("bin").is_dir()
    {
        return Some(3);
    }
    None
}

fn measure_tree_stats(root: &Path) -> TreeStats {
    let mut stats = TreeStats::default();
    let mut stack = vec![root.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(meta) = fs::symlink_metadata(&current) else {
            continue;
        };
        let ft = meta.file_type();
        if ft.is_symlink() {
            stats.symlinks += 1;
        } else if ft.is_dir() {
            stats.dirs += 1;
            if let Ok(entries) = fs::read_dir(&current) {
                for entry in entries.flatten() {
                    stack.push(entry.path());
                }
            }
        } else if ft.is_file() {
            stats.regular_files += 1;
            stats.total_bytes += meta.len();
        }
    }
    stats
}

fn try_discover_candidate(root_path: &Path, probe_dest: &Path) -> Option<SelectedClosure> {
    let root_entry_name = root_path.file_name()?.to_str()?.to_string();
    let roots = vec![root_path.to_path_buf()];
    let graph = discover_transitive_closure(&roots, probe_dest, &[], DEFAULT_MAX_CLOSURE_ENTRIES).ok()?;
    let mut total_bytes: u64 = 0;
    let mut total_files: u64 = 0;
    for node in graph.nodes.values() {
        let s = measure_tree_stats(&node.source_path);
        total_bytes += s.total_bytes;
        total_files += s.regular_files;
    }
    if total_files == 0 || total_bytes == 0 {
        return None;
    }
    Some(SelectedClosure {
        real_root_path: root_path.to_path_buf(),
        root_entry_name,
        graph,
        total_bytes,
        total_files,
    })
}

fn discover_real_nixpkgs_closure(probe_dest: &Path) -> SelectedClosure {
    if let Ok(explicit) = env::var(ENV_CLOSURE_ROOT) {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            let root_path = PathBuf::from(trimmed);
            return try_discover_candidate(&root_path, probe_dest).unwrap_or_else(|| {
                panic!("{ENV_CLOSURE_ROOT}='{trimmed}' could not be discovered as a valid store closure")
            });
        }
    }

    let nix_store = Path::new(NIX_STORE_DIR);
    assert!(nix_store.is_dir(), "real /nix/store directory must exist on host");

    let mut tiers: [Vec<PathBuf>; 4] = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
    let read_dir = fs::read_dir(nix_store).expect("read_dir /nix/store");
    for entry in read_dir.flatten() {
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        if !is_valid_store_basename(name_str) {
            continue;
        }
        let Some((_, pkg_name)) = name_str.split_once('-') else {
            continue;
        };
        let path = entry.path();
        if let Some(tier) = candidate_tier(pkg_name, &path) {
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_dir() {
                tiers[usize::from(tier)].push(path);
            }
        }
    }

    for tier_paths in &mut tiers {
        tier_paths.sort();
        let mut best_in_tier: Option<SelectedClosure> = None;
        for path in tier_paths.iter().take(MAX_CANDIDATES_PER_TIER) {
            let Some(candidate) = try_discover_candidate(path, probe_dest) else {
                continue;
            };
            let is_better = match &best_in_tier {
                None => true,
                Some(prev) => candidate.total_bytes > prev.total_bytes,
            };
            if is_better {
                best_in_tier = Some(candidate);
            }
        }
        if let Some(best) = best_in_tier {
            return best;
        }
    }

    panic!(
        "could not auto-discover a clean real upstream /nix/store closure; set {ENV_CLOSURE_ROOT}=/nix/store/<32>-<pkg>"
    );
}

struct CopyStats {
    files_written: u64,
    copied_bytes: u64,
    dirs_created: u64,
    symlinks_created: u64,
}

/// Explicit buffered byte-by-byte recursive copy + canonical `0444`/`0555` locking.
/// Deliberately avoids `fs::copy` so kernel copy-offload cannot silently turn a full
/// unpack baseline into a CoW clone.
fn copy_tree_buffered(src_root: &Path, dst_root: &Path) -> CopyStats {
    fs::create_dir_all(dst_root).expect("mkdir copy dest root");
    let mut stats = CopyStats {
        files_written: 0,
        copied_bytes: 0,
        dirs_created: 1,
        symlinks_created: 0,
    };
    let mut buf = vec![0u8; COPY_BUF_BYTES];
    let mut dirs_to_lock = Vec::new();
    copy_recursive_buffered(src_root, dst_root, &mut buf, &mut stats, &mut dirs_to_lock);
    for dir in dirs_to_lock.into_iter().rev() {
        set_mode(&dir, 0o555);
    }
    stats
}

fn copy_recursive_buffered(
    src_dir: &Path,
    dst_dir: &Path,
    buf: &mut [u8],
    stats: &mut CopyStats,
    dirs_to_lock: &mut Vec<PathBuf>,
) {
    let mut names: Vec<std::ffi::OsString> = fs::read_dir(src_dir)
        .expect("read_dir src")
        .map(|entry| entry.expect("dir entry").file_name())
        .collect();
    names.sort();

    for name in names {
        let src_child = src_dir.join(&name);
        let dst_child = dst_dir.join(&name);
        let meta = fs::symlink_metadata(&src_child).expect("lstat src");
        let ft = meta.file_type();
        if ft.is_symlink() {
            let target = fs::read_link(&src_child).expect("read_link");
            create_symlink(&target, &dst_child);
            stats.symlinks_created += 1;
        } else if ft.is_dir() {
            fs::create_dir(&dst_child).expect("create_dir dst");
            set_mode(&dst_child, 0o755);
            stats.dirs_created += 1;
            dirs_to_lock.push(dst_child.clone());
            copy_recursive_buffered(&src_child, &dst_child, buf, stats, dirs_to_lock);
        } else if ft.is_file() {
            copy_single_file_buffered(&src_child, &dst_child, &meta, buf, stats);
        }
    }
}

fn copy_single_file_buffered(
    src_file_path: &Path,
    dst_file_path: &Path,
    meta: &fs::Metadata,
    buf: &mut [u8],
    stats: &mut CopyStats,
) {
    let mut src_file = fs::File::open(src_file_path).expect("open src file");
    let mut dst_file = fs::File::create(dst_file_path).expect("create dst file");
    loop {
        let n = src_file.read(buf).expect("read src chunk");
        if n == 0 {
            break;
        }
        dst_file.write_all(&buf[..n]).expect("write dst chunk");
        stats.copied_bytes += u64::try_from(n).expect("chunk len fits u64");
    }
    drop(dst_file);
    let final_mode = if (file_mode(meta) & 0o111) != 0 { 0o555 } else { 0o444 };
    set_mode(dst_file_path, final_mode);
    stats.files_written += 1;
}

/// Stages an exact read-only mirror of the real `/nix/store` closure entries into an
/// ephemeral source store directory on the same filesystem as the test targets.
/// Never touches or mutates `/nix/store`.
fn stage_real_closure_mirror(graph: &DiscoveredClosureGraph, staged_store: &Path) -> TreeStats {
    fs::create_dir_all(staged_store).expect("create staged source store");
    let mut buf = vec![0u8; COPY_BUF_BYTES];
    let mut total = TreeStats::default();

    for entry_name in &graph.topological_entries {
        let node = graph.nodes.get(entry_name).expect("closure graph node");
        let dst_entry = staged_store.join(entry_name);
        let src_meta = fs::symlink_metadata(&node.source_path).expect("lstat real nix store entry");
        let mut copy_stats = CopyStats {
            files_written: 0,
            copied_bytes: 0,
            dirs_created: 0,
            symlinks_created: 0,
        };
        if src_meta.file_type().is_dir() {
            fs::create_dir(&dst_entry).expect("mkdir staged entry");
            set_mode(&dst_entry, 0o755);
            copy_stats.dirs_created += 1;
            let mut dirs_to_lock = vec![dst_entry.clone()];
            copy_recursive_buffered(&node.source_path, &dst_entry, &mut buf, &mut copy_stats, &mut dirs_to_lock);
            for dir in dirs_to_lock.into_iter().rev() {
                set_mode(&dir, 0o555);
            }
        } else if src_meta.file_type().is_file() {
            copy_single_file_buffered(&node.source_path, &dst_entry, &src_meta, &mut buf, &mut copy_stats);
        }
        total.regular_files += copy_stats.files_written;
        total.total_bytes += copy_stats.copied_bytes;
        total.dirs += copy_stats.dirs_created;
        total.symlinks += copy_stats.symlinks_created;
    }

    total
}

fn snapshot_regular_file_inodes(root: &Path) -> BTreeMap<PathBuf, FileInodeStamp> {
    let mut out = BTreeMap::new();
    snapshot_inodes_recursive(root, root, &mut out);
    out
}

fn snapshot_inodes_recursive(root: &Path, current: &Path, out: &mut BTreeMap<PathBuf, FileInodeStamp>) {
    let mut children: Vec<PathBuf> =
        fs::read_dir(current).expect("read_dir").map(|entry| entry.expect("dir entry").path()).collect();
    children.sort();
    for child in children {
        let meta = fs::symlink_metadata(&child).expect("lstat");
        let ft = meta.file_type();
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            snapshot_inodes_recursive(root, &child, out);
        } else if ft.is_file() {
            let rel = child.strip_prefix(root).expect("strip_prefix").to_path_buf();
            let bytes = fs::read(&child).expect("read source file for inode snapshot");
            let digest = *blake3::hash(&bytes).as_bytes();
            out.insert(rel, FileInodeStamp {
                ino: file_ino(&meta),
                mode: file_mode(&meta),
                size: meta.len(),
                blake3: digest,
            });
        }
    }
}

/// Builds a canonical `/mantle/store`-prefixed view of the graduated closure using
/// zero-copy hardlinks for regular files and retargeting any ephemeral `dest_store`
/// symlink prefixes to canonical `/mantle/store/`.
fn prepare_canonical_composefs_view(graduated_store: &Path, canonical_view: &Path) {
    fs::create_dir_all(canonical_view).expect("mkdir composefs canonical view");
    let grad_prefix = format!("{}/", graduated_store.to_string_lossy().trim_end_matches('/'));
    let canonical_prefix = format!("{MANTLE_STORE_ROOT}/");
    canonicalize_tree_recursive(graduated_store, canonical_view, &grad_prefix, &canonical_prefix);
}

fn canonicalize_tree_recursive(src_dir: &Path, dst_dir: &Path, grad_prefix: &str, canonical_prefix: &str) {
    let mut names: Vec<std::ffi::OsString> = fs::read_dir(src_dir)
        .expect("read_dir graduated")
        .map(|entry| entry.expect("dir entry").file_name())
        .collect();
    names.sort();

    for name in names {
        let src_child = src_dir.join(&name);
        let dst_child = dst_dir.join(&name);
        let meta = fs::symlink_metadata(&src_child).expect("lstat graduated");
        let ft = meta.file_type();
        if ft.is_symlink() {
            let raw_target = fs::read_link(&src_child).expect("read_link graduated");
            let rewritten = raw_target
                .to_str()
                .and_then(|s| s.strip_prefix(grad_prefix))
                .map(|rest| PathBuf::from(format!("{canonical_prefix}{rest}")))
                .unwrap_or(raw_target);
            create_symlink(&rewritten, &dst_child);
        } else if ft.is_dir() {
            fs::create_dir(&dst_child).expect("create_dir view");
            canonicalize_tree_recursive(&src_child, &dst_child, grad_prefix, canonical_prefix);
        } else if ft.is_file() {
            fs::hard_link(&src_child, &dst_child).expect("zero-copy hardlink into composefs view");
        }
    }
}

fn find_real_elf_probe(closure_view: &Path) -> RealElfProbe {
    let mut fallback: Option<(String, PathBuf, u64)> = None;
    let mut preferred: Option<(String, PathBuf, u64)> = None;
    let mut stack = vec![closure_view.to_path_buf()];

    while let Some(dir) = stack.pop() {
        let mut children: Vec<PathBuf> =
            fs::read_dir(&dir).expect("read_dir view").map(|e| e.expect("entry").path()).collect();
        children.sort();
        for child in children {
            let meta = fs::symlink_metadata(&child).expect("lstat view");
            let ft = meta.file_type();
            if ft.is_dir() {
                stack.push(child);
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            let size = meta.len();
            if size < MIN_TAMPER_ELF_BYTES {
                continue;
            }
            let Ok(mut f) = fs::File::open(&child) else {
                continue;
            };
            let mut magic = [0u8; 4];
            if f.read_exact(&mut magic).is_err() || magic != ELF_MAGIC {
                continue;
            }
            let rel = child.strip_prefix(closure_view).expect("strip_prefix").to_string_lossy().into_owned();
            if size <= MAX_TAMPER_ELF_BYTES && preferred.is_none() {
                preferred = Some((rel.clone(), child.clone(), size));
            }
            if fallback.is_none() {
                fallback = Some((rel, child, size));
            }
        }
    }

    let (rel_path, abs_path, _) = preferred
        .or(fallback)
        .expect("real upstream closure must contain at least one ELF64 binary >= 32 KiB");
    let bytes = fs::read(&abs_path).expect("read real upstream ELF probe");
    RealElfProbe { rel_path, bytes }
}

fn verify_three_layer_tamper_rejection(
    verified_image: &mantle::composefs_store::VerifiedComposefsImage,
    manifest_path: &Path,
    cas_dir: &Path,
    elf_probe: &RealElfProbe,
    sb_bytes: &[u8],
) -> (bool, bool, bool) {
    // (1) 1-bit flip in a 4 KiB fs-verity page of a REAL upstream ELF64 binary fails closed.
    let tree = compute_fsverity_merkle_tree(&elf_probe.bytes, FsverityHashAlgorithm::Sha256);
    assert!(tree.page_count >= 4, "real ELF probe must span >= 4 fs-verity pages");
    let target_page_idx: u64 = 3;
    let proof = tree.proof_for_page(target_page_idx).expect("proof for ELF page 3");
    let page_start = usize::try_from(target_page_idx).expect("fits usize") * FSVERITY_BLOCK_SIZE_BYTES;
    let page_end = (page_start + FSVERITY_BLOCK_SIZE_BYTES).min(elf_probe.bytes.len());
    let clean_page = &elf_probe.bytes[page_start..page_end];
    verify_entry_page_against_image(verified_image, &elf_probe.rel_path, clean_page, &proof)
        .expect("clean 4 KiB page of real upstream ELF verifies");

    let mut tampered_page = clean_page.to_vec();
    tampered_page[1024] ^= 0x01;
    let tamper_page_rejected =
        verify_entry_page_against_image(verified_image, &elf_probe.rel_path, &tampered_page, &proof).is_err();
    assert!(tamper_page_rejected, "1-bit flip in real upstream ELF 4 KiB page must fail closed");

    // (2) 1-bit flip in the on-disk Aspen CAS blob of the REAL upstream ELF fails closed.
    let probe_entry = verified_image
        .manifest()
        .entries
        .iter()
        .find(|entry| entry.rel_path == elf_probe.rel_path)
        .expect("real ELF entry present in manifest");
    let cas_blob_path = cas_dir.join(&probe_entry.cas_object_rel);
    let mut tampered_cas = elf_probe.bytes.clone();
    tampered_cas[(2 * FSVERITY_BLOCK_SIZE_BYTES) + 77] ^= 0x01;
    fs::remove_file(&cas_blob_path).expect("unlink clean CAS blob before tamper test");
    fs::write(&cas_blob_path, &tampered_cas).expect("write 1-bit tampered real ELF CAS blob");
    let cas_err = verify_composefs_manifest(manifest_path, cas_dir)
        .expect_err("1-bit flip in real upstream ELF CAS blob must fail closed");
    let tamper_cas_rejected = cas_err.message().contains("tampered CAS object");
    assert!(tamper_cas_rejected, "unexpected CAS tamper error: {}", cas_err.message());
    fs::write(&cas_blob_path, &elf_probe.bytes).expect("restore clean real ELF CAS blob");

    // (3) 1-bit flip in the binary .composefs.erofs superblock image fails closed.
    let sb_path = verified_image.superblock_image_path().to_path_buf();
    let mut tampered_sb = sb_bytes.to_vec();
    tampered_sb[FSVERITY_BLOCK_SIZE_BYTES + 16] ^= 0x01;
    fs::write(&sb_path, &tampered_sb).expect("write 1-bit tampered EROFS superblock image");
    let sb_err = verify_composefs_superblock_image(verified_image)
        .expect_err("1-bit flip in EROFS superblock image must fail closed");
    let tamper_sb_rejected = sb_err.message().contains("tampered EROFS superblock image");
    assert!(tamper_sb_rejected, "unexpected superblock tamper error: {}", sb_err.message());

    (tamper_page_rejected, tamper_cas_rejected, tamper_sb_rejected)
}

#[test]
fn duel_21_sota_real_nixpkgs_closure_graduation_and_composefs() {
    let tmp = TempDir::new().expect("create sota duel 21 tempdir");
    let _unlock_guard = UnlockOnDrop(tmp.path().to_path_buf());

    let probe_dest = tmp.path().join("probe-dest");
    let staged_source_store = tmp.path().join("staged-real-source-store");
    let nix_unpack_dest = tmp.path().join("nix-unpack-dest");
    let mantle_cow_dest = tmp.path().join("mantle-store-cow");
    let composefs_view_dir = tmp.path().join("composefs-canonical-view");
    let composefs_cas_dir = tmp.path().join("composefs-cas");
    let composefs_manifest_path = tmp.path().join("composefs-out/composefs-manifest.json");

    // 1. Discover a REAL large upstream /nix/store closure directly from /nix/store.
    let selected = discover_real_nixpkgs_closure(&probe_dest);
    let expected_entries = selected.graph.topological_entries.len();
    assert!(expected_entries >= 1, "discovered real closure must have >= 1 entry");

    let explicit_override = env::var(ENV_CLOSURE_ROOT).ok().filter(|v| !v.trim().is_empty()).is_some();
    if !explicit_override && selected.root_entry_name.contains("-gcc-") {
        assert!(
            selected.total_bytes >= TARGET_LARGE_CLOSURE_BYTES,
            "expected >= 100 MiB real GCC closure, got {} bytes",
            selected.total_bytes
        );
        assert!(
            selected.total_files >= TARGET_LARGE_CLOSURE_FILES,
            "expected >= 200 real upstream files, got {}",
            selected.total_files
        );
    }

    // Stage an exact read-only mirror inside tempdir (never mutating /nix/store).
    let staged_stats = stage_real_closure_mirror(&selected.graph, &staged_source_store);
    assert_eq!(staged_stats.regular_files, selected.total_files);
    assert_eq!(staged_stats.total_bytes, selected.total_bytes);

    // -----------------------------------------------------------------------
    // Path A: Nix-style Full Copy/Unpack Baseline
    // -----------------------------------------------------------------------
    let unpack_start = Instant::now();
    let unpack_stats = copy_tree_buffered(&staged_source_store, &nix_unpack_dest);
    let nix_unpack_wall_ms = unpack_start.elapsed().as_secs_f64() * 1_000.0;

    assert_eq!(unpack_stats.files_written, staged_stats.regular_files);
    assert_eq!(unpack_stats.copied_bytes, staged_stats.total_bytes);
    assert_eq!(unpack_stats.symlinks_created, staged_stats.symlinks);

    // -----------------------------------------------------------------------
    // Path B: Mantle L1 CoW `graduate_closure` (VerifiedClosureGraduation)
    // -----------------------------------------------------------------------
    let source_inodes_before = snapshot_regular_file_inodes(&staged_source_store);
    assert_eq!(u64::try_from(source_inodes_before.len()).expect("len fits u64"), staged_stats.regular_files);

    let staged_root_path = staged_source_store.join(&selected.root_entry_name);
    let root_paths = vec![staged_root_path];
    let grad_req = GraduateClosureRequest {
        root_paths: &root_paths,
        dest_store: &mantle_cow_dest,
        extra_source_stores: &[],
        provenance: None,
        allowlist_out: None,
        max_entries: DEFAULT_MAX_CLOSURE_ENTRIES,
        max_jobs: default_worker_jobs(),
        max_allowlist_digests: MAX_BPF_LSM_ALLOWLIST_DIGESTS,
    };

    let cow_start = Instant::now();
    let graduated = graduate_closure(&grad_req).expect("L1 CoW graduate_closure must succeed on real closure");
    let cow_graduate_wall_ms = cow_start.elapsed().as_secs_f64() * 1_000.0;

    let source_inodes_after = snapshot_regular_file_inodes(&staged_source_store);
    let cow_source_inodes_untouched = source_inodes_before == source_inodes_after;
    assert!(cow_source_inodes_untouched, "source inodes must remain completely untouched by L1 CoW graduation");
    assert_eq!(graduated.total_entries(), expected_entries);
    assert_eq!(graduated.graduated_count(), expected_entries);
    assert_eq!(graduated.skipped_existing_count(), 0);
    assert!(graduated.elf_files_verified() > 0, "expected real upstream ELF64 binaries to be verified");

    let cow_elf_files_processed: usize =
        graduated.graduated_entries().iter().map(|e| e.receipt.elf_files_processed).sum();
    let cow_elf_files_relocated: usize =
        graduated.graduated_entries().iter().map(|e| e.receipt.elf_files_relocated).sum();
    assert!(cow_elf_files_relocated > 0, "expected real upstream ELF64 binaries to be relocated");
    assert!(
        graduated.reflinked_files() + graduated.hardlinked_files() > 0,
        "expected zero-copy CoW reflinked or hardlinked files on real upstream closure"
    );
    assert!(graduated.cow_bytes_saved() > 0, "expected positive CoW bytes saved on real upstream closure");

    // -----------------------------------------------------------------------
    // Path C: Mantle L4 O(1) Composefs fs-verity EROFS + Mount Plan
    // -----------------------------------------------------------------------
    prepare_canonical_composefs_view(&mantle_cow_dest, &composefs_view_dir);

    let image_build_start = Instant::now();
    let verified_image = build_composefs_closure_image(
        &composefs_view_dir,
        MANTLE_STORE_ROOT,
        &composefs_cas_dir,
        &composefs_manifest_path,
    )
    .expect("L4 build_composefs_closure_image must succeed on real graduated closure");
    let composefs_image_build_ms = image_build_start.elapsed().as_secs_f64() * 1_000.0;

    assert_eq!(verified_image.manifest().schema, COMPOSEFS_MANIFEST_SCHEMA);
    assert_eq!(verified_image.superblock_descriptor().schema, COMPOSEFS_SUPERBLOCK_SCHEMA);
    assert_eq!(verified_image.verified_file_count(), staged_stats.regular_files);

    let sb_bytes = fs::read(verified_image.superblock_image_path()).expect("read EROFS superblock image");
    assert_eq!(sb_bytes.len() % FSVERITY_BLOCK_SIZE_BYTES, 0);
    let erofs_magic = u32::from_le_bytes(
        sb_bytes[EROFS_SUPER_OFFSET_BYTES..EROFS_SUPER_OFFSET_BYTES + 4]
            .try_into()
            .expect("4-byte EROFS magic"),
    );
    assert_eq!(erofs_magic, EROFS_SUPER_MAGIC_V1);
    verify_composefs_superblock_image(&verified_image).expect("superblock image verifies");

    let mountpoint = Path::new("/run/mantle/generations/sota-duel-21-nixpkgs");
    let mount_plan_start = Instant::now();
    let mount_plan =
        build_o1_mount_plan(&verified_image, &composefs_cas_dir, mountpoint).expect("build_o1_mount_plan must succeed");
    let composefs_mount_plan_ms = mount_plan_start.elapsed().as_secs_f64() * 1_000.0;

    assert_eq!(mount_plan.schema, COMPOSEFS_MOUNT_PLAN_SCHEMA);
    assert_eq!(mount_plan.filesystem_type, "composefs");
    assert_eq!(mount_plan.overlay_driver, "overlay");
    assert_eq!(mount_plan.store_prefix, MANTLE_STORE_ROOT);
    assert_eq!(mount_plan.indexed_file_count, staged_stats.regular_files);
    assert_eq!(mount_plan.extracted_file_count, 0);
    assert_eq!(mount_plan.copied_bytes, 0);
    assert!(mount_plan.mount_options_string.contains("verity=require,ro,nosuid,nodev"));
    assert!(
        composefs_mount_plan_ms < MAX_O1_MOUNT_PLAN_MS,
        "O(1) composefs mount plan exceeded {MAX_O1_MOUNT_PLAN_MS} ms target: {composefs_mount_plan_ms:.4} ms"
    );

    // Security proof: 1-bit tamper rejection on a REAL upstream ELF64 binary.
    let elf_probe = find_real_elf_probe(&composefs_view_dir);
    let (tamper_page_rejected, tamper_cas_rejected, tamper_sb_rejected) = verify_three_layer_tamper_rejection(
        &verified_image,
        &composefs_manifest_path,
        &composefs_cas_dir,
        &elf_probe,
        &sb_bytes,
    );

    let closure_mib = (staged_stats.total_bytes as f64) / (1024.0 * 1024.0);
    let cow_bytes_saved_mib = (graduated.cow_bytes_saved() as f64) / (1024.0 * 1024.0);
    let cow_bytes_saved_pct = (graduated.cow_bytes_saved() as f64 / staged_stats.total_bytes as f64) * 100.0;
    let cow_speedup_vs_unpack = nix_unpack_wall_ms / cow_graduate_wall_ms.max(0.0001);
    let composefs_speedup_vs_unpack = nix_unpack_wall_ms / composefs_mount_plan_ms.max(0.0001);

    let output = Duel21Output {
        real_nix_closure_root: selected.real_root_path.display().to_string(),
        root_entry_name: selected.root_entry_name,
        closure_entries: expected_entries,
        closure_entry_names: selected.graph.topological_entries,
        closure_files: staged_stats.regular_files,
        closure_symlinks: staged_stats.symlinks,
        closure_dirs: staged_stats.dirs,
        closure_bytes: staged_stats.total_bytes,
        closure_mib,
        nix_unpack_wall_ms,
        nix_unpack_copied_bytes: unpack_stats.copied_bytes,
        nix_unpack_files_written: unpack_stats.files_written,
        nix_unpack_dirs_created: unpack_stats.dirs_created,
        nix_unpack_symlinks_created: unpack_stats.symlinks_created,
        cow_graduate_wall_ms,
        cow_total_entries: graduated.total_entries(),
        cow_graduated_count: graduated.graduated_count(),
        cow_elf_files_processed,
        cow_elf_files_relocated,
        cow_elf_files_verified: graduated.elf_files_verified(),
        cow_runpath_dirs_verified: graduated.runpath_dirs_verified(),
        cow_interp_paths_verified: graduated.interp_paths_verified(),
        cow_reflinked_files: graduated.reflinked_files(),
        cow_hardlinked_files: graduated.hardlinked_files(),
        cow_copied_files: graduated.copied_files(),
        cow_bytes_saved: graduated.cow_bytes_saved(),
        cow_bytes_saved_mib,
        cow_bytes_saved_pct,
        cow_speedup_vs_unpack,
        cow_source_inodes_untouched,
        composefs_image_build_ms,
        composefs_mount_plan_ms,
        composefs_speedup_vs_unpack,
        composefs_indexed_file_count: mount_plan.indexed_file_count,
        composefs_unique_cas_blob_count: mount_plan.unique_cas_blob_count,
        composefs_deduplicated_file_count: verified_image.deduplicated_file_count(),
        composefs_extracted_file_count: mount_plan.extracted_file_count,
        composefs_copied_bytes: mount_plan.copied_bytes,
        composefs_superblock_image_bytes: verified_image.superblock_descriptor().image_size_bytes,
        composefs_fsverity_root_digest: mount_plan.fsverity_root_digest,
        tamper_probe_elf_rel_path: elf_probe.rel_path,
        tamper_probe_elf_bytes: u64::try_from(elf_probe.bytes.len()).expect("len fits u64"),
        composefs_tamper_1bit_page_rejected: tamper_page_rejected,
        composefs_tamper_1bit_cas_blob_rejected: tamper_cas_rejected,
        composefs_tamper_1bit_superblock_rejected: tamper_sb_rejected,
        passed: true,
    };

    let json_line = serde_json::to_string(&output).expect("serialize DUEL_21_JSON");
    println!("DUEL_21_JSON:{json_line}");
}
