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

use std::collections::VecDeque;
use std::ffi::OsString;
use std::fs;
use std::io::Cursor;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use serde::Serialize;

use crate::Error;
use crate::ingest::validate_source_path_no_traversal;

/// Standard 4-byte ELF magic prefix (`\x7fELF`).
pub const ELF64_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
/// `EI_CLASS` value for 32-bit ELF (`ELFCLASS32`).
pub const ELFCLASS32: u8 = 1;
/// `EI_CLASS` value for 64-bit ELF (`ELFCLASS64`).
pub const ELFCLASS64: u8 = 2;
/// `EI_DATA` value for little-endian ELF (`ELFDATA2LSB`).
pub const ELFDATA2LSB: u8 = 1;
/// `EI_VERSION` value for current ELF version (`EV_CURRENT`).
pub const EV_CURRENT: u8 = 1;
/// `e_machine` value for AMD x86-64 (`EM_X86_64`).
pub const EM_X86_64: u16 = 62;
/// `e_machine` value for ARM 64-bit / AArch64 (`EM_AARCH64`).
pub const EM_AARCH64: u16 = 183;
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

const MAX_SYMLINK_ESCAPE_HOPS: u32 = 16;

/// Target ELF64 little-endian ISA enforced by `--verify-elf-arch`.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Elf64TargetArch {
    X86_64,
    Aarch64,
}

impl Elf64TargetArch {
    /// Parse a CLI or policy architecture identifier (`x86_64` or `aarch64`).
    pub fn parse(raw: &str) -> Result<Self, Error> {
        match raw {
            "x86_64" => Ok(Self::X86_64),
            "aarch64" => Ok(Self::Aarch64),
            other => {
                Err(Error::Store(format!("unsupported ELF architecture '{other}' (expected 'x86_64' or 'aarch64')")))
            }
        }
    }

    /// Expected `e_machine` constant (`EM_X86_64 = 62` or `EM_AARCH64 = 183`).
    pub const fn expected_e_machine(self) -> u16 {
        match self {
            Self::X86_64 => EM_X86_64,
            Self::Aarch64 => EM_AARCH64,
        }
    }

    /// Canonical lowercase label (`x86_64` or `aarch64`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::X86_64 => "x86_64",
            Self::Aarch64 => "aarch64",
        }
    }
}

/// Verified ELF64 architecture metadata for one inspected ELF file.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Elf64ArchFileReport {
    pub path: String,
    pub machine: u16,
    pub elf_class: u8,
    pub elf_data: u8,
    pub file_bytes: u64,
}

/// Verified ELF64 architecture gate summary for a staged file or directory tree.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct Elf64ArchStagedReport {
    pub root: String,
    pub expected_arch: Elf64TargetArch,
    pub verified_elf_files: Vec<Elf64ArchFileReport>,
}

/// Verify an in-memory ELF buffer satisfies `ELFCLASS64`, `ELFDATA2LSB`, and `expected` ISA.
pub fn verify_elf_arch_bytes(
    bytes: &[u8],
    expected: Elf64TargetArch,
    label: &str,
) -> Result<Elf64ArchFileReport, Error> {
    assert!(!label.is_empty(), "ELF arch verifier label must not be empty");
    let file_len = u64::try_from(bytes.len())
        .map_err(|_| Error::Store(format!("ELF arch gate rejected '{label}': buffer length exceeds u64")))?;
    let mut cursor = Cursor::new(bytes);
    verify_elf_arch_reader(&mut cursor, file_len, expected, label)
}

