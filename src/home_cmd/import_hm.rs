//! Home Manager off-ramp (`mantle home import-hm`): safe generation walk, 3-tier classification,
//! and atomic Nickel/JSON manifest rendering.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;

use mantle_application_contract::OutputFormat;
use mantle_home_core::FileOwnershipMode;
use mantle_home_core::HM_IMPORT_MAX_FILE_BYTES;
use mantle_home_core::HM_IMPORT_MAX_STORE_ASSET_BYTES;
use mantle_home_core::HmEntryDisposition;
use mantle_home_core::HmImportSummary;
use mantle_home_core::HmImportedFile;
use mantle_home_core::HmSkipReason;
use mantle_home_core::HmSkippedEntry;
use mantle_home_core::HomeManifest;
use mantle_home_core::INLINE_STORE_FILE_THRESHOLD_BYTES;
use mantle_home_core::build_imported_manifest;
use mantle_home_core::classify_hm_entry;
use mantle_home_core::contains_plaintext_secret_marker_bytes;
use mantle_home_core::content_blake3;
use mantle_home_core::is_store_backed_path;
use mantle_home_core::is_systemd_drop_in_dir;
use mantle_home_core::is_systemd_wants_dir;
use mantle_home_core::render_manifest_nickel;
use serde::Serialize;

use crate::cli::args::HomeImportFormat;
use crate::cli::current_dir_or_error;
use crate::errors::RunError;
use crate::home_cmd::manifest_io::StreamSecretScanOutcome;
use crate::home_cmd::manifest_io::hash_file_blake3_and_scan_secrets;
use crate::home_cmd::manifest_io::metadata_mode;
use crate::home_cmd::manifest_io::open_regular_file_nonblocking;
use crate::home_cmd::manifest_io::resolve_home_dir;
use crate::home_cmd::manifest_io::validate_cli_path;
use crate::home_cmd::storage::atomic_write_bytes;

pub(super) const HOME_IMPORT_SCHEMA: &str = "mantle.home-import.v1";

const MAX_WALK_DEPTH: usize = 32;
const MAX_WALK_ENTRIES: usize = 32_768;
const OUTPUT_FILE_MODE: u32 = 0o600;
const ALLOWED_STORE_ROOTS: &[&str] = &["/nix/store", "/mantle/store"];
const AUTO_DISCOVERY_RELATIVE_PATHS: &[&str] = &[
    ".local/state/onixos/home-manager/current-generation",
    ".local/state/home-manager/gcroots/current-home",
];

/// CLI options for `mantle home import-hm`.
pub(super) struct ImportHmOpts<'a> {
    pub(super) generation_dir: Option<&'a Path>,
    pub(super) user: Option<&'a str>,
    pub(super) out_path: Option<&'a Path>,
    pub(super) format: HomeImportFormat,
    pub(super) output_format: OutputFormat,
}

#[derive(Serialize)]
struct ImportHmJsonPayload<'a> {
    schema: &'static str,
    generation_dir: String,
    format: &'static str,
    summary: HmImportSummary,
    skipped: &'a [HmSkippedEntry],
    manifest_blake3: String,
    out_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    manifest: Option<&'a HomeManifest>,
}

enum WalkFrame {
    EnterDir {
        dir_path: PathBuf,
        canon_path: PathBuf,
        rel_prefix: String,
        depth: usize,
    },
    LeaveDir {
        canon_path: PathBuf,
    },
}

struct WalkAccum {
    files: Vec<HmImportedFile>,
    skipped: Vec<HmSkippedEntry>,
    ancestors: BTreeSet<PathBuf>,
    seen_entries: usize,
}

