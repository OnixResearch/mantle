#![forbid(unsafe_code)]
//! Pure-Rust, fail-closed static ELF64 ingest gate (`--assert-static-elf64`).
//!
//! Enforces strict GC-immune static ELF64 invariants on staged binaries before store ingestion:
//! - Valid 64-bit little-endian ELF64 header (`\x7fELF`, `EI_CLASS == 2`, `EI_DATA == 1`,
//!   `EI_VERSION == 1`, `e_type` in `{ET_EXEC (2), ET_DYN (3)}`).
//! - Bounds-checked program header table (`e_phoff`, `e_phentsize >= 56`, `e_phnum >= 1`,
//!   overflow-safe and within file bounds).
//! - Fail-closed rejection of any `PT_INTERP (3)` program header.
//! - Fail-closed rejection of any `PT_DYNAMIC (2)` program header containing `DT_NEEDED (1)`,
//!   `DT_RPATH (15)`, or `DT_RUNPATH (29)` (including Nix musl `static-pie` `ET_DYN` binaries
//!   carrying stale `DT_RUNPATH` entries), while reporting `has_pt_dynamic`.
//! - Symlink-safe bounded filesystem walk with zero `unsafe` and zero `std::os::unix`.

use std::fs;
use std::io::Cursor;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::path::Path;
use std::path::PathBuf;

use serde::Serialize;

use crate::Error;
use crate::ingest::validate_source_path_no_traversal;

/// Standard 4-byte ELF magic prefix (`\x7fELF`).
pub const ELF64_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
/// `EI_CLASS` value for 64-bit ELF (`ELFCLASS64`).
pub const ELFCLASS64: u8 = 2;
/// `EI_DATA` value for little-endian ELF (`ELFDATA2LSB`).
pub const ELFDATA2LSB: u8 = 1;
/// `EI_VERSION` value for current ELF version (`EV_CURRENT`).
pub const EV_CURRENT: u8 = 1;
/// `e_type` value for executable file (`ET_EXEC`).
pub const ET_EXEC: u16 = 2;
/// `e_type` value for shared object / PIE executable (`ET_DYN`).
pub const ET_DYN: u16 = 3;
/// `p_type` value for dynamic linking information (`PT_DYNAMIC`).
pub const PT_DYNAMIC: u32 = 2;
/// `p_type` value for dynamic loader interpreter path (`PT_INTERP`).
pub const PT_INTERP: u32 = 3;
/// `d_tag` value marking the end of `_DYNAMIC` (`DT_NULL`).
pub const DT_NULL: u64 = 0;
/// `d_tag` value for needed shared library (`DT_NEEDED`).
pub const DT_NEEDED: u64 = 1;
/// `d_tag` value for legacy library search path (`DT_RPATH`).
pub const DT_RPATH: u64 = 15;
/// `d_tag` value for runtime library search path (`DT_RUNPATH`).
pub const DT_RUNPATH: u64 = 29;

/// Exact size of an ELF64 file header (`Elf64_Ehdr`) in bytes.
pub const ELF64_EHDR_BYTES: usize = 64;
/// Minimum valid size of an ELF64 program header entry (`Elf64_Phdr`) in bytes.
pub const ELF64_PHDR_MIN_BYTES: usize = 56;
/// Exact size of an ELF64 dynamic table entry (`Elf64_Dyn`) in bytes.
pub const ELF64_DYN_ENTRY_BYTES: usize = 16;

/// Maximum single binary size inspected by the static ELF64 gate (2 GiB).
pub const MAX_STATIC_ELF64_FILE_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Maximum program header count accepted before failing closed (also rejects `PN_XNUM = 0xffff`).
pub const MAX_ELF64_PHNUM: usize = 4_096;
/// Maximum `e_phentsize` accepted before failing closed.
pub const MAX_ELF64_PHENTSIZE: usize = 256;
/// Maximum `PT_DYNAMIC` segment size read in bytes (16 MiB).
pub const MAX_ELF64_DYNAMIC_BYTES: u64 = 16 * 1024 * 1024;
/// Maximum directory depth visited during staged static ELF64 verification.
pub const MAX_ELF64_WALK_DEPTH: usize = 64;
/// Maximum filesystem entries visited during staged static ELF64 verification.
pub const MAX_ELF64_WALK_ENTRIES: usize = 65_536;

const MAX_ELF64_INTERP_DIAG_BYTES: usize = 512;

/// ELF64 executable object kind accepted by the static ELF64 gate.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Elf64BinaryKind {
    EtExec,
    EtDyn,
}

impl Elf64BinaryKind {
    fn label(self) -> &'static str {
        match self {
            Self::EtExec => "ET_EXEC",
            Self::EtDyn => "ET_DYN",
        }
    }
}

/// Verified static ELF64 metadata for one inspected binary.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct StaticElf64Report {
    pub path: String,
    pub kind: Elf64BinaryKind,
    pub machine: u16,
    pub phnum: u16,
    pub has_pt_dynamic: bool,
    pub dynamic_entry_count: usize,
    pub file_bytes: u64,
}

/// Verified static ELF64 gate summary for a staged file or directory tree.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct StaticElf64StagedReport {
    pub root: String,
    pub verified_binaries: Vec<StaticElf64Report>,
}

/// Verify an in-memory ELF64 buffer against strict static ELF64 invariants.
pub fn verify_static_elf64_bytes(bytes: &[u8], label: &str) -> Result<StaticElf64Report, Error> {
    let file_len = u64::try_from(bytes.len())
        .map_err(|_| Error::Store(format!("static ELF64 gate rejected '{label}': buffer length exceeds u64")))?;
    let mut cursor = Cursor::new(bytes);
    verify_static_elf64_reader(&mut cursor, file_len, label)
}

