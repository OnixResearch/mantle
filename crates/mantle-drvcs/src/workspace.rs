//! Capability-rooted workspace loading and materialization over `cap_std::fs::Dir`.

use std::io::Read;
use std::io::Write;

use cap_std::fs::Dir;
use mantle_drvcs_core::DrvcsError;
use mantle_drvcs_core::MAX_FILE_BYTES;
use mantle_drvcs_core::MAX_TREE_FILES;
use mantle_drvcs_core::TreeSnapshot;
use mantle_drvcs_core::validate_repo_path;

use crate::error::DrvcsShellError;

/// Default maximum directory nesting depth below the workspace root.
pub const DEFAULT_MAX_DEPTH: usize = 32;

/// Hard upper bound on directory nesting depth regardless of caller configuration.
pub const MAX_ALLOWED_DEPTH: usize = 64;

/// Hard upper bound on total directories visited during a single workspace scan.
pub const MAX_VISITED_DIRS: usize = 65_536;

/// Hard upper bound on entries read from a single directory before failing closed.
pub const MAX_ENTRIES_PER_DIR: usize = 65_536;

/// Default directory names skipped during workspace loading (at any depth).
pub const DEFAULT_IGNORED_DIRS: &[&str] = &[".git", ".jj", "target", "node_modules", ".direnv", ".mantle"];

/// Bounded options governing deterministic workspace tree loading.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LoadOptions {
    /// Directory names skipped at top level or any nested depth.
    pub ignored_dirs: Vec<String>,
    /// Maximum subdirectory nesting depth (default `32`, hard-capped at `64`).
    pub max_depth: usize,
    /// Maximum number of regular files loaded (default `MAX_TREE_FILES`, hard-capped at
    /// `MAX_TREE_FILES`).
    pub max_files: usize,
    /// Maximum size in bytes per regular file (default `MAX_FILE_BYTES`, hard-capped at
    /// `MAX_FILE_BYTES`).
    pub max_file_bytes: usize,
    /// When `false` (default), encountering any symlink fails closed with
    /// [`DrvcsShellError::SymlinkRejected`]. When `true`, symlinks are skipped
    /// without ever being followed.
    pub allow_symlinks: bool,
}

impl Default for LoadOptions {
    fn default() -> Self {
        Self {
            ignored_dirs: DEFAULT_IGNORED_DIRS.iter().map(|name| (*name).to_string()).collect(),
            max_depth: DEFAULT_MAX_DEPTH,
            max_files: MAX_TREE_FILES,
            max_file_bytes: MAX_FILE_BYTES,
            allow_symlinks: false,
        }
    }
}

struct DirCursor {
    rel_prefix: String,
    depth: usize,
    entries: Vec<String>,
    next_idx: usize,
}