/// Execute `mantle home import-hm`.
pub(super) fn run_import_hm(opts: &ImportHmOpts<'_>) -> Result<(), RunError> {
    let user = resolve_import_user(opts.user)?;
    let gen_dir = resolve_generation_dir(opts.generation_dir)?;
    let walk = walk_home_files(&gen_dir)?;

    let mut build = build_imported_manifest(&user, &walk.files, &BTreeMap::new())
        .map_err(|err| RunError::Eval(format!("building imported home manifest: {err}")))?;
    for entry in walk.skipped {
        build.summary.record_skip(entry.reason);
        build.skipped.push(entry);
    }
    build.skipped.sort_by(|a, b| a.rel_path.cmp(&b.rel_path));

    let manifest_blake3 = build.manifest.canonical_blake3();
    let rendered = render_output_text(&build.manifest, opts.format)?;
    let written_path = write_optional_output(opts.out_path, rendered.as_bytes())?;

    if opts.output_format == OutputFormat::Json {
        let payload = ImportHmJsonPayload {
            schema: HOME_IMPORT_SCHEMA,
            generation_dir: gen_dir.display().to_string(),
            format: format_label(opts.format),
            summary: build.summary,
            skipped: &build.skipped,
            manifest_blake3,
            out_path: written_path.as_ref().map(|p| p.display().to_string()),
            manifest: if written_path.is_none() {
                Some(&build.manifest)
            } else {
                None
            },
        };
        let json_text = serde_json::to_string_pretty(&payload)
            .map_err(|err| RunError::Internal(format!("mantle home import-hm: serializing JSON: {err}")))?;
        println!("{json_text}");
        return Ok(());
    }

    if let Some(dest) = written_path {
        let short = manifest_blake3.get(..12).unwrap_or(manifest_blake3.as_str());
        println!(
            "mantle home import-hm: wrote {} (format={}, blake3:{short}, immutable={}, reactive={}, seeded={}, user_units={}, skipped={}, skipped_secrets={})",
            dest.display(),
            format_label(opts.format),
            build.summary.immutable_count,
            build.summary.reactive_count,
            build.summary.seeded_count,
            build.summary.user_units_count,
            build.summary.skipped_count,
            build.summary.skipped_secrets_count,
        );
        return Ok(());
    }

    print!("{rendered}");
    Ok(())
}

fn resolve_import_user(explicit_user: Option<&str>) -> Result<String, RunError> {
    if let Some(user) = explicit_user {
        if user.trim().is_empty() {
            return Err(RunError::Eval("--user must not be empty".to_string()));
        }
        return Ok(user.to_string());
    }
    let env_user = std::env::var("USER")
        .ok()
        .filter(|val| !val.trim().is_empty())
        .ok_or_else(|| RunError::Eval("cannot determine user: pass --user or set $USER".to_string()))?;
    Ok(env_user)
}

fn resolve_generation_dir(explicit: Option<&Path>) -> Result<PathBuf, RunError> {
    if let Some(raw) = explicit {
        validate_cli_path(raw, "generation_dir")?;
        let resolved = if raw.is_absolute() {
            raw.to_path_buf()
        } else {
            current_dir_or_error()?.join(raw)
        };
        let meta = fs::metadata(&resolved).map_err(|err| {
            RunError::Eval(format!(
                "Home Manager generation directory '{}' does not exist or cannot be read: {err}",
                resolved.display()
            ))
        })?;
        if !meta.is_dir() {
            return Err(RunError::Eval(format!(
                "Home Manager generation path '{}' is not a directory",
                resolved.display()
            )));
        }
        return Ok(resolved);
    }

    let home_dir = resolve_home_dir(None, None)?;
    for rel in AUTO_DISCOVERY_RELATIVE_PATHS {
        let candidate = home_dir.join(rel);
        if fs::metadata(&candidate).is_ok_and(|meta| meta.is_dir()) {
            return Ok(candidate);
        }
    }
    Err(RunError::Eval(format!(
        "could not auto-discover a Home Manager generation under '{}' (checked {}); pass GENERATION_DIR explicitly",
        home_dir.display(),
        AUTO_DISCOVERY_RELATIVE_PATHS.join(", ")
    )))
}