/// Verify one regular non-symlink file on disk against strict static ELF64 invariants.
pub fn verify_static_elf64_file(path: &Path) -> Result<StaticElf64Report, Error> {
    validate_source_path_no_traversal(path)?;
    let label = path.display().to_string();
    let meta = fs::symlink_metadata(path)
        .map_err(|error| Error::Store(format!("static ELF64 gate cannot inspect '{label}': {error}")))?;
    if meta.file_type().is_symlink() {
        return Err(Error::Store(format!(
            "static ELF64 gate rejected '{label}': symlinks are forbidden for staged executable binaries"
        )));
    }
    if !meta.file_type().is_file() {
        return Err(Error::Store(format!("static ELF64 gate rejected '{label}': expected a regular file")));
    }
    let mut file = fs::File::open(path)
        .map_err(|error| Error::Store(format!("static ELF64 gate cannot open '{label}': {error}")))?;
    let opened_meta = file
        .metadata()
        .map_err(|error| Error::Store(format!("static ELF64 gate cannot stat opened '{label}': {error}")))?;
    if !opened_meta.file_type().is_file() {
        return Err(Error::Store(format!("static ELF64 gate rejected '{label}': opened target is not a regular file")));
    }
    let file_len = opened_meta.len();
    if file_len > MAX_STATIC_ELF64_FILE_BYTES {
        return Err(Error::Store(format!(
            "static ELF64 gate rejected '{label}': file size {file_len} exceeds bound {MAX_STATIC_ELF64_FILE_BYTES} bytes"
        )));
    }
    verify_static_elf64_reader(&mut file, file_len, &label)
}