/// Deterministically load a [`TreeSnapshot`] from a capability-rooted directory handle.
///
/// Traverses directories in lexicographical pre-order using an explicit iterative stack
/// (zero recursion), inspects every entry with `symlink_metadata` (never following
/// symlinks), rejects symlinks fail-closed unless `opts.allow_symlinks` is set (in which
/// case symlinks are skipped, never followed), skips configured ignored directory names,
/// rejects non-regular/non-directory entry types (FIFOs, sockets, devices), enforces
/// `max_depth` and `max_files`, and reads regular files using bounded `Read::take` so
/// oversized files are rejected without loading them into RAM.
pub fn load_tree_from_dir(root: &Dir, opts: &LoadOptions) -> Result<TreeSnapshot, DrvcsShellError> {
    let effective_max_depth = opts.max_depth.min(MAX_ALLOWED_DEPTH);
    let effective_max_files = opts.max_files.min(MAX_TREE_FILES);
    let effective_max_file_bytes = opts.max_file_bytes.min(MAX_FILE_BYTES);

    let root_entries = read_sorted_entry_names(root, "")?;
    let mut stack = Vec::with_capacity(effective_max_depth.saturating_add(1));
    stack.push(DirCursor {
        rel_prefix: String::new(),
        depth: 0,
        entries: root_entries,
        next_idx: 0,
    });

    let mut visited_dirs: usize = 1;
    let mut tree = TreeSnapshot::new();

    while let Some(frame) = stack.last_mut() {
        let Some(name) = frame.entries.get(frame.next_idx).cloned() else {
            let _ = stack.pop();
            continue;
        };
        frame.next_idx = frame.next_idx.saturating_add(1);

        let rel_path = join_repo_path(&frame.rel_prefix, &name);
        let current_depth = frame.depth;

        let metadata = root.symlink_metadata(&rel_path).map_err(|source| DrvcsShellError::io(&rel_path, source))?;
        let file_type = metadata.file_type();

        if file_type.is_symlink() {
            if opts.allow_symlinks {
                continue;
            }
            return Err(DrvcsShellError::SymlinkRejected { path: rel_path });
        }

        if file_type.is_dir() {
            if is_ignored_dir(&name, &opts.ignored_dirs) {
                continue;
            }
            let next_depth = current_depth.saturating_add(1);
            if next_depth > effective_max_depth {
                return Err(DrvcsShellError::DepthExceeded {
                    path: rel_path,
                    depth: next_depth,
                    max_depth: effective_max_depth,
                });
            }
            visited_dirs = visited_dirs.saturating_add(1);
            if visited_dirs > MAX_VISITED_DIRS {
                return Err(DrvcsShellError::TooManyDirectories { max: MAX_VISITED_DIRS });
            }

            let child_dir = root.open_dir(&rel_path).map_err(|source| DrvcsShellError::io(&rel_path, source))?;
            let child_entries = read_sorted_entry_names(&child_dir, &rel_path)?;
            stack.push(DirCursor {
                rel_prefix: rel_path,
                depth: next_depth,
                entries: child_entries,
                next_idx: 0,
            });
            continue;
        }

        if !file_type.is_file() {
            return Err(DrvcsShellError::UnsupportedEntryType { path: rel_path });
        }

        validate_repo_path(&rel_path)?;

        if tree.len() >= effective_max_files {
            return Err(DrvcsShellError::Core(DrvcsError::TreeTooManyFiles {
                count: tree.len().saturating_add(1),
                max: effective_max_files,
            }));
        }

        let bytes = read_bounded_regular_file(root, &rel_path, metadata.len(), effective_max_file_bytes)?;
        tree.insert(rel_path, bytes)?;
    }

    tree.validate()?;
    Ok(tree)
}

/// Materialize a validated [`TreeSnapshot`] cleanly inside a capability-rooted directory.
///
/// Validates `tree.validate()?`, verifies every path with [`validate_repo_path`], refuses
/// to traverse or overwrite any existing symlink or non-directory/non-file entry, creates
/// parent directories via `cap_std::fs::Dir::create_dir_all`, and writes every file's
/// exact bytes inside `root`.
pub fn materialize_tree_to_dir(root: &Dir, tree: &TreeSnapshot) -> Result<(), DrvcsShellError> {
    tree.validate()?;

    for (path, content) in tree.files() {
        validate_repo_path(path)?;
        ensure_parent_dirs_no_symlinks(root, path)?;
        check_target_leaf_no_symlink(root, path)?;

        let mut file = root.create(path).map_err(|source| DrvcsShellError::io(path, source))?;
        let opened_meta = file.metadata().map_err(|source| DrvcsShellError::io(path, source))?;
        if !opened_meta.is_file() {
            return Err(DrvcsShellError::UnsupportedEntryType { path: path.clone() });
        }
        file.write_all(content).map_err(|source| DrvcsShellError::io(path, source))?;
        file.flush().map_err(|source| DrvcsShellError::io(path, source))?;
    }

    Ok(())
}

/// Read a single regular file inside `dir` with strict symlink rejection and a hard byte cap.
///
/// Rejects symlinks fail-closed, rejects non-regular entry types, and bounds reads with
/// `Read::take((max_bytes as u64).saturating_add(1))` so oversized inputs are never loaded
/// into memory.
pub fn read_bounded_file(dir: &Dir, rel_path: &str, max_bytes: usize) -> Result<Vec<u8>, DrvcsShellError> {
    let metadata = dir.symlink_metadata(rel_path).map_err(|source| DrvcsShellError::io(rel_path, source))?;
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        return Err(DrvcsShellError::SymlinkRejected {
            path: rel_path.to_string(),
        });
    }
    if !file_type.is_file() {
        return Err(DrvcsShellError::UnsupportedEntryType {
            path: rel_path.to_string(),
        });
    }
    read_bounded_regular_file(dir, rel_path, metadata.len(), max_bytes)
}