fn walk_home_files(gen_dir: &Path) -> Result<WalkAccum, RunError> {
    let gen_root = fs::canonicalize(gen_dir)
        .map_err(|err| RunError::Eval(format!("resolving Home Manager generation '{}': {err}", gen_dir.display())))?;
    let home_files_raw = gen_root.join("home-files");
    let home_files_meta = fs::metadata(&home_files_raw).map_err(|err| {
        RunError::Eval(format!(
            "Home Manager generation '{}' is missing 'home-files' directory: {err}",
            gen_dir.display()
        ))
    })?;
    if !home_files_meta.is_dir() {
        return Err(RunError::Eval(format!("Home Manager '{}' is not a directory", home_files_raw.display())));
    }
    let home_files_root = fs::canonicalize(&home_files_raw)
        .map_err(|err| RunError::Eval(format!("resolving '{}': {err}", home_files_raw.display())))?;

    let mut allowed_roots = build_allowed_roots(&gen_root, &home_files_root);
    if !is_within_allowed_roots(&home_files_root, &allowed_roots) {
        return Err(RunError::Eval(format!(
            "refusing to traverse 'home-files' symlink escaping generation root and store: '{}'",
            home_files_root.display()
        )));
    }
    allowed_roots.push(home_files_root.clone());

    let mut accum = WalkAccum {
        files: Vec::new(),
        skipped: Vec::new(),
        ancestors: BTreeSet::new(),
        seen_entries: 0,
    };

    let mut stack: Vec<WalkFrame> = vec![WalkFrame::EnterDir {
        dir_path: home_files_root.clone(),
        canon_path: home_files_root,
        rel_prefix: String::new(),
        depth: 0,
    }];
    while let Some(frame) = stack.pop() {
        match frame {
            WalkFrame::LeaveDir { canon_path } => {
                accum.ancestors.remove(&canon_path);
            }
            WalkFrame::EnterDir {
                dir_path,
                canon_path,
                rel_prefix,
                depth,
            } => {
                if depth > MAX_WALK_DEPTH {
                    accum.skipped.push(HmSkippedEntry {
                        rel_path: rel_prefix,
                        reason: HmSkipReason::InvalidPath,
                    });
                    continue;
                }
                if !accum.ancestors.insert(canon_path.clone()) {
                    accum.skipped.push(HmSkippedEntry {
                        rel_path: rel_prefix,
                        reason: HmSkipReason::SymlinkEscape,
                    });
                    continue;
                }
                stack.push(WalkFrame::LeaveDir { canon_path });

                let entries = read_sorted_dir_entries(&dir_path)?;
                let mut child_dirs = Vec::new();
                for (file_name, child_path) in entries {
                    accum.seen_entries = accum.seen_entries.saturating_add(1);
                    if accum.seen_entries > MAX_WALK_ENTRIES {
                        return Err(RunError::Eval(format!(
                            "Home Manager generation exceeds maximum scan budget of {MAX_WALK_ENTRIES} entries"
                        )));
                    }
                    let Some(name_str) = file_name.to_str() else {
                        let lossy_rel = join_rel_path(&rel_prefix, &file_name.to_string_lossy());
                        accum.skipped.push(HmSkippedEntry {
                            rel_path: lossy_rel,
                            reason: HmSkipReason::InvalidPath,
                        });
                        continue;
                    };
                    let rel_path = join_rel_path(&rel_prefix, name_str);
                    visit_entry(&child_path, rel_path, depth, &allowed_roots, &mut accum, &mut child_dirs)?;
                }
                for dir_frame in child_dirs.into_iter().rev() {
                    stack.push(dir_frame);
                }
            }
        }
    }

    Ok(accum)
}

fn visit_entry(
    entry_path: &Path,
    rel_path: String,
    depth: usize,
    allowed_roots: &[PathBuf],
    accum: &mut WalkAccum,
    child_dirs: &mut Vec<WalkFrame>,
) -> Result<(), RunError> {
    let lmeta = match fs::symlink_metadata(entry_path) {
        Ok(meta) => meta,
        Err(_) => {
            accum.skipped.push(HmSkippedEntry {
                rel_path,
                reason: HmSkipReason::UnsupportedEntry,
            });
            return Ok(());
        }
    };

    if lmeta.file_type().is_symlink() {
        return visit_symlink_entry(entry_path, rel_path, depth, allowed_roots, accum, child_dirs);
    }
    if lmeta.is_dir() {
        if let Ok(canon) = fs::canonicalize(entry_path)
            && is_within_allowed_roots(&canon, allowed_roots)
        {
            if accum.ancestors.contains(&canon) {
                accum.skipped.push(HmSkippedEntry {
                    rel_path,
                    reason: HmSkipReason::SymlinkEscape,
                });
            } else {
                child_dirs.push(WalkFrame::EnterDir {
                    dir_path: canon.clone(),
                    canon_path: canon,
                    rel_prefix: rel_path,
                    depth: depth.saturating_add(1),
                });
            }
        }
        return Ok(());
    }
    if lmeta.is_file() {
        ingest_candidate_file(entry_path, &lmeta, rel_path, accum);
        return Ok(());
    }
    accum.skipped.push(HmSkippedEntry {
        rel_path,
        reason: HmSkipReason::UnsupportedEntry,
    });
    Ok(())
}