/// Verify a staged single binary or staged directory (`<root>/bin/*` plus any other ELF files
/// inside `<root>`) before store ingestion.
///
/// Behavior:
/// - If `root` is a symlink: fail closed.
/// - If `root` is a regular file: verify `root` as a static ELF64 binary.
/// - If `root` is a directory:
///   - If `<root>/bin` exists: `<root>/bin` must be a real directory (not a symlink), every entry
///     under `<root>/bin` must be a regular non-symlink file (or real subdirectory), every file
///     under `<root>/bin` MUST be a valid static ELF64 binary, and `<root>/bin` must contain at
///     least one binary. Any other regular file elsewhere in `<root>` whose first 4 bytes match
///     `\x7fELF` is also verified (symlinks outside `bin/` are not followed).
///   - If `<root>/bin` does not exist: walk `<root>` rejecting symlinks, verify every regular file
///     whose first 4 bytes match `\x7fELF`, and fail closed if zero ELF64 binaries were found.
pub fn verify_static_elf64_staged_path(root: &Path) -> Result<StaticElf64StagedReport, Error> {
    validate_source_path_no_traversal(root)?;
    let root_label = root.display().to_string();
    let meta = fs::symlink_metadata(root).map_err(|error| {
        Error::Store(format!("static ELF64 gate cannot inspect staged path '{root_label}': {error}"))
    })?;
    if meta.file_type().is_symlink() {
        return Err(Error::Store(format!(
            "static ELF64 gate rejected staged path '{root_label}': root symlinks are forbidden"
        )));
    }
    if meta.file_type().is_file() {
        let report = verify_static_elf64_file(root)?;
        return Ok(StaticElf64StagedReport {
            root: root_label,
            verified_binaries: vec![report],
        });
    }
    if !meta.file_type().is_dir() {
        return Err(Error::Store(format!(
            "static ELF64 gate rejected staged path '{root_label}': expected regular file or directory"
        )));
    }

    let mut verified_binaries = Vec::new();
    let mut visited_entries: usize = 0;

    let bin_dir = root.join("bin");
    let has_bin_dir = match fs::symlink_metadata(&bin_dir) {
        Ok(bin_meta) => {
            if bin_meta.file_type().is_symlink() || !bin_meta.file_type().is_dir() {
                return Err(Error::Store(format!(
                    "static ELF64 gate rejected '{}': staged bin/ must be a real non-symlink directory",
                    bin_dir.display()
                )));
            }
            walk_staged_dir(
                &bin_dir,
                WalkPolicy::RequireAllFilesStaticElf64,
                &mut visited_entries,
                &mut verified_binaries,
            )?;
            if verified_binaries.is_empty() {
                return Err(Error::Store(format!(
                    "static ELF64 gate rejected '{}': staged bin/ contains zero executable binaries",
                    bin_dir.display()
                )));
            }
            true
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            return Err(Error::Store(format!("static ELF64 gate cannot inspect '{}': {error}", bin_dir.display())));
        }
    };

    if has_bin_dir {
        walk_staged_siblings_excluding_bin(root, &bin_dir, &mut visited_entries, &mut verified_binaries)?;
    } else {
        walk_staged_dir(root, WalkPolicy::VerifyElfFilesRejectSymlinks, &mut visited_entries, &mut verified_binaries)?;
        if verified_binaries.is_empty() {
            return Err(Error::Store(format!(
                "static ELF64 gate rejected staged directory '{root_label}': found zero ELF64 binaries to verify"
            )));
        }
    }

    assert!(
        !verified_binaries.is_empty(),
        "successful static ELF64 staged verification must have verified at least one binary"
    );
    Ok(StaticElf64StagedReport {
        root: root_label,
        verified_binaries,
    })
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum WalkPolicy {
    /// Inside `<root>/bin`: reject all symlinks and verify every regular file as static ELF64.
    RequireAllFilesStaticElf64,
    /// Staged directory without `bin/`: reject symlinks and verify every ELF file.
    VerifyElfFilesRejectSymlinks,
    /// Non-`bin/` subtrees alongside `<root>/bin`: skip symlinks without following, verify any ELF
    /// file.
    VerifyElfFilesSkipSymlinks,
}

fn walk_staged_siblings_excluding_bin(
    root: &Path,
    bin_dir: &Path,
    visited_entries: &mut usize,
    verified_binaries: &mut Vec<StaticElf64Report>,
) -> Result<(), Error> {
    let entries = sorted_dir_entries(root)?;
    for entry_path in entries {
        if entry_path == bin_dir {
            continue;
        }
        bump_walk_entries(visited_entries, root)?;
        let meta = fs::symlink_metadata(&entry_path).map_err(|error| {
            Error::Store(format!("static ELF64 gate cannot inspect '{}': {error}", entry_path.display()))
        })?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.file_type().is_dir() {
            walk_staged_dir(&entry_path, WalkPolicy::VerifyElfFilesSkipSymlinks, visited_entries, verified_binaries)?;
        } else if meta.file_type().is_file() && file_starts_with_elf_magic(&entry_path)? {
            verified_binaries.push(verify_static_elf64_file(&entry_path)?);
        }
    }
    Ok(())
}

fn walk_staged_dir(
    start_dir: &Path,
    policy: WalkPolicy,
    visited_entries: &mut usize,
    verified_binaries: &mut Vec<StaticElf64Report>,
) -> Result<(), Error> {
    let mut stack: Vec<(PathBuf, usize)> = vec![(start_dir.to_path_buf(), 0)];
    while let Some((dir_path, depth)) = stack.pop() {
        if depth > MAX_ELF64_WALK_DEPTH {
            return Err(Error::Store(format!(
                "static ELF64 gate rejected '{}': directory depth exceeds limit {MAX_ELF64_WALK_DEPTH}",
                dir_path.display()
            )));
        }
        let entries = sorted_dir_entries(&dir_path)?;
        let mut child_dirs = Vec::new();
        for entry_path in entries {
            bump_walk_entries(visited_entries, start_dir)?;
            let meta = fs::symlink_metadata(&entry_path).map_err(|error| {
                Error::Store(format!("static ELF64 gate cannot inspect '{}': {error}", entry_path.display()))
            })?;
            let file_type = meta.file_type();
            if file_type.is_symlink() {
                match policy {
                    WalkPolicy::RequireAllFilesStaticElf64 | WalkPolicy::VerifyElfFilesRejectSymlinks => {
                        return Err(Error::Store(format!(
                            "static ELF64 gate rejected '{}': symlinks are forbidden in staged binary directories",
                            entry_path.display()
                        )));
                    }
                    WalkPolicy::VerifyElfFilesSkipSymlinks => continue,
                }
            }
            if file_type.is_dir() {
                child_dirs.push(entry_path);
            } else if file_type.is_file() {
                let should_verify = match policy {
                    WalkPolicy::RequireAllFilesStaticElf64 => true,
                    WalkPolicy::VerifyElfFilesRejectSymlinks | WalkPolicy::VerifyElfFilesSkipSymlinks => {
                        file_starts_with_elf_magic(&entry_path)?
                    }
                };
                if should_verify {
                    verified_binaries.push(verify_static_elf64_file(&entry_path)?);
                }
            } else if policy == WalkPolicy::RequireAllFilesStaticElf64 {
                return Err(Error::Store(format!(
                    "static ELF64 gate rejected '{}': non-regular entry is forbidden in staged bin/",
                    entry_path.display()
                )));
            }
        }
        // Push in reverse so lexicographically smallest directory is popped first.
        for child_dir in child_dirs.into_iter().rev() {
            stack.push((child_dir, depth.saturating_add(1)));
        }
    }
    Ok(())
}

fn sorted_dir_entries(dir: &Path) -> Result<Vec<PathBuf>, Error> {
    let read_dir = fs::read_dir(dir).map_err(|error| {
        Error::Store(format!("static ELF64 gate cannot read directory '{}': {error}", dir.display()))
    })?;
    let mut entries = Vec::new();
    for entry_result in read_dir {
        let entry = entry_result.map_err(|error| {
            Error::Store(format!("static ELF64 gate error reading entry in '{}': {error}", dir.display()))
        })?;
        entries.push(entry.path());
    }
    entries.sort();
    Ok(entries)
}

fn bump_walk_entries(visited_entries: &mut usize, root: &Path) -> Result<(), Error> {
    *visited_entries = visited_entries.saturating_add(1);
    if *visited_entries > MAX_ELF64_WALK_ENTRIES {
        return Err(Error::Store(format!(
            "static ELF64 gate rejected '{}': staged entry count exceeds limit {MAX_ELF64_WALK_ENTRIES}",
            root.display()
        )));
    }
    Ok(())
}

fn file_starts_with_elf_magic(path: &Path) -> Result<bool, Error> {
    let mut file = fs::File::open(path)
        .map_err(|error| Error::Store(format!("static ELF64 gate cannot open '{}': {error}", path.display())))?;
    let mut magic = [0u8; 4];
    let mut filled = 0usize;
    while filled < magic.len() {
        let read_len = file
            .read(&mut magic[filled..])
            .map_err(|error| Error::Store(format!("static ELF64 gate cannot read '{}': {error}", path.display())))?;
        if read_len == 0 {
            return Ok(false);
        }
        filled += read_len;
    }
    Ok(magic == ELF64_MAGIC)
}

fn verify_static_elf64_reader<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
    label: &str,
) -> Result<StaticElf64Report, Error> {
    let ehdr_len_u64 = u64::try_from(ELF64_EHDR_BYTES)
        .map_err(|_| Error::Store("internal ELF64 header size conversion overflow".to_string()))?;
    if file_len < ehdr_len_u64 {
        return Err(Error::Store(format!(
            "static ELF64 gate rejected '{label}': truncated ELF64 header ({file_len} bytes < {ELF64_EHDR_BYTES})"
        )));
    }

    reader
        .seek(SeekFrom::Start(0))
        .map_err(|error| Error::Store(format!("static ELF64 gate failed seeking '{label}': {error}")))?;
    let mut ehdr = [0u8; ELF64_EHDR_BYTES];
    reader.read_exact(&mut ehdr).map_err(|error| {
        Error::Store(format!("static ELF64 gate failed reading 64-byte ELF64 header of '{label}': {error}"))
    })?;

    if ehdr[0..4] != ELF64_MAGIC {
        return Err(Error::Store(format!("static ELF64 gate rejected '{label}': missing ELF magic (\\x7fELF)")));
    }
    if ehdr[4] != ELFCLASS64 {
        return Err(Error::Store(format!(
            "static ELF64 gate rejected '{label}': unsupported EI_CLASS={} (expected ELFCLASS64={ELFCLASS64})",
            ehdr[4]
        )));
    }
    if ehdr[5] != ELFDATA2LSB {
        return Err(Error::Store(format!(
            "static ELF64 gate rejected '{label}': unsupported EI_DATA={} (expected little-endian ELFDATA2LSB={ELFDATA2LSB})",
            ehdr[5]
        )));
    }
    if ehdr[6] != EV_CURRENT {
        return Err(Error::Store(format!(
            "static ELF64 gate rejected '{label}': unsupported EI_VERSION={} (expected EV_CURRENT={EV_CURRENT})",
            ehdr[6]
        )));
    }

    let e_type = read_u16_le(&ehdr, 16, label)?;
    let kind = match e_type {
        ET_EXEC => Elf64BinaryKind::EtExec,
        ET_DYN => Elf64BinaryKind::EtDyn,
        other => {
            return Err(Error::Store(format!(
                "static ELF64 gate rejected '{label}': unsupported e_type={other} (expected ET_EXEC={ET_EXEC} or ET_DYN={ET_DYN})"
            )));
        }
    };
    let e_machine = read_u16_le(&ehdr, 18, label)?;
    let e_phoff = read_u64_le(&ehdr, 32, label)?;
    let e_phentsize = read_u16_le(&ehdr, 54, label)?;
    let e_phnum = read_u16_le(&ehdr, 56, label)?;

    let phnum_usize = usize::from(e_phnum);
    let phentsize_usize = usize::from(e_phentsize);
    if phnum_usize == 0 {
        return Err(Error::Store(format!(
            "static ELF64 gate rejected '{label}': ELF64 binary has zero program headers (e_phnum=0)"
        )));
    }
    if phnum_usize > MAX_ELF64_PHNUM {
        return Err(Error::Store(format!(
            "static ELF64 gate rejected '{label}': e_phnum={e_phnum} exceeds bound {MAX_ELF64_PHNUM}"
        )));
    }
    if phentsize_usize < ELF64_PHDR_MIN_BYTES {
        return Err(Error::Store(format!(
            "static ELF64 gate rejected '{label}': e_phentsize={e_phentsize} is smaller than Elf64_Phdr minimum {ELF64_PHDR_MIN_BYTES}"
        )));
    }
    if phentsize_usize > MAX_ELF64_PHENTSIZE {
        return Err(Error::Store(format!(
            "static ELF64 gate rejected '{label}': e_phentsize={e_phentsize} exceeds bound {MAX_ELF64_PHENTSIZE}"
        )));
    }
    if e_phoff < ehdr_len_u64 {
        return Err(Error::Store(format!(
            "static ELF64 gate rejected '{label}': e_phoff={e_phoff} overlaps 64-byte ELF64 header"
        )));
    }

    let ph_table_bytes_u64 = u64::from(e_phnum).checked_mul(u64::from(e_phentsize)).ok_or_else(|| {
        Error::Store(format!("static ELF64 gate rejected '{label}': program header table size overflow"))
    })?;
    let ph_table_end = e_phoff.checked_add(ph_table_bytes_u64).ok_or_else(|| {
        Error::Store(format!(
            "static ELF64 gate rejected '{label}': program header table offset+size overflow (e_phoff={e_phoff}, table_bytes={ph_table_bytes_u64})"
        ))
    })?;
    if ph_table_end > file_len {
        return Err(Error::Store(format!(
            "static ELF64 gate rejected '{label}': program header table end {ph_table_end} exceeds file size {file_len}"
        )));
    }
    let ph_table_bytes = usize::try_from(ph_table_bytes_u64).map_err(|_| {
        Error::Store(format!("static ELF64 gate rejected '{label}': program header table exceeds usize"))
    })?;

    reader.seek(SeekFrom::Start(e_phoff)).map_err(|error| {
        Error::Store(format!(
            "static ELF64 gate failed seeking program header table of '{label}' at offset {e_phoff}: {error}"
        ))
    })?;
    let mut ph_table = vec![0u8; ph_table_bytes];
    reader.read_exact(&mut ph_table).map_err(|error| {
        Error::Store(format!(
            "static ELF64 gate failed reading program header table of '{label}' ({ph_table_bytes} bytes): {error}"
        ))
    })?;

    let mut dynamic_segments: Vec<(u64, u64)> = Vec::new();
    for idx in 0..phnum_usize {
        let base = idx.checked_mul(phentsize_usize).ok_or_else(|| {
            Error::Store(format!("static ELF64 gate rejected '{label}': program header index offset overflow"))
        })?;
        let phdr_end = base.checked_add(ELF64_PHDR_MIN_BYTES).ok_or_else(|| {
            Error::Store(format!("static ELF64 gate rejected '{label}': program header slice end overflow"))
        })?;
        let phdr = ph_table.get(base..phdr_end).ok_or_else(|| {
            Error::Store(format!("static ELF64 gate rejected '{label}': program header {idx} out of bounds"))
        })?;

        let p_type = read_u32_le(phdr, 0, label)?;
        let p_offset = read_u64_le(phdr, 8, label)?;
        let p_filesz = read_u64_le(phdr, 32, label)?;

        if p_type == PT_INTERP {
            let diag = read_interp_diagnostic(reader, p_offset, p_filesz, file_len);
            return Err(Error::Store(format!(
                "static ELF64 gate rejected '{label}': forbidden PT_INTERP (3) program header ({diag}); dynamic loader dependencies are disallowed"
            )));
        }
        if p_type == PT_DYNAMIC {
            dynamic_segments.push((p_offset, p_filesz));
        }
    }

    let has_pt_dynamic = !dynamic_segments.is_empty();
    let mut dynamic_entry_count: usize = 0;

    for (p_offset, p_filesz) in dynamic_segments {
        let entries_scanned = inspect_pt_dynamic_segment(reader, p_offset, p_filesz, file_len, kind, label)?;
        dynamic_entry_count = dynamic_entry_count.saturating_add(entries_scanned);
    }

    assert!(e_phnum > 0, "verified ELF64 binary must have at least one program header");
    Ok(StaticElf64Report {
        path: label.to_string(),
        kind,
        machine: e_machine,
        phnum: e_phnum,
        has_pt_dynamic,
        dynamic_entry_count,
        file_bytes: file_len,
    })
}