/// Verify one regular non-symlink ELF file on disk satisfies `ELFCLASS64`, `ELFDATA2LSB`,
/// and `expected` ISA (`EM_X86_64` or `EM_AARCH64`).
pub fn verify_elf_arch_file(path: &Path, expected: Elf64TargetArch) -> Result<Elf64ArchFileReport, Error> {
    validate_source_path_no_traversal(path)?;
    let label = path.display().to_string();
    let meta = fs::symlink_metadata(path)
        .map_err(|error| Error::Store(format!("ELF arch gate cannot inspect '{label}': {error}")))?;
    if meta.file_type().is_symlink() {
        return Err(Error::Store(format!("ELF arch gate rejected '{label}': expected regular file, found symlink")));
    }
    if !meta.file_type().is_file() {
        return Err(Error::Store(format!("ELF arch gate rejected '{label}': expected regular file")));
    }
    let mut file =
        fs::File::open(path).map_err(|error| Error::Store(format!("ELF arch gate cannot open '{label}': {error}")))?;
    let opened_meta = file
        .metadata()
        .map_err(|error| Error::Store(format!("ELF arch gate cannot stat opened '{label}': {error}")))?;
    if !opened_meta.file_type().is_file() {
        return Err(Error::Store(format!("ELF arch gate rejected '{label}': opened target is not a regular file")));
    }
    let file_len = opened_meta.len();
    if file_len > MAX_STATIC_ELF64_FILE_BYTES {
        return Err(Error::Store(format!(
            "ELF arch gate rejected '{label}': file size {file_len} exceeds bound {MAX_STATIC_ELF64_FILE_BYTES} bytes"
        )));
    }
    verify_elf_arch_reader(&mut file, file_len, expected, &label)
}

/// Scan every regular ELF file in `root` (single file or directory tree), verifying
/// `EI_CLASS == ELFCLASS64`, `EI_DATA == ELFDATA2LSB`, and `e_machine == expected`
/// while rejecting any symlink that escapes `root`.
pub fn verify_elf_arch_staged_path(root: &Path, expected: Elf64TargetArch) -> Result<Elf64ArchStagedReport, Error> {
    validate_source_path_no_traversal(root)?;
    let root_label = root.display().to_string();
    let meta = fs::symlink_metadata(root)
        .map_err(|error| Error::Store(format!("ELF arch gate cannot inspect staged path '{root_label}': {error}")))?;
    if meta.file_type().is_symlink() {
        return Err(Error::Store(format!(
            "ELF arch gate rejected staged path '{root_label}': root symlinks are forbidden"
        )));
    }
    if meta.file_type().is_file() {
        let mut verified_elf_files = Vec::new();
        if file_starts_with_elf_magic(root)? {
            verified_elf_files.push(verify_elf_arch_file(root, expected)?);
        }
        return Ok(Elf64ArchStagedReport {
            root: root_label,
            expected_arch: expected,
            verified_elf_files,
        });
    }
    if !meta.file_type().is_dir() {
        return Err(Error::Store(format!(
            "ELF arch gate rejected staged path '{root_label}': expected regular file or directory"
        )));
    }

    let canonical_root = fs::canonicalize(root).map_err(|error| {
        Error::Store(format!("ELF arch gate cannot canonicalize staged root '{root_label}': {error}"))
    })?;
    let mut verified_elf_files = Vec::new();
    let mut visited_entries: usize = 0;
    walk_elf_arch_dir(root, &canonical_root, expected, &mut visited_entries, &mut verified_elf_files)?;

    assert!(visited_entries <= MAX_ELF64_WALK_ENTRIES, "ELF arch walk must remain bounded");
    Ok(Elf64ArchStagedReport {
        root: root_label,
        expected_arch: expected,
        verified_elf_files,
    })
}