fn read_bounded_regular_file(
    dir: &Dir,
    rel_path: &str,
    observed_len: u64,
    max_bytes: usize,
) -> Result<Vec<u8>, DrvcsShellError> {
    let max_bytes_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    if observed_len > max_bytes_u64 {
        return Err(DrvcsShellError::FileTooLarge {
            path: rel_path.to_string(),
            max_bytes,
        });
    }

    let file = dir.open(rel_path).map_err(|source| DrvcsShellError::io(rel_path, source))?;
    let opened_meta = file.metadata().map_err(|source| DrvcsShellError::io(rel_path, source))?;
    if !opened_meta.is_file() {
        return Err(DrvcsShellError::UnsupportedEntryType {
            path: rel_path.to_string(),
        });
    }
    if opened_meta.len() > max_bytes_u64 {
        return Err(DrvcsShellError::FileTooLarge {
            path: rel_path.to_string(),
            max_bytes,
        });
    }

    let read_limit = max_bytes_u64.saturating_add(1);
    let initial_cap = usize::try_from(opened_meta.len()).unwrap_or(0).min(max_bytes);
    let mut buf = Vec::with_capacity(initial_cap);
    let mut limited = file.take(read_limit);
    limited.read_to_end(&mut buf).map_err(|source| DrvcsShellError::io(rel_path, source))?;

    if buf.len() > max_bytes {
        return Err(DrvcsShellError::FileTooLarge {
            path: rel_path.to_string(),
            max_bytes,
        });
    }
    Ok(buf)
}

fn read_sorted_entry_names(dir: &Dir, rel_prefix: &str) -> Result<Vec<String>, DrvcsShellError> {
    let context = if rel_prefix.is_empty() { "." } else { rel_prefix };
    let read_dir = dir.entries().map_err(|source| DrvcsShellError::io(context, source))?;
    let mut names = Vec::new();
    for entry_res in read_dir {
        if names.len() >= MAX_ENTRIES_PER_DIR {
            return Err(DrvcsShellError::Core(DrvcsError::TreeTooManyFiles {
                count: names.len().saturating_add(1),
                max: MAX_ENTRIES_PER_DIR,
            }));
        }
        let entry = entry_res.map_err(|source| DrvcsShellError::io(context, source))?;
        let raw_name = entry.file_name();
        let name = raw_name.into_string().map_err(|os_name| {
            DrvcsShellError::Core(DrvcsError::InvalidPath {
                path: join_repo_path(rel_prefix, &os_name.to_string_lossy()),
                reason: "directory entry name is not valid UTF-8".to_string(),
            })
        })?;
        names.push(name);
    }
    names.sort();
    Ok(names)
}

fn ensure_parent_dirs_no_symlinks(root: &Dir, repo_path: &str) -> Result<(), DrvcsShellError> {
    let Some((parent_dir, _leaf)) = repo_path.rsplit_once('/') else {
        return Ok(());
    };

    let mut prefix = String::with_capacity(parent_dir.len());
    for segment in parent_dir.split('/') {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(segment);
        match root.symlink_metadata(&prefix) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(DrvcsShellError::SymlinkRejected { path: prefix });
                }
                if !meta.file_type().is_dir() {
                    return Err(DrvcsShellError::UnsupportedEntryType { path: prefix });
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                break;
            }
            Err(err) => {
                return Err(DrvcsShellError::io(&prefix, err));
            }
        }
    }

    root.create_dir_all(parent_dir).map_err(|source| DrvcsShellError::io(parent_dir, source))
}

fn check_target_leaf_no_symlink(root: &Dir, repo_path: &str) -> Result<(), DrvcsShellError> {
    match root.symlink_metadata(repo_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(DrvcsShellError::SymlinkRejected {
                    path: repo_path.to_string(),
                });
            }
            if !meta.file_type().is_file() {
                return Err(DrvcsShellError::UnsupportedEntryType {
                    path: repo_path.to_string(),
                });
            }
            Ok(())
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(DrvcsShellError::io(repo_path, err)),
    }
}

fn join_repo_path(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}/{name}")
    }
}

fn is_ignored_dir(name: &str, ignored_dirs: &[String]) -> bool {
    ignored_dirs.iter().any(|ignored| ignored == name)
}