fn inspect_pt_dynamic_segment<R: Read + Seek>(
    reader: &mut R,
    p_offset: u64,
    p_filesz: u64,
    file_len: u64,
    kind: Elf64BinaryKind,
    label: &str,
) -> Result<usize, Error> {
    let dyn_entry_u64 = u64::try_from(ELF64_DYN_ENTRY_BYTES)
        .map_err(|_| Error::Store("internal Elf64_Dyn size conversion overflow".to_string()))?;
    if p_filesz < dyn_entry_u64 || !p_filesz.is_multiple_of(dyn_entry_u64) {
        return Err(Error::Store(format!(
            "static ELF64 gate rejected '{label}': malformed PT_DYNAMIC (2) size {p_filesz} (must be a non-zero multiple of {ELF64_DYN_ENTRY_BYTES})"
        )));
    }
    if p_filesz > MAX_ELF64_DYNAMIC_BYTES {
        return Err(Error::Store(format!(
            "static ELF64 gate rejected '{label}': PT_DYNAMIC (2) size {p_filesz} exceeds bound {MAX_ELF64_DYNAMIC_BYTES} bytes"
        )));
    }
    let dyn_end = p_offset.checked_add(p_filesz).ok_or_else(|| {
        Error::Store(format!(
            "static ELF64 gate rejected '{label}': PT_DYNAMIC (2) offset+size overflow (p_offset={p_offset}, p_filesz={p_filesz})"
        ))
    })?;
    if dyn_end > file_len {
        return Err(Error::Store(format!(
            "static ELF64 gate rejected '{label}': PT_DYNAMIC (2) end {dyn_end} exceeds file size {file_len}"
        )));
    }
    let dyn_len = usize::try_from(p_filesz)
        .map_err(|_| Error::Store(format!("static ELF64 gate rejected '{label}': PT_DYNAMIC size exceeds usize")))?;

    reader.seek(SeekFrom::Start(p_offset)).map_err(|error| {
        Error::Store(format!("static ELF64 gate failed seeking PT_DYNAMIC of '{label}' at offset {p_offset}: {error}"))
    })?;
    let mut dyn_bytes = vec![0u8; dyn_len];
    reader.read_exact(&mut dyn_bytes).map_err(|error| {
        Error::Store(format!("static ELF64 gate failed reading PT_DYNAMIC of '{label}' ({dyn_len} bytes): {error}"))
    })?;

    let mut scanned = 0usize;
    for chunk in dyn_bytes.chunks_exact(ELF64_DYN_ENTRY_BYTES) {
        let d_tag = read_u64_le(chunk, 0, label)?;
        if d_tag == DT_NULL {
            break;
        }
        scanned = scanned.saturating_add(1);
        let forbidden_name = match d_tag {
            DT_NEEDED => Some("DT_NEEDED (1)"),
            DT_RPATH => Some("DT_RPATH (15)"),
            DT_RUNPATH => Some("DT_RUNPATH (29)"),
            _ => None,
        };
        if let Some(tag_name) = forbidden_name {
            let kind_note = match kind {
                Elf64BinaryKind::EtDyn => {
                    "static-pie (ET_DYN) binary carries dynamic dependency or store RPATH/RUNPATH contamination"
                }
                Elf64BinaryKind::EtExec => {
                    "ET_EXEC binary carries dynamic dependency or store RPATH/RUNPATH contamination"
                }
            };
            return Err(Error::Store(format!(
                "static ELF64 gate rejected '{label}': PT_DYNAMIC (2) contains forbidden {tag_name} ({}, {kind_note})",
                kind.label()
            )));
        }
    }
    Ok(scanned)
}