fn visit_symlink_entry(
    entry_path: &Path,
    rel_path: String,
    depth: usize,
    allowed_roots: &[PathBuf],
    accum: &mut WalkAccum,
    child_dirs: &mut Vec<WalkFrame>,
) -> Result<(), RunError> {
    let is_wants_dir = is_systemd_wants_dir(&rel_path);
    let is_drop_in_dir = is_systemd_drop_in_dir(&rel_path);
    let is_systemd_dir = is_wants_dir || is_drop_in_dir;
    match classify_hm_entry(&rel_path) {
        HmEntryDisposition::Skip(reason) if !is_systemd_dir => {
            accum.skipped.push(HmSkippedEntry { rel_path, reason });
            return Ok(());
        }
        HmEntryDisposition::UserUnitWants { unit, .. } => {
            record_wants_symlink(entry_path, rel_path, &unit, allowed_roots, accum);
            return Ok(());
        }
        HmEntryDisposition::Skip(_) | HmEntryDisposition::UserUnit(_) | HmEntryDisposition::File { .. } => {}
    }
    let Some((canon, target_meta)) = resolve_symlink_target_in_roots(entry_path, &rel_path, allowed_roots, accum)
    else {
        return Ok(());
    };
    if target_meta.is_dir() {
        push_dir_if_acyclic(canon, rel_path, depth, accum, child_dirs);
        return Ok(());
    }
    if is_wants_dir {
        accum.skipped.push(HmSkippedEntry {
            rel_path,
            reason: HmSkipReason::SystemdSymlinkDir,
        });
        return Ok(());
    }
    if is_drop_in_dir {
        accum.skipped.push(HmSkippedEntry {
            rel_path,
            reason: HmSkipReason::InvalidUserUnit,
        });
        return Ok(());
    }
    if target_meta.is_file() {
        ingest_candidate_file(&canon, &target_meta, rel_path, accum);
        return Ok(());
    }
    accum.skipped.push(HmSkippedEntry {
        rel_path,
        reason: HmSkipReason::UnsupportedEntry,
    });
    Ok(())
}

fn resolve_symlink_target_in_roots(
    entry_path: &Path,
    rel_path: &str,
    allowed_roots: &[PathBuf],
    accum: &mut WalkAccum,
) -> Option<(PathBuf, fs::Metadata)> {
    let Ok(canon) = fs::canonicalize(entry_path) else {
        accum.skipped.push(HmSkippedEntry {
            rel_path: rel_path.to_string(),
            reason: HmSkipReason::UnsupportedEntry,
        });
        return None;
    };
    if !is_within_allowed_roots(&canon, allowed_roots) {
        accum.skipped.push(HmSkippedEntry {
            rel_path: rel_path.to_string(),
            reason: HmSkipReason::SymlinkEscape,
        });
        return None;
    }
    let Ok(target_meta) = fs::metadata(&canon) else {
        accum.skipped.push(HmSkippedEntry {
            rel_path: rel_path.to_string(),
            reason: HmSkipReason::UnsupportedEntry,
        });
        return None;
    };
    Some((canon, target_meta))
}

fn push_dir_if_acyclic(
    canon: PathBuf,
    rel_path: String,
    depth: usize,
    accum: &mut WalkAccum,
    child_dirs: &mut Vec<WalkFrame>,
) {
    if accum.ancestors.contains(&canon) {
        accum.skipped.push(HmSkippedEntry {
            rel_path,
            reason: HmSkipReason::SymlinkEscape,
        });
    } else {
        child_dirs.push(WalkFrame::EnterDir {
            dir_path: canon.clone(),
            canon_path: canon,
            rel_prefix: rel_path,
            depth: depth.saturating_add(1),
        });
    }
}

fn record_wants_symlink(
    entry_path: &Path,
    rel_path: String,
    unit: &str,
    allowed_roots: &[PathBuf],
    accum: &mut WalkAccum,
) {
    let expected_rel = format!("../{unit}");
    let is_direct_parent_unit_link = fs::read_link(entry_path)
        .ok()
        .and_then(|target| target.to_str().map(str::to_string))
        .is_some_and(|raw| raw == expected_rel);
    if is_direct_parent_unit_link {
        accum.files.push(HmImportedFile {
            rel_path,
            content: None,
            is_executable: false,
            source_path: None,
            blake3: None,
        });
        return;
    }
    let Ok(canon) = fs::canonicalize(entry_path) else {
        accum.skipped.push(HmSkippedEntry {
            rel_path,
            reason: HmSkipReason::UnsupportedEntry,
        });
        return;
    };
    if !is_within_allowed_roots(&canon, allowed_roots) {
        accum.skipped.push(HmSkippedEntry {
            rel_path,
            reason: HmSkipReason::SymlinkEscape,
        });
        return;
    }
    let Ok(target_meta) = fs::metadata(&canon) else {
        accum.skipped.push(HmSkippedEntry {
            rel_path,
            reason: HmSkipReason::UnsupportedEntry,
        });
        return;
    };
    if !target_meta.is_file() {
        accum.skipped.push(HmSkippedEntry {
            rel_path,
            reason: HmSkipReason::SystemdSymlinkDir,
        });
        return;
    }
    accum.files.push(HmImportedFile {
        rel_path,
        content: None,
        is_executable: false,
        source_path: None,
        blake3: None,
    });
}