fn walk_elf_arch_dir(
    root: &Path,
    canonical_root: &Path,
    expected: Elf64TargetArch,
    visited_entries: &mut usize,
    verified_elf_files: &mut Vec<Elf64ArchFileReport>,
) -> Result<(), Error> {
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    while let Some((dir_path, depth)) = stack.pop() {
        if depth > MAX_ELF64_WALK_DEPTH {
            return Err(Error::Store(format!(
                "ELF arch gate rejected '{}': directory depth exceeds limit {MAX_ELF64_WALK_DEPTH}",
                dir_path.display()
            )));
        }
        let entries = sorted_dir_entries(&dir_path)?;
        let mut child_dirs = Vec::new();
        for entry_path in entries {
            bump_walk_entries(visited_entries, root)?;
            let meta = fs::symlink_metadata(&entry_path).map_err(|error| {
                Error::Store(format!("ELF arch gate cannot inspect '{}': {error}", entry_path.display()))
            })?;
            let file_type = meta.file_type();
            if file_type.is_symlink() {
                validate_symlink_stays_within_root(&entry_path, root, canonical_root)?;
                continue;
            }
            if file_type.is_dir() {
                child_dirs.push(entry_path);
            } else if file_type.is_file() && file_starts_with_elf_magic(&entry_path)? {
                verified_elf_files.push(verify_elf_arch_file(&entry_path, expected)?);
            }
        }
        for child_dir in child_dirs.into_iter().rev() {
            stack.push((child_dir, depth.saturating_add(1)));
        }
    }
    Ok(())
}

const MAX_SYMLINK_RESOLUTION_STEPS: u32 = 4_096;

enum PendingPathStep {
    CurDir,
    ParentDir,
    Normal(OsString),
}

/// Validate that a symlink inside `root` cannot resolve outside `root` / `canonical_root`.
///
/// Resolves component-by-component from `root`, expanding every intermediate symlink component
/// before applying any subsequent `..` (matching POSIX path resolution semantics). Fails closed
/// if any `..` pops above `root`, if any expanded symlink target is absolute, if the symlink hop
/// or step budget is exceeded, or if `fs::canonicalize` resolves outside `canonical_root`.
pub fn validate_symlink_stays_within_root(
    symlink_path: &Path,
    root: &Path,
    canonical_root: &Path,
) -> Result<(), Error> {
    let rel_start = symlink_path.strip_prefix(root).map_err(|_| {
        Error::Store(format!(
            "ELF arch gate rejected '{}': symlink is outside staged root '{}'",
            symlink_path.display(),
            root.display()
        ))
    })?;

    let mut pending: VecDeque<PendingPathStep> = VecDeque::new();
    push_relative_steps_back(rel_start, symlink_path, root, &mut pending)?;
    assert!(!pending.is_empty(), "validated symlink path must contain at least one relative component");

    let mut resolved: Vec<OsString> = Vec::new();
    let mut hops: u32 = 0;
    let mut steps: u32 = 0;

    while let Some(step) = pending.pop_front() {
        steps = steps.saturating_add(1);
        if steps > MAX_SYMLINK_RESOLUTION_STEPS {
            return Err(Error::Store(format!(
                "ELF arch gate rejected '{}': symlink resolution exceeded step limit {MAX_SYMLINK_RESOLUTION_STEPS}",
                symlink_path.display()
            )));
        }
        match step {
            PendingPathStep::CurDir => {}
            PendingPathStep::ParentDir => {
                if resolved.pop().is_none() {
                    return Err(Error::Store(format!(
                        "ELF arch gate rejected '{}': symlink resolution with '..' escapes staged root '{}'",
                        symlink_path.display(),
                        root.display()
                    )));
                }
            }
            PendingPathStep::Normal(segment) => {
                resolved.push(segment);
                let candidate = join_segments_under_root(root, &resolved);
                match fs::symlink_metadata(&candidate) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        hops = hops.saturating_add(1);
                        if hops > MAX_SYMLINK_ESCAPE_HOPS {
                            return Err(Error::Store(format!(
                                "ELF arch gate rejected '{}': symlink chain exceeds hop limit {MAX_SYMLINK_ESCAPE_HOPS}",
                                symlink_path.display()
                            )));
                        }
                        let target = fs::read_link(&candidate).map_err(|error| {
                            Error::Store(format!(
                                "ELF arch gate cannot read symlink '{}': {error}",
                                candidate.display()
                            ))
                        })?;
                        if target.is_absolute() {
                            return Err(Error::Store(format!(
                                "ELF arch gate rejected '{}': absolute symlink target '{}' escapes staged root '{}'",
                                symlink_path.display(),
                                target.display(),
                                root.display()
                            )));
                        }
                        // Pop the symlink component itself so `resolved` points to its parent dir,
                        // then prepend its target components BEFORE any remaining steps (including `..`).
                        let _ = resolved.pop();
                        prepend_relative_steps(&target, symlink_path, root, &mut pending)?;
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(Error::Store(format!(
                            "ELF arch gate cannot inspect symlink target '{}': {error}",
                            candidate.display()
                        )));
                    }
                }
            }
        }
    }

    // Defense-in-depth: if the OS can canonicalize either `symlink_path` or the resolved target,
    // both MUST stay strictly inside `canonical_root`.
    let final_candidate = join_segments_under_root(root, &resolved);
    for check_path in [symlink_path, final_candidate.as_path()] {
        if let Ok(canonical_target) = fs::canonicalize(check_path)
            && !canonical_target.starts_with(canonical_root)
        {
            return Err(Error::Store(format!(
                "ELF arch gate rejected '{}': symlink resolves to '{}' outside staged root '{}'",
                symlink_path.display(),
                canonical_target.display(),
                canonical_root.display()
            )));
        }
    }
    Ok(())
}