fn read_interp_diagnostic<R: Read + Seek>(reader: &mut R, p_offset: u64, p_filesz: u64, file_len: u64) -> String {
    let Some(end) = p_offset.checked_add(p_filesz) else {
        return "interpreter offset overflow".to_string();
    };
    if end > file_len || p_filesz == 0 {
        return format!("offset={p_offset}, filesz={p_filesz}");
    }
    let diag_cap = u64::try_from(MAX_ELF64_INTERP_DIAG_BYTES).unwrap_or(512);
    let read_len = usize::try_from(p_filesz.min(diag_cap)).unwrap_or(0);
    if read_len == 0 || reader.seek(SeekFrom::Start(p_offset)).is_err() {
        return format!("offset={p_offset}, filesz={p_filesz}");
    }
    let mut buf = vec![0u8; read_len];
    if reader.read_exact(&mut buf).is_err() {
        return format!("offset={p_offset}, filesz={p_filesz}");
    }
    let nul_trimmed = match buf.iter().position(|&b| b == 0) {
        Some(pos) => &buf[..pos],
        None => &buf[..],
    };
    let text: String = String::from_utf8_lossy(nul_trimmed)
        .chars()
        .map(|ch| if ch.is_ascii_graphic() || ch == ' ' { ch } else { '?' })
        .collect();
    if text.is_empty() {
        format!("offset={p_offset}, filesz={p_filesz}")
    } else {
        format!("interp='{text}'")
    }
}

