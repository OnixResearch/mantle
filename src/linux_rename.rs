//! Linux atomic no-replace rename and Copy-on-Write (`FICLONE`) syscall shell.
//!
//! Rust's `libc` crate does not expose the `renameat2` function or `FICLONE`
//! ioctl on every libc target even when the Linux kernel syscall is available.
//! Keep the unsafe ABI boundary in one place, preserving `RENAME_NOREPLACE`
//! publication semantics and zero-copy CoW cloning (`FICLONE` reflink ->
//! canonical read-only hardlink fallback -> byte copy).

#[cfg(target_os = "linux")]
use std::ffi::CStr;
#[cfg(target_os = "linux")]
use std::ffi::CString;
use std::fs;
use std::fs::File;
use std::fs::OpenOptions;
use std::io;
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
#[cfg(target_os = "linux")]
use std::os::fd::RawFd;
#[cfg(target_os = "linux")]
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

#[cfg(target_os = "linux")]
const FICLONE_IOCTL: libc::Ioctl = 0x4004_9409 as libc::Ioctl;
#[cfg(unix)]
const CANONICAL_READONLY_PLAIN_MODE: u32 = 0o444;
#[cfg(unix)]
const CANONICAL_READONLY_EXEC_MODE: u32 = 0o555;

/// Result of a zero-copy Copy-on-Write file clone via [`clone_file_cow`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CowCloneOutcome {
    /// True kernel Copy-on-Write reflink (`FICLONE` ioctl): distinct inode sharing data extents.
    Reflinked,
    /// Zero-copy hardlink fallback for already-canonical read-only (`0444`/`0555`) source files.
    ///
    /// Callers MUST NEVER write to or `chmod` a destination file after receiving `Hardlinked`,
    /// because it shares the source inode.
    Hardlinked,
    /// Full byte copy into a freshly allocated inode.
    Copied,
}

/// Zero-copy clones an untouched regular file `src` to a brand-new path `dst`.
///
/// Strategy (fail-closed if `dst` already exists or `src` is not a regular file):
/// 1. On Linux, attempts `ioctl(dst_fd, FICLONE, src_fd)` for a true kernel CoW reflink (Btrfs,
///    XFS, ZFS with block cloning, overlayfs) -> [`CowCloneOutcome::Reflinked`].
/// 2. If `FICLONE` is unsupported (`EOPNOTSUPP`, `EXDEV`, `EINVAL`, `ENOSYS`, `ENOTTY`, `EPERM`,
///    `ETXTBSY`) and `src` ALREADY has canonical read-only immutable store permissions (`0444` or
///    `0555`, zero write or special bits), attempts `fs::hard_link(src, dst)` ->
///    [`CowCloneOutcome::Hardlinked`].
/// 3. Falls back to streaming byte copy into a fresh inode -> [`CowCloneOutcome::Copied`].
///
/// # Caller Safety Invariant
/// Only call `clone_file_cow` for files that will NOT be modified or `chmod`ed in place after
/// cloning, because the `Hardlinked` outcome shares the source inode.
pub(crate) fn clone_file_cow(src: &Path, dst: &Path) -> io::Result<CowCloneOutcome> {
    assert!(!src.as_os_str().is_empty(), "cow clone source path must not be empty");
    assert!(!dst.as_os_str().is_empty(), "cow clone destination path must not be empty");

    let src_meta = fs::symlink_metadata(src)?;
    if !src_meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("cow clone source '{}' must be a regular file", src.display()),
        ));
    }

    let mut src_file = File::open(src)?;

    #[cfg(target_os = "linux")]
    if try_ficlone_regular_file(&src_file, &src_meta, dst)? {
        return Ok(CowCloneOutcome::Reflinked);
    }

    #[cfg(unix)]
    if is_canonical_readonly_mode(&src_meta) && try_hardlink_readonly_file(src, dst)? {
        return Ok(CowCloneOutcome::Hardlinked);
    }

    copy_regular_file_fresh(&mut src_file, &src_meta, dst)?;
    Ok(CowCloneOutcome::Copied)
}