fn push_relative_steps_back(
    path: &Path,
    symlink_path: &Path,
    root: &Path,
    pending: &mut VecDeque<PendingPathStep>,
) -> Result<(), Error> {
    for component in path.components() {
        pending.push_back(convert_relative_component(component, path, symlink_path, root)?);
    }
    Ok(())
}

fn prepend_relative_steps(
    target: &Path,
    symlink_path: &Path,
    root: &Path,
    pending: &mut VecDeque<PendingPathStep>,
) -> Result<(), Error> {
    let mut target_steps = Vec::new();
    for component in target.components() {
        target_steps.push(convert_relative_component(component, target, symlink_path, root)?);
    }
    for step in target_steps.into_iter().rev() {
        pending.push_front(step);
    }
    Ok(())
}

fn convert_relative_component(
    component: Component<'_>,
    source_path: &Path,
    symlink_path: &Path,
    root: &Path,
) -> Result<PendingPathStep, Error> {
    match component {
        Component::CurDir => Ok(PendingPathStep::CurDir),
        Component::ParentDir => Ok(PendingPathStep::ParentDir),
        Component::Normal(part) => Ok(PendingPathStep::Normal(part.to_os_string())),
        Component::RootDir | Component::Prefix(_) => Err(Error::Store(format!(
            "ELF arch gate rejected '{}': absolute symlink target '{}' escapes staged root '{}'",
            symlink_path.display(),
            source_path.display(),
            root.display()
        ))),
    }
}

fn join_segments_under_root(root: &Path, segments: &[OsString]) -> PathBuf {
    let mut path = root.to_path_buf();
    for segment in segments {
        path.push(segment);
    }
    path
}