fn read_u16_le(buf: &[u8], offset: usize, label: &str) -> Result<u16, Error> {
    let slice = buf.get(offset..offset.saturating_add(2)).ok_or_else(|| {
        Error::Store(format!("static ELF64 gate rejected '{label}': truncated u16 at offset {offset}"))
    })?;
    let bytes: [u8; 2] = slice.try_into().map_err(|_| {
        Error::Store(format!("static ELF64 gate rejected '{label}': invalid u16 slice at offset {offset}"))
    })?;
    Ok(u16::from_le_bytes(bytes))
}

fn read_u32_le(buf: &[u8], offset: usize, label: &str) -> Result<u32, Error> {
    let slice = buf.get(offset..offset.saturating_add(4)).ok_or_else(|| {
        Error::Store(format!("static ELF64 gate rejected '{label}': truncated u32 at offset {offset}"))
    })?;
    let bytes: [u8; 4] = slice.try_into().map_err(|_| {
        Error::Store(format!("static ELF64 gate rejected '{label}': invalid u32 slice at offset {offset}"))
    })?;
    Ok(u32::from_le_bytes(bytes))
}

fn read_u64_le(buf: &[u8], offset: usize, label: &str) -> Result<u64, Error> {
    let slice = buf.get(offset..offset.saturating_add(8)).ok_or_else(|| {
        Error::Store(format!("static ELF64 gate rejected '{label}': truncated u64 at offset {offset}"))
    })?;
    let bytes: [u8; 8] = slice.try_into().map_err(|_| {
        Error::Store(format!("static ELF64 gate rejected '{label}': invalid u64 slice at offset {offset}"))
    })?;
    Ok(u64::from_le_bytes(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PT_LOAD: u32 = 1;
    const DT_RELA: u64 = 7;

    struct PhdrSpec {
        p_type: u32,
        p_offset: u64,
        p_filesz: u64,
    }

    fn build_elf64_fixture(e_type: u16, phdrs: &[PhdrSpec], tail_payload: &[u8]) -> Vec<u8> {
        let phoff = ELF64_EHDR_BYTES;
        let ph_table_len = phdrs.len() * ELF64_PHDR_MIN_BYTES;
        let mut buf = vec![0u8; phoff + ph_table_len + tail_payload.len()];

        buf[0..4].copy_from_slice(&ELF64_MAGIC);
        buf[4] = ELFCLASS64;
        buf[5] = ELFDATA2LSB;
        buf[6] = EV_CURRENT;
        buf[16..18].copy_from_slice(&e_type.to_le_bytes());
        buf[18..20].copy_from_slice(&62u16.to_le_bytes()); // EM_X86_64
        buf[20..24].copy_from_slice(&1u32.to_le_bytes());
        buf[32..40].copy_from_slice(&(phoff as u64).to_le_bytes());
        buf[52..54].copy_from_slice(&(ELF64_EHDR_BYTES as u16).to_le_bytes());
        buf[54..56].copy_from_slice(&(ELF64_PHDR_MIN_BYTES as u16).to_le_bytes());
        buf[56..58].copy_from_slice(&(phdrs.len() as u16).to_le_bytes());

        for (idx, phdr) in phdrs.iter().enumerate() {
            let base = phoff + idx * ELF64_PHDR_MIN_BYTES;
            buf[base..base + 4].copy_from_slice(&phdr.p_type.to_le_bytes());
            buf[base + 8..base + 16].copy_from_slice(&phdr.p_offset.to_le_bytes());
            buf[base + 32..base + 40].copy_from_slice(&phdr.p_filesz.to_le_bytes());
        }

        buf[phoff + ph_table_len..].copy_from_slice(tail_payload);
        buf
    }

    fn encode_dyn_entries(entries: &[(u64, u64)]) -> Vec<u8> {
        let mut out = Vec::with_capacity(entries.len() * ELF64_DYN_ENTRY_BYTES);
        for &(tag, val) in entries {
            out.extend_from_slice(&tag.to_le_bytes());
            out.extend_from_slice(&val.to_le_bytes());
        }
        out
    }

    #[test]
    fn clean_static_non_pie_elf64_passes() {
        let payload = b"static-code-segment";
        let payload_off = (ELF64_EHDR_BYTES + ELF64_PHDR_MIN_BYTES) as u64;
        let elf = build_elf64_fixture(
            ET_EXEC,
            &[PhdrSpec {
                p_type: PT_LOAD,
                p_offset: payload_off,
                p_filesz: payload.len() as u64,
            }],
            payload,
        );
        let report = verify_static_elf64_bytes(&elf, "onixos-rescue").expect("clean static ET_EXEC must pass");
        assert_eq!(report.kind, Elf64BinaryKind::EtExec);
        assert_eq!(report.machine, 62);
        assert_eq!(report.phnum, 1);
        assert!(!report.has_pt_dynamic);
        assert_eq!(report.dynamic_entry_count, 0);
        assert_eq!(report.file_bytes, elf.len() as u64);
    }

    #[test]
    fn clean_static_pie_without_needed_or_rpath_passes_and_reports_pt_dynamic() {
        let dyn_bytes = encode_dyn_entries(&[(DT_RELA, 0x1000), (DT_NULL, 0)]);
        let dyn_off = (ELF64_EHDR_BYTES + 2 * ELF64_PHDR_MIN_BYTES) as u64;
        let elf = build_elf64_fixture(
            ET_DYN,
            &[
                PhdrSpec {
                    p_type: PT_LOAD,
                    p_offset: 0,
                    p_filesz: dyn_off + dyn_bytes.len() as u64,
                },
                PhdrSpec {
                    p_type: PT_DYNAMIC,
                    p_offset: dyn_off,
                    p_filesz: dyn_bytes.len() as u64,
                },
            ],
            &dyn_bytes,
        );
        let report = verify_static_elf64_bytes(&elf, "clean-static-pie").expect("clean static-pie must pass");
        assert_eq!(report.kind, Elf64BinaryKind::EtDyn);
        assert!(report.has_pt_dynamic);
        assert_eq!(report.dynamic_entry_count, 1);
    }

    #[test]
    fn elf64_with_pt_interp_fails_closed() {
        let interp = b"/nix/store/00000000000000000000000000000000-glibc/lib/ld-linux-x86-64.so.2\0";
        let interp_off = (ELF64_EHDR_BYTES + 2 * ELF64_PHDR_MIN_BYTES) as u64;
        let elf = build_elf64_fixture(
            ET_DYN,
            &[
                PhdrSpec {
                    p_type: PT_LOAD,
                    p_offset: 0,
                    p_filesz: interp_off + interp.len() as u64,
                },
                PhdrSpec {
                    p_type: PT_INTERP,
                    p_offset: interp_off,
                    p_filesz: interp.len() as u64,
                },
            ],
            interp,
        );
        let err = verify_static_elf64_bytes(&elf, "dynamic-app").expect_err("PT_INTERP must fail closed");
        let msg = err.to_string();
        assert!(msg.contains("PT_INTERP (3)"), "unexpected error: {msg}");
        assert!(msg.contains("ld-linux-x86-64.so.2"), "expected diagnostic interp path: {msg}");
    }

    #[test]
    fn elf64_static_pie_with_dt_runpath_fails_closed() {
        let dyn_bytes = encode_dyn_entries(&[(DT_RELA, 0x1000), (DT_RUNPATH, 0x42), (DT_NULL, 0)]);
        let dyn_off = (ELF64_EHDR_BYTES + 2 * ELF64_PHDR_MIN_BYTES) as u64;
        let elf = build_elf64_fixture(
            ET_DYN,
            &[
                PhdrSpec {
                    p_type: PT_LOAD,
                    p_offset: 0,
                    p_filesz: dyn_off + dyn_bytes.len() as u64,
                },
                PhdrSpec {
                    p_type: PT_DYNAMIC,
                    p_offset: dyn_off,
                    p_filesz: dyn_bytes.len() as u64,
                },
            ],
            &dyn_bytes,
        );
        let err = verify_static_elf64_bytes(&elf, "nix-musl-static-pie").expect_err("DT_RUNPATH must fail closed");
        let msg = err.to_string();
        assert!(msg.contains("DT_RUNPATH (29)"), "unexpected error: {msg}");
        assert!(msg.contains("static-pie (ET_DYN)"), "expected static-pie diagnostic: {msg}");
    }

    #[test]
    fn elf64_with_dt_rpath_fails_closed() {
        let dyn_bytes = encode_dyn_entries(&[(DT_RPATH, 0x20), (DT_NULL, 0)]);
        let dyn_off = (ELF64_EHDR_BYTES + ELF64_PHDR_MIN_BYTES) as u64;
        let elf = build_elf64_fixture(
            ET_EXEC,
            &[PhdrSpec {
                p_type: PT_DYNAMIC,
                p_offset: dyn_off,
                p_filesz: dyn_bytes.len() as u64,
            }],
            &dyn_bytes,
        );
        let err = verify_static_elf64_bytes(&elf, "rpath-bin").expect_err("DT_RPATH must fail closed");
        let msg = err.to_string();
        assert!(msg.contains("DT_RPATH (15)"), "unexpected error: {msg}");
    }

    #[test]
    fn elf64_with_dt_needed_fails_closed() {
        let dyn_bytes = encode_dyn_entries(&[(DT_NEEDED, 0x10), (DT_NULL, 0)]);
        let dyn_off = (ELF64_EHDR_BYTES + ELF64_PHDR_MIN_BYTES) as u64;
        let elf = build_elf64_fixture(
            ET_DYN,
            &[PhdrSpec {
                p_type: PT_DYNAMIC,
                p_offset: dyn_off,
                p_filesz: dyn_bytes.len() as u64,
            }],
            &dyn_bytes,
        );
        let err = verify_static_elf64_bytes(&elf, "needed-bin").expect_err("DT_NEEDED must fail closed");
        let msg = err.to_string();
        assert!(msg.contains("DT_NEEDED (1)"), "unexpected error: {msg}");
        assert!(msg.contains("static-pie (ET_DYN)"), "expected static-pie diagnostic: {msg}");
    }

    #[test]
    fn truncated_corrupt_and_overflow_elf64_buffers_fail_closed() {
        // 1. Truncated header.
        let err = verify_static_elf64_bytes(b"\x7fELF\x02\x01\x01", "short").expect_err("truncated header must fail");
        assert!(err.to_string().contains("truncated ELF64 header"));

        // 2. Non-ELF script.
        let err = verify_static_elf64_bytes(&[b'#'; 128], "script").expect_err("non-ELF must fail");
        assert!(err.to_string().contains("missing ELF magic"));

        // 3. Overflowing e_phoff.
        let mut overflow_phoff = build_elf64_fixture(
            ET_EXEC,
            &[PhdrSpec {
                p_type: PT_LOAD,
                p_offset: 0,
                p_filesz: 64,
            }],
            &[],
        );
        overflow_phoff[32..40].copy_from_slice(&(u64::MAX - 8).to_le_bytes());
        let err = verify_static_elf64_bytes(&overflow_phoff, "overflow-phoff").expect_err("e_phoff overflow must fail");
        assert!(err.to_string().contains("overflow"), "unexpected error: {err}");

        // 4. Out-of-bounds e_phoff.
        let mut oob_phoff = build_elf64_fixture(
            ET_EXEC,
            &[PhdrSpec {
                p_type: PT_LOAD,
                p_offset: 0,
                p_filesz: 64,
            }],
            &[],
        );
        oob_phoff[32..40].copy_from_slice(&4096u64.to_le_bytes());
        let err = verify_static_elf64_bytes(&oob_phoff, "oob-phoff").expect_err("OOB e_phoff must fail");
        assert!(err.to_string().contains("exceeds file size"), "unexpected error: {err}");

        // 5. Too-small e_phentsize (< 56).
        let mut small_phentsize = build_elf64_fixture(
            ET_EXEC,
            &[PhdrSpec {
                p_type: PT_LOAD,
                p_offset: 0,
                p_filesz: 64,
            }],
            &[],
        );
        small_phentsize[54..56].copy_from_slice(&32u16.to_le_bytes());
        let err =
            verify_static_elf64_bytes(&small_phentsize, "small-phentsize").expect_err("small e_phentsize must fail");
        assert!(err.to_string().contains("smaller than Elf64_Phdr minimum"), "unexpected error: {err}");

        // 6. Wrong EI_CLASS (32-bit ELF).
        let mut elf32 = build_elf64_fixture(
            ET_EXEC,
            &[PhdrSpec {
                p_type: PT_LOAD,
                p_offset: 0,
                p_filesz: 64,
            }],
            &[],
        );
        elf32[4] = 1;
        let err = verify_static_elf64_bytes(&elf32, "elf32").expect_err("32-bit ELF must fail");
        assert!(err.to_string().contains("EI_CLASS=1"), "unexpected error: {err}");

        // 7. PT_DYNAMIC p_offset + p_filesz overflow.
        let overflow_dyn = build_elf64_fixture(
            ET_DYN,
            &[PhdrSpec {
                p_type: PT_DYNAMIC,
                p_offset: u64::MAX - 8,
                p_filesz: 16,
            }],
            &[],
        );
        let err = verify_static_elf64_bytes(&overflow_dyn, "overflow-dyn").expect_err("PT_DYNAMIC overflow must fail");
        assert!(err.to_string().contains("PT_DYNAMIC (2) offset+size overflow"), "unexpected error: {err}");
    }

    #[test]
    fn staged_directory_walk_verifies_bin_and_rejects_symlinks_and_scripts() {
        let temp = tempfile::tempdir().expect("tempdir");
        let staged = temp.path().join("rescue-pkg");
        fs::create_dir_all(staged.join("bin")).expect("mkdir bin");
        fs::create_dir_all(staged.join("share")).expect("mkdir share");
        fs::write(staged.join("share/README"), b"static rescue tools\n").expect("write readme");

        let clean_elf = build_elf64_fixture(
            ET_EXEC,
            &[PhdrSpec {
                p_type: PT_LOAD,
                p_offset: 0,
                p_filesz: 64,
            }],
            b"ok",
        );
        fs::write(staged.join("bin/onixos-rescue"), &clean_elf).expect("write static binary");

        let ok = verify_static_elf64_staged_path(&staged).expect("clean staged dir must pass");
        assert_eq!(ok.verified_binaries.len(), 1);
        assert!(!ok.verified_binaries[0].has_pt_dynamic);

        // Adding a shell script inside bin/ must fail closed.
        let wrapper = staged.join("bin/wrapper");
        fs::write(&wrapper, b"#!/nix/store/abc-bash/bin/bash\nexit 0\n").expect("write wrapper");
        let script_err = verify_static_elf64_staged_path(&staged).expect_err("script in bin/ must fail");
        assert!(
            script_err.to_string().contains("truncated ELF64 header")
                || script_err.to_string().contains("missing ELF magic")
        );
        fs::remove_file(&wrapper).expect("remove wrapper");

        // Adding a symlink inside bin/ must fail closed.
        #[cfg(unix)]
        {
            let link = staged.join("bin/alias");
            std::os::unix::fs::symlink("onixos-rescue", &link).expect("create symlink");
            let sym_err = verify_static_elf64_staged_path(&staged).expect_err("symlink in bin/ must fail");
            assert!(sym_err.to_string().contains("symlinks are forbidden"), "unexpected error: {sym_err}");
            fs::remove_file(&link).expect("remove symlink");
        }
    }
}