#[cfg(target_os = "linux")]
fn try_ficlone_regular_file(src_file: &File, src_meta: &fs::Metadata, dst: &Path) -> io::Result<bool> {
    let dst_file = OpenOptions::new().write(true).create_new(true).open(dst)?;
    // SAFETY: `dst_file` is an open writable regular file descriptor and `src_file` is an open
    // readable regular file descriptor, both live for the duration of this call. Linux `FICLONE`
    // (`_IOW(0x94, 9, int)`) takes the source fd as a `c_int` value with no pointer dereference.
    let rc = unsafe { libc::ioctl(dst_file.as_raw_fd(), FICLONE_IOCTL, src_file.as_raw_fd()) };
    if rc == 0 {
        drop(dst_file);
        if let Err(err) = fs::set_permissions(dst, src_meta.permissions()) {
            let _ = fs::remove_file(dst);
            return Err(err);
        }
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    let raw = err.raw_os_error();
    drop(dst_file);
    let _ = fs::remove_file(dst);
    if matches!(
        raw,
        Some(libc::EOPNOTSUPP | libc::EXDEV | libc::EINVAL | libc::ENOSYS | libc::ENOTTY | libc::EPERM | libc::ETXTBSY)
    ) {
        return Ok(false);
    }
    Err(err)
}

#[cfg(unix)]
fn is_canonical_readonly_mode(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    matches!(meta.permissions().mode() & 0o7777, CANONICAL_READONLY_PLAIN_MODE | CANONICAL_READONLY_EXEC_MODE)
}

#[cfg(unix)]
fn try_hardlink_readonly_file(src: &Path, dst: &Path) -> io::Result<bool> {
    match fs::hard_link(src, dst) {
        Ok(()) => Ok(true),
        Err(err) => {
            if matches!(
                err.raw_os_error(),
                Some(
                    libc::EXDEV
                        | libc::EMLINK
                        | libc::EPERM
                        | libc::EACCES
                        | libc::EOPNOTSUPP
                        | libc::ENOSYS
                        | libc::EINVAL
                )
            ) {
                Ok(false)
            } else {
                Err(err)
            }
        }
    }
}

fn copy_regular_file_fresh(src_file: &mut File, src_meta: &fs::Metadata, dst: &Path) -> io::Result<()> {
    let mut dst_file = OpenOptions::new().write(true).create_new(true).open(dst)?;
    if let Err(err) = io::copy(src_file, &mut dst_file) {
        drop(dst_file);
        let _ = fs::remove_file(dst);
        return Err(err);
    }
    drop(dst_file);
    if let Err(err) = fs::set_permissions(dst, src_meta.permissions()) {
        let _ = fs::remove_file(dst);
        return Err(err);
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) fn rename_no_replace(
    source_directory_fd: RawFd,
    source: &CStr,
    destination_directory_fd: RawFd,
    destination: &CStr,
) -> std::io::Result<()> {
    assert!(!source.to_bytes().is_empty(), "rename source must not be empty");
    assert!(!destination.to_bytes().is_empty(), "rename destination must not be empty");

    // SAFETY: both path pointers come from live CStr values. The directory file
    // descriptors are supplied by the caller and remain live for the call.
    // Linux RENAME_NOREPLACE makes publication one race-free no-clobber step.
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            source_directory_fd,
            source.as_ptr(),
            destination_directory_fd,
            destination.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        return Ok(());
    }
    Err(std::io::Error::last_os_error())
}

#[cfg(target_os = "linux")]
pub(crate) fn rename_path_no_replace(source: &Path, destination: &Path) -> std::io::Result<()> {
    assert!(!source.as_os_str().is_empty(), "rename source path must not be empty");
    assert!(!destination.as_os_str().is_empty(), "rename destination path must not be empty");
    let source_parent = source
        .parent()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "rename source has no parent"))?;
    let destination_parent = destination
        .parent()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "rename destination has no parent"))?;
    let source_name = source
        .file_name()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "rename source has no file name"))?;
    let destination_name = destination
        .file_name()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "rename destination has no file name"))?;
    let source_directory = File::open(source_parent)?;
    let destination_directory = File::open(destination_parent)?;
    let source_name = CString::new(source_name.as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "rename source contains NUL"))?;
    let destination_name = CString::new(destination_name.as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "rename destination contains NUL"))?;
    rename_no_replace(source_directory.as_raw_fd(), &source_name, destination_directory.as_raw_fd(), &destination_name)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn rename_path_no_replace(_source: &Path, _destination: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "atomic no-replace path publication requires Linux renameat2",
    ))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::ffi::CString;
    use std::fs;
    use std::fs::File;
    use std::os::fd::AsRawFd;

    const SOURCE_NAME: &str = "source";
    const DESTINATION_NAME: &str = "destination";
    const SOURCE_CONTENT: &str = "source-content";
    const DESTINATION_CONTENT: &str = "destination-content";

    #[test]
    fn rename_no_replace_moves_source_atomically_when_destination_is_absent() {
        let root = tempfile::tempdir().unwrap();
        let parent = File::open(root.path()).unwrap();
        let source_path = root.path().join(SOURCE_NAME);
        let destination_path = root.path().join(DESTINATION_NAME);
        fs::write(&source_path, SOURCE_CONTENT).unwrap();
        assert!(source_path.is_file());
        assert!(!destination_path.exists());

        super::rename_no_replace(
            parent.as_raw_fd(),
            &CString::new(SOURCE_NAME).unwrap(),
            parent.as_raw_fd(),
            &CString::new(DESTINATION_NAME).unwrap(),
        )
        .unwrap();

        assert!(!source_path.exists());
        assert_eq!(fs::read_to_string(destination_path).unwrap(), SOURCE_CONTENT);
    }

    #[test]
    fn rename_no_replace_preserves_both_files_when_destination_exists() {
        let root = tempfile::tempdir().unwrap();
        let parent = File::open(root.path()).unwrap();
        let source_path = root.path().join(SOURCE_NAME);
        let destination_path = root.path().join(DESTINATION_NAME);
        fs::write(&source_path, SOURCE_CONTENT).unwrap();
        fs::write(&destination_path, DESTINATION_CONTENT).unwrap();
        assert!(source_path.is_file());
        assert!(destination_path.is_file());

        let error = super::rename_no_replace(
            parent.as_raw_fd(),
            &CString::new(SOURCE_NAME).unwrap(),
            parent.as_raw_fd(),
            &CString::new(DESTINATION_NAME).unwrap(),
        )
        .unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(source_path).unwrap(), SOURCE_CONTENT);
        assert_eq!(fs::read_to_string(destination_path).unwrap(), DESTINATION_CONTENT);
    }

    #[test]
    fn clone_file_cow_zero_copy_clones_canonical_readonly_file_without_mutating_source() {
        use std::os::unix::fs::MetadataExt;
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let src = root.path().join("readonly-2mb.bin");
        let dst = root.path().join("cloned-2mb.bin");
        let payload = vec![0xA5u8; 2 * 1024 * 1024];
        fs::write(&src, &payload).unwrap();
        fs::set_permissions(&src, fs::Permissions::from_mode(0o444)).unwrap();

        let src_before = fs::symlink_metadata(&src).unwrap();
        let outcome = super::clone_file_cow(&src, &dst).unwrap();
        assert!(
            matches!(outcome, super::CowCloneOutcome::Reflinked | super::CowCloneOutcome::Hardlinked),
            "expected zero-copy Reflinked or Hardlinked for canonical 0444 source, got {outcome:?}"
        );

        let src_after = fs::symlink_metadata(&src).unwrap();
        let dst_meta = fs::symlink_metadata(&dst).unwrap();
        assert_eq!(src_before.ino(), src_after.ino());
        assert_eq!(src_before.permissions().mode() & 0o7777, 0o444);
        assert_eq!(src_after.permissions().mode() & 0o7777, 0o444);
        assert_eq!(dst_meta.permissions().mode() & 0o7777, 0o444);
        if outcome == super::CowCloneOutcome::Hardlinked {
            assert_eq!(src_after.ino(), dst_meta.ino());
        }
        assert_eq!(fs::read(&dst).unwrap(), payload);
    }

    #[test]
    fn clone_file_cow_never_hardlinks_writable_file_so_source_mode_is_isolated() {
        use std::os::unix::fs::MetadataExt;
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let src = root.path().join("writable.bin");
        let dst = root.path().join("cloned-writable.bin");
        fs::write(&src, b"mutable-source-bytes").unwrap();
        fs::set_permissions(&src, fs::Permissions::from_mode(0o644)).unwrap();

        let outcome = super::clone_file_cow(&src, &dst).unwrap();
        assert_ne!(outcome, super::CowCloneOutcome::Hardlinked, "writable 0644 file must never be hardlinked");
        let src_meta = fs::symlink_metadata(&src).unwrap();
        let dst_meta = fs::symlink_metadata(&dst).unwrap();
        assert_ne!(src_meta.ino(), dst_meta.ino());

        // Chmodding dst must not mutate src permissions.
        fs::set_permissions(&dst, fs::Permissions::from_mode(0o444)).unwrap();
        assert_eq!(fs::symlink_metadata(&src).unwrap().permissions().mode() & 0o7777, 0o644);
        assert_eq!(fs::symlink_metadata(&dst).unwrap().permissions().mode() & 0o7777, 0o444);
    }

    #[test]
    fn clone_file_cow_fails_closed_when_destination_already_exists() {
        let root = tempfile::tempdir().unwrap();
        let src = root.path().join(SOURCE_NAME);
        let dst = root.path().join(DESTINATION_NAME);
        fs::write(&src, SOURCE_CONTENT).unwrap();
        fs::write(&dst, DESTINATION_CONTENT).unwrap();

        let err = super::clone_file_cow(&src, &dst).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&src).unwrap(), SOURCE_CONTENT);
        assert_eq!(fs::read_to_string(&dst).unwrap(), DESTINATION_CONTENT);
    }
}