fn ingest_candidate_file(path: &Path, meta: &fs::Metadata, rel_path: String, accum: &mut WalkAccum) {
    let Some(is_immutable_file) = classify_candidate_is_immutable(&rel_path, accum) else {
        return;
    };
    let is_executable = (metadata_mode(meta) & 0o111) != 0;
    let canonical_store_path = fs::canonicalize(path)
        .ok()
        .and_then(|canon| canon.to_str().map(str::to_string))
        .filter(|canon| is_store_backed_path(canon));

    let inline_threshold = u64::try_from(INLINE_STORE_FILE_THRESHOLD_BYTES).unwrap_or(4096);
    if is_immutable_file
        && let Some(ref store_path) = canonical_store_path
        && meta.len() > inline_threshold
    {
        ingest_streamed_store_asset(path, meta, rel_path, store_path.clone(), is_executable, accum);
        return;
    }

    let Some(bytes) = read_inline_candidate_bytes(path, meta, &rel_path, accum) else {
        return;
    };
    if contains_plaintext_secret_marker_bytes(&bytes) {
        accum.skipped.push(HmSkippedEntry {
            rel_path,
            reason: HmSkipReason::PlaintextSecret,
        });
        return;
    }
    if bytes.contains(&0) || std::str::from_utf8(&bytes).is_err() {
        if is_immutable_file && let Some(store_path) = canonical_store_path {
            accum.files.push(HmImportedFile {
                rel_path,
                content: None,
                is_executable,
                source_path: Some(store_path),
                blake3: Some(content_blake3(&bytes)),
            });
            return;
        }
        accum.skipped.push(HmSkippedEntry {
            rel_path,
            reason: HmSkipReason::BinaryContent,
        });
        return;
    }
    let Ok(content) = String::from_utf8(bytes) else {
        accum.skipped.push(HmSkippedEntry {
            rel_path,
            reason: HmSkipReason::BinaryContent,
        });
        return;
    };
    accum.files.push(HmImportedFile {
        rel_path,
        content: Some(content),
        is_executable,
        source_path: canonical_store_path,
        blake3: None,
    });
}

fn classify_candidate_is_immutable(rel_path: &str, accum: &mut WalkAccum) -> Option<bool> {
    match classify_hm_entry(rel_path) {
        HmEntryDisposition::Skip(reason) => {
            accum.skipped.push(HmSkippedEntry {
                rel_path: rel_path.to_string(),
                reason,
            });
            None
        }
        HmEntryDisposition::UserUnitWants { .. } => {
            accum.skipped.push(HmSkippedEntry {
                rel_path: rel_path.to_string(),
                reason: HmSkipReason::SystemdSymlinkDir,
            });
            None
        }
        HmEntryDisposition::File {
            mode: FileOwnershipMode::Immutable,
            ..
        } => Some(true),
        HmEntryDisposition::UserUnit(_) | HmEntryDisposition::File { .. } => Some(false),
    }
}

fn read_inline_candidate_bytes(
    path: &Path,
    meta: &fs::Metadata,
    rel_path: &str,
    accum: &mut WalkAccum,
) -> Option<Vec<u8>> {
    let max_bytes = u64::from(HM_IMPORT_MAX_FILE_BYTES);
    if meta.len() > max_bytes {
        accum.skipped.push(HmSkippedEntry {
            rel_path: rel_path.to_string(),
            reason: HmSkipReason::OversizedFile,
        });
        return None;
    }
    match read_import_file_bytes(path, max_bytes) {
        Ok(Some(bytes)) => Some(bytes),
        Ok(None) => {
            accum.skipped.push(HmSkippedEntry {
                rel_path: rel_path.to_string(),
                reason: HmSkipReason::OversizedFile,
            });
            None
        }
        Err(_) => {
            accum.skipped.push(HmSkippedEntry {
                rel_path: rel_path.to_string(),
                reason: HmSkipReason::UnsupportedEntry,
            });
            None
        }
    }
}