fn verify_elf_arch_reader<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
    expected: Elf64TargetArch,
    label: &str,
) -> Result<Elf64ArchFileReport, Error> {
    let ehdr_len_u64 = u64::try_from(ELF64_EHDR_BYTES)
        .map_err(|_| Error::Store("internal ELF64 header size conversion overflow".to_string()))?;
    if file_len < ehdr_len_u64 {
        return Err(Error::Store(format!(
            "ELF arch gate rejected '{label}': truncated ELF64 header ({file_len} bytes < {ELF64_EHDR_BYTES})"
        )));
    }
    reader
        .seek(SeekFrom::Start(0))
        .map_err(|error| Error::Store(format!("ELF arch gate failed seeking '{label}': {error}")))?;
    let mut ehdr = [0u8; ELF64_EHDR_BYTES];
    reader.read_exact(&mut ehdr).map_err(|error| {
        Error::Store(format!("ELF arch gate failed reading 64-byte ELF header of '{label}': {error}"))
    })?;
    if ehdr[0..4] != ELF64_MAGIC {
        return Err(Error::Store(format!("ELF arch gate rejected '{label}': missing ELF magic (\\x7fELF)")));
    }
    let elf_class = ehdr[4];
    if elf_class != ELFCLASS64 {
        let class_note = if elf_class == ELFCLASS32 {
            "ELFCLASS32 (32-bit)"
        } else {
            "non-ELF64"
        };
        return Err(Error::Store(format!(
            "ELF arch gate rejected '{label}': EI_CLASS={elf_class} ({class_note}), expected ELFCLASS64 ({ELFCLASS64}) for {}",
            expected.as_str()
        )));
    }
    let elf_data = ehdr[5];
    if elf_data != ELFDATA2LSB {
        return Err(Error::Store(format!(
            "ELF arch gate rejected '{label}': EI_DATA={elf_data}, expected little-endian ELFDATA2LSB ({ELFDATA2LSB})"
        )));
    }
    if ehdr[6] != EV_CURRENT {
        return Err(Error::Store(format!(
            "ELF arch gate rejected '{label}': EI_VERSION={}, expected EV_CURRENT ({EV_CURRENT})",
            ehdr[6]
        )));
    }
    let machine = read_u16_le(&ehdr, 18, label)?;
    let expected_machine = expected.expected_e_machine();
    if machine != expected_machine {
        return Err(Error::Store(format!(
            "ELF arch gate rejected '{label}': e_machine={machine} does not match expected {} (e_machine={expected_machine})",
            expected.as_str()
        )));
    }
    assert_eq!(elf_class, ELFCLASS64);
    assert_eq!(machine, expected_machine);
    Ok(Elf64ArchFileReport {
        path: label.to_string(),
        machine,
        elf_class,
        elf_data,
        file_bytes: file_len,
    })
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

    fn build_elf_header_fixture(elf_class: u8, elf_data: u8, e_type: u16, e_machine: u16) -> Vec<u8> {
        let mut buf = vec![0u8; ELF64_EHDR_BYTES];
        buf[0..4].copy_from_slice(&ELF64_MAGIC);
        buf[4] = elf_class;
        buf[5] = elf_data;
        buf[6] = EV_CURRENT;
        buf[16..18].copy_from_slice(&e_type.to_le_bytes());
        buf[18..20].copy_from_slice(&e_machine.to_le_bytes());
        buf
    }

    #[test]
    fn elf_arch_gate_accepts_valid_x86_64_and_aarch64_and_rejects_elf32_and_wrong_isa() {
        let x86_64_so = build_elf_header_fixture(ELFCLASS64, ELFDATA2LSB, ET_DYN, EM_X86_64);
        let aarch64_so = build_elf_header_fixture(ELFCLASS64, ELFDATA2LSB, ET_DYN, EM_AARCH64);
        let elf32_libstdcxx = build_elf_header_fixture(ELFCLASS32, ELFDATA2LSB, ET_DYN, 3); // EM_386
        let big_endian_elf = build_elf_header_fixture(ELFCLASS64, 2, ET_DYN, EM_X86_64);

        let x86_ok = verify_elf_arch_bytes(&x86_64_so, Elf64TargetArch::X86_64, "libstdc++.so.6")
            .expect("valid x86_64 ELF64 must pass");
        assert_eq!(x86_ok.machine, EM_X86_64);
        assert_eq!(x86_ok.elf_class, ELFCLASS64);

        let arm_ok = verify_elf_arch_bytes(&aarch64_so, Elf64TargetArch::Aarch64, "libstdc++.so.6")
            .expect("valid aarch64 ELF64 must pass");
        assert_eq!(arm_ok.machine, EM_AARCH64);

        let elf32_err = verify_elf_arch_bytes(&elf32_libstdcxx, Elf64TargetArch::X86_64, "lib/libstdc++.so.6")
            .expect_err("ELFCLASS32 libstdc++.so.6 must be rejected");
        assert!(elf32_err.to_string().contains("ELFCLASS32"), "unexpected error: {elf32_err}");

        let wrong_arm_err = verify_elf_arch_bytes(&aarch64_so, Elf64TargetArch::X86_64, "bin/tern")
            .expect_err("aarch64 binary must fail under x86_64");
        assert!(wrong_arm_err.to_string().contains("e_machine=183"), "unexpected error: {wrong_arm_err}");

        let wrong_x86_err = verify_elf_arch_bytes(&x86_64_so, Elf64TargetArch::Aarch64, "bin/tern")
            .expect_err("x86_64 binary must fail under aarch64");
        assert!(wrong_x86_err.to_string().contains("e_machine=62"), "unexpected error: {wrong_x86_err}");

        let endian_err = verify_elf_arch_bytes(&big_endian_elf, Elf64TargetArch::X86_64, "bin/be")
            .expect_err("big-endian ELF must fail");
        assert!(endian_err.to_string().contains("ELFDATA2LSB"), "unexpected error: {endian_err}");

        assert_eq!(Elf64TargetArch::parse("x86_64").unwrap(), Elf64TargetArch::X86_64);
        assert_eq!(Elf64TargetArch::parse("aarch64").unwrap(), Elf64TargetArch::Aarch64);
        assert!(Elf64TargetArch::parse("i686").is_err());
    }

    #[test]
    fn elf_arch_staged_walk_allows_internal_symlinks_and_rejects_escaping_symlinks_and_32bit_libs() {
        let temp = tempfile::tempdir().expect("tempdir");
        let staged = temp.path().join("tern-pkg");
        let outside = temp.path().join("outside-secret");
        fs::create_dir_all(staged.join("bin")).expect("mkdir bin");
        fs::create_dir_all(staged.join("lib")).expect("mkdir lib");
        fs::write(&outside, b"secret").expect("write outside");

        let x86_bin = build_elf_header_fixture(ELFCLASS64, ELFDATA2LSB, ET_EXEC, EM_X86_64);
        let x86_lib = build_elf_header_fixture(ELFCLASS64, ELFDATA2LSB, ET_DYN, EM_X86_64);
        fs::write(staged.join("bin/tern"), &x86_bin).expect("write bin");
        fs::write(staged.join("lib/libstdc++.so.6.0.33"), &x86_lib).expect("write lib");
        fs::write(staged.join("README.txt"), b"hello\n").expect("write readme");

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("libstdc++.so.6.0.33", staged.join("lib/libstdc++.so.6"))
                .expect("create internal soname symlink");
        }

        let report = verify_elf_arch_staged_path(&staged, Elf64TargetArch::X86_64)
            .expect("valid x86_64 tree with internal symlink must pass");
        assert_eq!(report.verified_elf_files.len(), 2);

        // Relative symlink escaping staged root must fail closed.
        #[cfg(unix)]
        {
            let escape_link = staged.join("lib/escape.so");
            std::os::unix::fs::symlink("../../outside-secret", &escape_link).expect("create escape symlink");
            let escape_err = verify_elf_arch_staged_path(&staged, Elf64TargetArch::X86_64)
                .expect_err("escaping relative symlink must be rejected");
            assert!(escape_err.to_string().contains("escapes staged root"), "unexpected error: {escape_err}");
            fs::remove_file(&escape_link).expect("remove escape symlink");

            // Absolute symlink escaping staged root must fail closed.
            let abs_link = staged.join("lib/abs.so");
            std::os::unix::fs::symlink(&outside, &abs_link).expect("create absolute symlink");
            let abs_err = verify_elf_arch_staged_path(&staged, Elf64TargetArch::X86_64)
                .expect_err("absolute symlink must be rejected");
            assert!(abs_err.to_string().contains("escapes staged root"), "unexpected error: {abs_err}");
            fs::remove_file(&abs_link).expect("remove abs symlink");
        }

        // Sneaking in a 32-bit ELF library fails closed before store admission.
        let elf32_so = build_elf_header_fixture(ELFCLASS32, ELFDATA2LSB, ET_DYN, 3);
        fs::write(staged.join("lib/libstdc++.so.6.0.33"), &elf32_so).expect("write 32-bit lib");
        let elf32_err =
            verify_elf_arch_staged_path(&staged, Elf64TargetArch::X86_64).expect_err("32-bit libstdc++.so.6 must fail");
        assert!(elf32_err.to_string().contains("ELFCLASS32"), "unexpected error: {elf32_err}");
    }

    #[cfg(unix)]
    #[test]
    fn elf_arch_gate_rejects_intermediate_symlink_parent_traversal_and_allows_internal_chains() {
        let temp = tempfile::tempdir().expect("tempdir");
        let staged = temp.path().join("pkg");
        let outside = temp.path().join("outside-secret");
        fs::create_dir_all(staged.join("sub")).expect("mkdir sub");
        fs::create_dir_all(staged.join("lib")).expect("mkdir lib");
        fs::write(&outside, b"top-secret").expect("write outside");

        let x86_lib = build_elf_header_fixture(ELFCLASS64, ELFDATA2LSB, ET_DYN, EM_X86_64);
        fs::write(staged.join("lib/libfoo.so.1.0"), &x86_lib).expect("write real lib");

        // 1. Legitimate internal multi-hop chain: libfoo.so -> libfoo.so.1 -> libfoo.so.1.0.
        std::os::unix::fs::symlink("libfoo.so.1.0", staged.join("lib/libfoo.so.1")).expect("link 1");
        std::os::unix::fs::symlink("libfoo.so.1", staged.join("lib/libfoo.so")).expect("link 2");
        let ok = verify_elf_arch_staged_path(&staged, Elf64TargetArch::X86_64)
            .expect("legitimate internal multi-hop symlink chain must pass");
        assert_eq!(ok.verified_elf_files.len(), 1);

        // 2. Intermediate symlink + `..` escape: sub/up -> .., sub/esc -> up/../outside-secret.
        std::os::unix::fs::symlink("..", staged.join("sub/up")).expect("create sub/up -> ..");
        let esc_secret = staged.join("sub/esc");
        std::os::unix::fs::symlink("up/../outside-secret", &esc_secret).expect("create escape symlink");
        let secret_err = verify_elf_arch_staged_path(&staged, Elf64TargetArch::X86_64)
            .expect_err("intermediate symlink + '..' escaping to outside-secret must fail closed");
        assert!(secret_err.to_string().contains("escapes staged root"), "unexpected error: {secret_err}");
        fs::remove_file(&esc_secret).expect("remove esc");

        // 3. Intermediate symlink + `..` landing on parent of root: sub/esc -> up/..
        std::os::unix::fs::symlink("up/..", &esc_secret).expect("create up/.. escape symlink");
        let parent_err = verify_elf_arch_staged_path(&staged, Elf64TargetArch::X86_64)
            .expect_err("intermediate symlink + '..' landing outside root must fail closed");
        assert!(parent_err.to_string().contains("escapes staged root"), "unexpected error: {parent_err}");
        fs::remove_file(&esc_secret).expect("remove esc");

        // 4. Symlink loop must fail closed via hop budget.
        let loop_a = staged.join("lib/loop_a");
        let loop_b = staged.join("lib/loop_b");
        std::os::unix::fs::symlink("loop_b", &loop_a).expect("loop a");
        std::os::unix::fs::symlink("loop_a", &loop_b).expect("loop b");
        let loop_err =
            verify_elf_arch_staged_path(&staged, Elf64TargetArch::X86_64).expect_err("symlink loop must fail closed");
        assert!(loop_err.to_string().contains("hop limit"), "unexpected error: {loop_err}");
    }
}