fn ingest_streamed_store_asset(
    path: &Path,
    meta: &fs::Metadata,
    rel_path: String,
    store_path: String,
    is_executable: bool,
    accum: &mut WalkAccum,
) {
    if meta.len() > HM_IMPORT_MAX_STORE_ASSET_BYTES {
        accum.skipped.push(HmSkippedEntry {
            rel_path,
            reason: HmSkipReason::OversizedFile,
        });
        return;
    }
    match hash_file_blake3_and_scan_secrets(path, HM_IMPORT_MAX_STORE_ASSET_BYTES) {
        Ok(StreamSecretScanOutcome::Clean { blake3 }) => {
            accum.files.push(HmImportedFile {
                rel_path,
                content: None,
                is_executable,
                source_path: Some(store_path),
                blake3: Some(blake3),
            });
        }
        Ok(StreamSecretScanOutcome::SecretDetected) => {
            accum.skipped.push(HmSkippedEntry {
                rel_path,
                reason: HmSkipReason::PlaintextSecret,
            });
        }
        Ok(StreamSecretScanOutcome::ExceedsMaxBytes) => {
            accum.skipped.push(HmSkippedEntry {
                rel_path,
                reason: HmSkipReason::OversizedFile,
            });
        }
        Err(_) => {
            accum.skipped.push(HmSkippedEntry {
                rel_path,
                reason: HmSkipReason::UnsupportedEntry,
            });
        }
    }
}

fn read_import_file_bytes(path: &Path, max_bytes: u64) -> std::io::Result<Option<Vec<u8>>> {
    let (file, _) = open_regular_file_nonblocking(path, false)?;
    let limit = max_bytes.saturating_add(1);
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes)?;
    let exceeds = u64::try_from(bytes.len()).map_or(true, |len| len > max_bytes);
    if exceeds {
        return Ok(None);
    }
    Ok(Some(bytes))
}

fn build_allowed_roots(gen_root: &Path, home_files_root: &Path) -> Vec<PathBuf> {
    let mut roots = vec![gen_root.to_path_buf()];
    if home_files_root.starts_with(gen_root) {
        roots.push(home_files_root.to_path_buf());
    }
    for store_root in ALLOWED_STORE_ROOTS {
        let p = Path::new(store_root);
        roots.push(p.to_path_buf());
        if let Ok(canon) = fs::canonicalize(p)
            && !roots.contains(&canon)
        {
            roots.push(canon);
        }
    }
    roots
}

fn is_within_allowed_roots(candidate: &Path, allowed_roots: &[PathBuf]) -> bool {
    allowed_roots.iter().any(|root| candidate.starts_with(root))
}

fn read_sorted_dir_entries(dir: &Path) -> Result<Vec<(std::ffi::OsString, PathBuf)>, RunError> {
    let rd =
        fs::read_dir(dir).map_err(|err| RunError::Internal(format!("reading directory '{}': {err}", dir.display())))?;
    let mut entries = Vec::new();
    for item in rd {
        let entry = item.map_err(|err| RunError::Internal(format!("reading entry in '{}': {err}", dir.display())))?;
        entries.push((entry.file_name(), entry.path()));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(entries)
}

fn join_rel_path(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}/{name}")
    }
}

fn render_output_text(manifest: &HomeManifest, format: HomeImportFormat) -> Result<String, RunError> {
    match format {
        HomeImportFormat::Nickel => Ok(render_manifest_nickel(manifest)),
        HomeImportFormat::Json => {
            let mut text = serde_json::to_string_pretty(manifest)
                .map_err(|err| RunError::Internal(format!("serializing manifest JSON: {err}")))?;
            text.push('\n');
            Ok(text)
        }
    }
}

fn write_optional_output(out_path: Option<&Path>, bytes: &[u8]) -> Result<Option<PathBuf>, RunError> {
    let Some(raw) = out_path else {
        return Ok(None);
    };
    validate_cli_path(raw, "--out")?;
    let resolved = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        current_dir_or_error()?.join(raw)
    };
    atomic_write_bytes(&resolved, bytes, OUTPUT_FILE_MODE)?;
    Ok(Some(resolved))
}

const fn format_label(format: HomeImportFormat) -> &'static str {
    match format {
        HomeImportFormat::Nickel => "nickel",
        HomeImportFormat::Json => "json",
    }
}
