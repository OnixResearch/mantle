//! Live FUSE 3 lazy streaming `/nix/store` filesystem backed by [`LazyStoreBackend`].
//!
//! Exposes a read-only POSIX view of a lazily hydrated closure where:
//! - Metadata operations (`lookup`, `getattr`, `readdir`, `readdirplus`, `readlink`, `statfs`) are
//!   answered directly from [`LazyStoreBackend::table`] in microseconds with **zero NAR
//!   downloads**.
//! - Regular-file `read` operations trigger coalesced, on-demand NAR materialization of **only**
//!   the single owning store path on first read via [`LazyStoreBackend::read`].
//! - All mutating filesystem operations fail closed with `EROFS`.

use std::ffi::CStr;
use std::io;
use std::mem;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::PoisonError;
use std::thread::JoinHandle;
use std::time::Duration;

use fuse_backend_rs::abi::fuse_abi::Attr;
use fuse_backend_rs::abi::fuse_abi::OpenOptions;
use fuse_backend_rs::abi::fuse_abi::stat64;
use fuse_backend_rs::abi::fuse_abi::statvfs64;
use fuse_backend_rs::api::filesystem::Context;
use fuse_backend_rs::api::filesystem::DirEntry;
use fuse_backend_rs::api::filesystem::Entry;
use fuse_backend_rs::api::filesystem::FileSystem;
use fuse_backend_rs::api::filesystem::FsOptions;
use fuse_backend_rs::api::filesystem::ZeroCopyWriter;
use fuse_backend_rs::api::server::Server;
use fuse_backend_rs::transport::FuseChannel;
use fuse_backend_rs::transport::FuseSession;

use crate::Error;
use crate::lazy_store::LazyAttr;
use crate::lazy_store::LazyFileKind;
use crate::lazy_store::LazyStoreBackend;
use crate::lazy_store::StoreError;

/// FUSE filesystem name shown in `/proc/mounts`.
const FUSE_FS_NAME: &str = "mantle-lazy-store";

/// Nix canonical store mtime (seconds since Unix epoch).
const NIX_STORE_MTIME_SECS: u64 = 1;

/// Logical block size reported in `getattr` / `statfs`.
const FUSE_BLKSIZE: u32 = 4096;

/// `st_blocks` unit size (512-byte sectors).
const STAT_SECTOR_BYTES: u64 = 512;

fn os_err(code: libc::c_int) -> io::Error {
    io::Error::from_raw_os_error(code)
}

/// Fail closed with `EROFS` for mutating operations on read-only FUSE filesystems.
pub fn erofs<T>() -> io::Result<T> {
    Err(os_err(libc::EROFS))
}

/// Reject open flags that request write, create, truncate, or append access with `EROFS`.
pub fn reject_write_open_flags(flags: u32) -> io::Result<()> {
    let flags = flags as libc::c_int;
    let accmode = flags & libc::O_ACCMODE;
    if accmode == libc::O_WRONLY
        || accmode == libc::O_RDWR
        || (flags & (libc::O_CREAT | libc::O_TRUNC | libc::O_APPEND)) != 0
    {
        return erofs();
    }
    Ok(())
}

/// Populate a read-only [`statvfs64`] structure with canonical zero free blocks/inodes.
pub fn readonly_statvfs(blksize: u32, blocks: u64, files: u64, namemax: u64) -> statvfs64 {
    // SAFETY: `statvfs64` is a plain C struct with only POD integer fields.
    let mut st: statvfs64 = unsafe { mem::zeroed() };
    let blk = u64::from(blksize);
    st.f_bsize = blk;
    st.f_frsize = blk;
    st.f_blocks = blocks;
    st.f_files = files;
    st.f_flag = libc::ST_RDONLY;
    st.f_namemax = namemax;
    st
}

/// Emit the standard no-op `release`/`releasedir` and fail-closed `EROFS` mutating
/// [`fuse_backend_rs::api::filesystem::FileSystem`] trait methods for read-only FUSE mounts.
#[macro_export]
macro_rules! impl_readonly_fuse_ops {
    () => {
        fn releasedir(
            &self,
            _ctx: &fuse_backend_rs::api::filesystem::Context,
            _inode: Self::Inode,
            _flags: u32,
            _handle: Self::Handle,
        ) -> ::std::io::Result<()> {
            Ok(())
        }

        fn release(
            &self,
            _ctx: &fuse_backend_rs::api::filesystem::Context,
            _inode: Self::Inode,
            _flags: u32,
            _handle: Self::Handle,
            _flush: bool,
            _flock_release: bool,
            _lock_owner: Option<u64>,
        ) -> ::std::io::Result<()> {
            Ok(())
        }

        fn setattr(
            &self,
            _ctx: &fuse_backend_rs::api::filesystem::Context,
            _inode: Self::Inode,
            _attr: fuse_backend_rs::abi::fuse_abi::stat64,
            _handle: Option<Self::Handle>,
            _valid: fuse_backend_rs::abi::fuse_abi::SetattrValid,
        ) -> ::std::io::Result<(fuse_backend_rs::abi::fuse_abi::stat64, ::std::time::Duration)> {
            $crate::lazy_fuse::erofs()
        }

        fn symlink(
            &self,
            _ctx: &fuse_backend_rs::api::filesystem::Context,
            _linkname: &::std::ffi::CStr,
            _parent: Self::Inode,
            _name: &::std::ffi::CStr,
        ) -> ::std::io::Result<fuse_backend_rs::api::filesystem::Entry> {
            $crate::lazy_fuse::erofs()
        }

        fn mknod(
            &self,
            _ctx: &fuse_backend_rs::api::filesystem::Context,
            _inode: Self::Inode,
            _name: &::std::ffi::CStr,
            _mode: u32,
            _rdev: u32,
            _umask: u32,
        ) -> ::std::io::Result<fuse_backend_rs::api::filesystem::Entry> {
            $crate::lazy_fuse::erofs()
        }

        fn mkdir(
            &self,
            _ctx: &fuse_backend_rs::api::filesystem::Context,
            _parent: Self::Inode,
            _name: &::std::ffi::CStr,
            _mode: u32,
            _umask: u32,
        ) -> ::std::io::Result<fuse_backend_rs::api::filesystem::Entry> {
            $crate::lazy_fuse::erofs()
        }

        fn unlink(
            &self,
            _ctx: &fuse_backend_rs::api::filesystem::Context,
            _parent: Self::Inode,
            _name: &::std::ffi::CStr,
        ) -> ::std::io::Result<()> {
            $crate::lazy_fuse::erofs()
        }

        fn rmdir(
            &self,
            _ctx: &fuse_backend_rs::api::filesystem::Context,
            _parent: Self::Inode,
            _name: &::std::ffi::CStr,
        ) -> ::std::io::Result<()> {
            $crate::lazy_fuse::erofs()
        }

        fn rename(
            &self,
            _ctx: &fuse_backend_rs::api::filesystem::Context,
            _olddir: Self::Inode,
            _oldname: &::std::ffi::CStr,
            _newdir: Self::Inode,
            _newname: &::std::ffi::CStr,
            _flags: u32,
        ) -> ::std::io::Result<()> {
            $crate::lazy_fuse::erofs()
        }

        fn link(
            &self,
            _ctx: &fuse_backend_rs::api::filesystem::Context,
            _inode: Self::Inode,
            _newparent: Self::Inode,
            _newname: &::std::ffi::CStr,
        ) -> ::std::io::Result<fuse_backend_rs::api::filesystem::Entry> {
            $crate::lazy_fuse::erofs()
        }

        fn create(
            &self,
            _ctx: &fuse_backend_rs::api::filesystem::Context,
            _parent: Self::Inode,
            _name: &::std::ffi::CStr,
            _args: fuse_backend_rs::abi::fuse_abi::CreateIn,
        ) -> ::std::io::Result<(
            fuse_backend_rs::api::filesystem::Entry,
            Option<Self::Handle>,
            fuse_backend_rs::abi::fuse_abi::OpenOptions,
            Option<u32>,
        )> {
            $crate::lazy_fuse::erofs()
        }

        fn write(
            &self,
            _ctx: &fuse_backend_rs::api::filesystem::Context,
            _inode: Self::Inode,
            _handle: Self::Handle,
            _r: &mut dyn fuse_backend_rs::api::filesystem::ZeroCopyReader,
            _size: u32,
            _offset: u64,
            _lock_owner: Option<u64>,
            _delayed_write: bool,
            _flags: u32,
            _fuse_flags: u32,
        ) -> ::std::io::Result<usize> {
            $crate::lazy_fuse::erofs()
        }

        fn fallocate(
            &self,
            _ctx: &fuse_backend_rs::api::filesystem::Context,
            _inode: Self::Inode,
            _handle: Self::Handle,
            _mode: u32,
            _offset: u64,
            _length: u64,
        ) -> ::std::io::Result<()> {
            $crate::lazy_fuse::erofs()
        }

        fn setxattr(
            &self,
            _ctx: &fuse_backend_rs::api::filesystem::Context,
            _inode: Self::Inode,
            _name: &::std::ffi::CStr,
            _value: &[u8],
            _flags: u32,
        ) -> ::std::io::Result<()> {
            $crate::lazy_fuse::erofs()
        }

        fn removexattr(
            &self,
            _ctx: &fuse_backend_rs::api::filesystem::Context,
            _inode: Self::Inode,
            _name: &::std::ffi::CStr,
        ) -> ::std::io::Result<()> {
            $crate::lazy_fuse::erofs()
        }
    };
}

fn kind_to_fuse_type(kind: LazyFileKind) -> u32 {
    match kind {
        LazyFileKind::Directory => u32::from(libc::DT_DIR),
        LazyFileKind::Regular => u32::from(libc::DT_REG),
        LazyFileKind::Symlink => u32::from(libc::DT_LNK),
    }
}

fn lazy_attr_to_fuse_attr(attr: LazyAttr) -> Attr {
    let type_bits = match attr.kind {
        LazyFileKind::Directory => libc::S_IFDIR,
        LazyFileKind::Regular => libc::S_IFREG,
        LazyFileKind::Symlink => libc::S_IFLNK,
    };
    let blocks = match attr.kind {
        LazyFileKind::Directory => 1,
        LazyFileKind::Regular | LazyFileKind::Symlink => attr.size.div_ceil(STAT_SECTOR_BYTES),
    };
    Attr {
        ino: attr.ino,
        size: attr.size,
        blocks,
        atime: NIX_STORE_MTIME_SECS,
        mtime: NIX_STORE_MTIME_SECS,
        ctime: NIX_STORE_MTIME_SECS,
        atimensec: 0,
        mtimensec: 0,
        ctimensec: 0,
        mode: type_bits | u32::from(attr.perm),
        nlink: attr.nlink.max(1),
        uid: 0,
        gid: 0,
        rdev: 0,
        blksize: FUSE_BLKSIZE,
        flags: 0,
    }
}

fn lazy_attr_to_fuse_entry(attr: LazyAttr) -> Entry {
    let fuse_attr = lazy_attr_to_fuse_attr(attr);
    Entry {
        inode: attr.ino,
        generation: 0,
        attr: fuse_attr.into(),
        attr_flags: 0,
        attr_timeout: Duration::MAX,
        entry_timeout: Duration::MAX,
    }
}

/// Read-only FUSE 3 filesystem backed by [`LazyStoreBackend`].
///
/// Metadata calls (`lookup`, `getattr`, `readdir`, `readdirplus`, `readlink`, `statfs`) are
/// served directly from the in-memory inode table with zero network I/O; file `read` calls
/// materialize only the owning store path on demand.
pub struct LazyFuseFs {
    backend: Arc<LazyStoreBackend>,
    rt_handle: tokio::runtime::Handle,
}

impl std::fmt::Debug for LazyFuseFs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LazyFuseFs").field("backend", &self.backend).finish_non_exhaustive()
    }
}

impl LazyFuseFs {
    /// Construct a FUSE filesystem adapter over `backend` using `rt_handle` for on-demand reads.
    pub fn new(backend: Arc<LazyStoreBackend>, rt_handle: tokio::runtime::Handle) -> Self {
        Self { backend, rt_handle }
    }

    /// Underlying lazy store backend.
    pub fn backend(&self) -> &Arc<LazyStoreBackend> {
        &self.backend
    }

    fn require_dir(&self, inode: u64) -> io::Result<()> {
        match self.backend.table().getattr(inode) {
            Some(attr) if attr.kind == LazyFileKind::Directory => Ok(()),
            Some(_) => Err(os_err(libc::ENOTDIR)),
            None => Err(os_err(libc::ENOENT)),
        }
    }
}

impl FileSystem for LazyFuseFs {
    type Inode = u64;
    type Handle = u64;

    fn init(&self, capable: FsOptions) -> io::Result<FsOptions> {
        let wanted = FsOptions::ASYNC_READ
            | FsOptions::DO_READDIRPLUS
            | FsOptions::READDIRPLUS_AUTO
            | FsOptions::PARALLEL_DIROPS
            | FsOptions::CACHE_SYMLINKS;
        Ok(wanted & capable)
    }

    fn lookup(&self, _ctx: &Context, parent: Self::Inode, name: &CStr) -> io::Result<Entry> {
        self.require_dir(parent)?;
        let Ok(name_str) = name.to_str() else {
            return Err(os_err(libc::ENOENT));
        };
        let attr = self.backend.lookup(parent, name_str).ok_or_else(|| os_err(libc::ENOENT))?;
        Ok(lazy_attr_to_fuse_entry(attr))
    }

    fn getattr(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        _handle: Option<Self::Handle>,
    ) -> io::Result<(stat64, Duration)> {
        let attr = self.backend.getattr(inode).ok_or_else(|| os_err(libc::ENOENT))?;
        Ok((lazy_attr_to_fuse_attr(attr).into(), Duration::MAX))
    }

    fn readlink(&self, _ctx: &Context, inode: Self::Inode) -> io::Result<Vec<u8>> {
        if let Some(target) = self.backend.readlink(inode) {
            return Ok(target.into_bytes());
        }
        if self.backend.table().getattr(inode).is_some() {
            Err(os_err(libc::EINVAL))
        } else {
            Err(os_err(libc::ENOENT))
        }
    }

    fn opendir(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        _flags: u32,
    ) -> io::Result<(Option<Self::Handle>, OpenOptions)> {
        self.require_dir(inode)?;
        Ok((None, OpenOptions::KEEP_CACHE | OpenOptions::CACHE_DIR))
    }

    fn readdir(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        _handle: Self::Handle,
        _size: u32,
        offset: u64,
        add_entry: &mut dyn FnMut(DirEntry) -> io::Result<usize>,
    ) -> io::Result<()> {
        let Some(entries) = self.backend.readdir(inode) else {
            return Err(match self.backend.table().getattr(inode) {
                Some(_) => os_err(libc::ENOTDIR),
                None => os_err(libc::ENOENT),
            });
        };
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        for (idx, entry) in entries.iter().enumerate().skip(start) {
            let written = add_entry(DirEntry {
                ino: entry.ino,
                offset: (idx as u64).saturating_add(1),
                type_: kind_to_fuse_type(entry.kind),
                name: entry.name.as_bytes(),
            })?;
            if written == 0 {
                break;
            }
        }
        Ok(())
    }

    fn readdirplus(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        _handle: Self::Handle,
        _size: u32,
        offset: u64,
        add_entry: &mut dyn FnMut(DirEntry, Entry) -> io::Result<usize>,
    ) -> io::Result<()> {
        let Some(entries) = self.backend.readdir(inode) else {
            return Err(match self.backend.table().getattr(inode) {
                Some(_) => os_err(libc::ENOTDIR),
                None => os_err(libc::ENOENT),
            });
        };
        let table = self.backend.table();
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        for (idx, entry) in entries.iter().enumerate().skip(start) {
            let Some(attr) = table.getattr(entry.ino) else {
                continue;
            };
            let written = add_entry(
                DirEntry {
                    ino: entry.ino,
                    offset: (idx as u64).saturating_add(1),
                    type_: kind_to_fuse_type(entry.kind),
                    name: entry.name.as_bytes(),
                },
                lazy_attr_to_fuse_entry(attr),
            )?;
            if written == 0 {
                break;
            }
        }
        Ok(())
    }

    fn open(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        flags: u32,
        _fuse_flags: u32,
    ) -> io::Result<(Option<Self::Handle>, OpenOptions, Option<u32>)> {
        reject_write_open_flags(flags)?;
        match self.backend.table().getattr(inode) {
            Some(attr) => match attr.kind {
                LazyFileKind::Regular => Ok((None, OpenOptions::KEEP_CACHE, None)),
                LazyFileKind::Directory => Err(os_err(libc::EISDIR)),
                LazyFileKind::Symlink => Err(os_err(libc::EINVAL)),
            },
            None => Err(os_err(libc::ENOENT)),
        }
    }

    fn read(
        &self,
        _ctx: &Context,
        inode: Self::Inode,
        _handle: Self::Handle,
        w: &mut dyn ZeroCopyWriter,
        size: u32,
        offset: u64,
        _lock_owner: Option<u64>,
        _flags: u32,
    ) -> io::Result<usize> {
        match self.backend.table().getattr(inode) {
            Some(attr) if attr.kind == LazyFileKind::Regular => {}
            Some(attr) if attr.kind == LazyFileKind::Directory => return Err(os_err(libc::EISDIR)),
            Some(_) => return Err(os_err(libc::EINVAL)),
            None => return Err(os_err(libc::ENOENT)),
        }
        let bytes = self.rt_handle.block_on(self.backend.read(inode, offset, u64::from(size))).map_err(|err| {
            tracing::warn!(inode, offset, size, %err, "lazy FUSE on-demand read failed");
            os_err(libc::EIO)
        })?;
        w.write_all(&bytes)?;
        Ok(bytes.len())
    }

    fn statfs(&self, _ctx: &Context, _inode: Self::Inode) -> io::Result<statvfs64> {
        let metrics = self.backend.metrics();
        let total_bytes = metrics.nar_bytes_materialized.saturating_add(metrics.bytes_avoided_estimate);
        let blocks = total_bytes.div_ceil(u64::from(FUSE_BLKSIZE));
        Ok(readonly_statvfs(FUSE_BLKSIZE, blocks, self.backend.table().len() as u64, 255))
    }

    crate::impl_readonly_fuse_ops!();
}

/// Active FUSE 3 mount of a [`LazyStoreBackend`].
///
/// Unmounts cleanly and joins all worker threads on [`Self::unmount`] or [`Drop`].
pub struct LazyFuseMountHandle {
    mountpoint: PathBuf,
    backend: Arc<LazyStoreBackend>,
    session: Mutex<Option<FuseSession>>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl std::fmt::Debug for LazyFuseMountHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LazyFuseMountHandle")
            .field("mountpoint", &self.mountpoint)
            .field("backend", &self.backend)
            .finish_non_exhaustive()
    }
}

impl LazyFuseMountHandle {
    /// Canonical path where the lazy store is mounted.
    pub fn mountpoint(&self) -> &Path {
        &self.mountpoint
    }

    /// Underlying lazy store backend serving this mount.
    pub fn backend(&self) -> &Arc<LazyStoreBackend> {
        &self.backend
    }

    /// Unmount the FUSE filesystem, wake any waiting worker threads, and join them.
    pub fn unmount(self) -> Result<(), StoreError> {
        self.unmount_inner()
    }

    fn unmount_inner(&self) -> Result<(), StoreError> {
        unmount_readonly_fuse_session(&self.session, &self.workers, &self.mountpoint, "lazy FUSE store", Error::Store)
    }
}

impl Drop for LazyFuseMountHandle {
    fn drop(&mut self) {
        if let Err(err) = self.unmount_inner() {
            tracing::error!(mountpoint = %self.mountpoint.display(), %err, "failed to unmount lazy FUSE store on drop");
        }
    }
}

/// Unmount a read-only FUSE session, wake waiting worker threads, and join them.
pub fn unmount_readonly_fuse_session<E>(
    session: &Mutex<Option<FuseSession>>,
    workers: &Mutex<Vec<JoinHandle<()>>>,
    mountpoint: &Path,
    label: &str,
    make_err: impl Fn(String) -> E,
) -> Result<(), E> {
    let maybe_session = session.lock().unwrap_or_else(PoisonError::into_inner).take();
    let mut first_err: Option<E> = None;
    if let Some(mut session) = maybe_session {
        if let Err(err) = session.umount() {
            first_err = Some(make_err(format!("unmounting {label} at {}: {err}", mountpoint.display())));
        }
        if let Err(err) = session.wake()
            && first_err.is_none()
        {
            first_err = Some(make_err(format!("waking {label} workers at {}: {err}", mountpoint.display())));
        }
        drop(session);
    }
    let workers = std::mem::take(&mut *workers.lock().unwrap_or_else(PoisonError::into_inner));
    for worker in workers {
        let _ = worker.join();
    }
    match first_err {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

fn serve_fuse_channel<F: FileSystem + Send + Sync + 'static>(
    server: Arc<Server<Arc<F>>>,
    mut channel: FuseChannel,
    label: &'static str,
) {
    loop {
        match channel.get_request() {
            Ok(Some((reader, writer))) => {
                if let Err(err) = server.handle_message(reader, writer.into(), None, None) {
                    match err {
                        fuse_backend_rs::Error::EncodeMessage(io_err)
                            if matches!(io_err.raw_os_error(), Some(libc::EBADFD | libc::ENODEV)) =>
                        {
                            break;
                        }
                        other => {
                            tracing::warn!(error = ?other, "{label} request handler error");
                        }
                    }
                }
            }
            Ok(None) => break,
            Err(err) => {
                tracing::debug!(error = ?err, "{label} channel stopped");
                break;
            }
        }
    }
}

/// Mount any read-only [`FileSystem`] on a FUSE 3 session with `num_threads.max(1)` worker threads.
pub fn mount_readonly_fuse_session<F: FileSystem + Send + Sync + 'static, E>(
    fs: Arc<F>,
    mountpoint: &Path,
    fs_name: &str,
    thread_prefix: &str,
    label: &'static str,
    num_threads: usize,
    make_err: impl Fn(String) -> E,
) -> Result<(PathBuf, FuseSession, Vec<JoinHandle<()>>), E> {
    let thread_count = num_threads.max(1);
    let server = Arc::new(Server::new(fs));

    let mut session = FuseSession::new_with_autounmount(mountpoint, fs_name, "", true, true)
        .map_err(|err| make_err(format!("initializing {label} session at {}: {err}", mountpoint.display())))?;
    session.set_allow_other(false);
    session
        .mount()
        .map_err(|err| make_err(format!("mounting {label} at {}: {err}", mountpoint.display())))?;
    let canonical_mountpoint = session.mountpoint().to_path_buf();

    let mut workers: Vec<JoinHandle<()>> = Vec::with_capacity(thread_count);
    for idx in 0..thread_count {
        let failure = match session.new_channel() {
            Ok(channel) => {
                let server_clone = Arc::clone(&server);
                match std::thread::Builder::new()
                    .name(format!("{thread_prefix}-{idx}"))
                    .spawn(move || serve_fuse_channel(server_clone, channel, label))
                {
                    Ok(handle) => {
                        workers.push(handle);
                        None
                    }
                    Err(err) => Some(format!("spawning {label} worker #{idx}: {err}")),
                }
            }
            Err(err) => Some(format!("creating {label} channel #{idx} at {}: {err}", canonical_mountpoint.display())),
        };
        if let Some(message) = failure {
            let _ = session.umount();
            let _ = session.wake();
            drop(session);
            for worker in workers {
                let _ = worker.join();
            }
            return Err(make_err(message));
        }
    }

    Ok((canonical_mountpoint, session, workers))
}

/// Mount `backend` as a live read-only FUSE 3 filesystem at `mountpoint`.
///
/// Spawns `num_threads.max(1)` worker threads servicing `/dev/fuse` requests concurrently.
/// Unmounts cleanly when the returned [`LazyFuseMountHandle`] is unmounted or dropped.
pub fn mount_lazy_fuse_store(
    backend: Arc<LazyStoreBackend>,
    mountpoint: &Path,
    rt_handle: tokio::runtime::Handle,
    num_threads: usize,
) -> Result<LazyFuseMountHandle, StoreError> {
    let fs = Arc::new(LazyFuseFs::new(Arc::clone(&backend), rt_handle));
    let (canonical_mountpoint, session, workers) = mount_readonly_fuse_session(
        fs,
        mountpoint,
        FUSE_FS_NAME,
        "mantle-lazy-fuse",
        "lazy FUSE store",
        num_threads,
        Error::Store,
    )?;
    Ok(LazyFuseMountHandle {
        mountpoint: canonical_mountpoint,
        backend,
        session: Mutex::new(Some(session)),
        workers: Mutex::new(workers),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::ffi::CString;
    use std::net::SocketAddr;
    use std::os::unix::fs::MetadataExt as _;
    use std::os::unix::fs::PermissionsExt as _;
    use std::sync::Mutex as StdMutex;

    use nix_compat::narinfo::NarInfo;
    use nix_compat::narinfo::SigningKey;
    use nix_compat::narinfo::VerifyingKey;
    use nix_compat::store_path::StorePath;
    use sha2::Digest as _;
    use sha2::Sha256;
    use snix_castore::B3Digest;
    use snix_castore::Directory;
    use snix_castore::Node;
    use snix_castore::PathComponent;
    use snix_store::path_info::PathInfo;
    use snix_store::pathinfoservice::PathInfoService as _;
    use tokio::io::AsyncReadExt as _;
    use tokio::io::AsyncWriteExt as _;
    use tokio::net::TcpListener;
    use tokio::net::TcpStream;

    use super::*;
    use crate::StoreBackend;
    use crate::StoreConfig;
    use crate::StoreFallbackMode;
    use crate::StoreHandle;
    use crate::lazy_store::LAZY_ROOT_INODE;
    use crate::lazy_store::LazyStoreConfig;
    use crate::lazy_store::check_fuse_available;
    use crate::lazy_store::hydrate_lazy_closure_metadata;
    use crate::nix_cache_server::NixCacheServerConfig;
    use crate::nix_cache_server::NixCacheServerHandle;
    use crate::nix_cache_server::ServeCompression;
    use crate::nix_cache_server::spawn_nix_cache_server;

    fn test_keypair(name: &str, seed: u8) -> (SigningKey<ed25519_dalek::SigningKey>, VerifyingKey) {
        let secret = ed25519_dalek::SigningKey::from_bytes(&[seed; 32]);
        let public = secret.verifying_key();
        (SigningKey::new(name.to_string(), secret), VerifyingKey::new(name.to_string(), public))
    }

    async fn open_store(dir: &Path) -> Arc<StoreHandle> {
        let state_dir = dir.join("state");
        let output_dir = dir.join("output");
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::create_dir_all(&output_dir).unwrap();
        Arc::new(
            StoreHandle::open(StoreConfig {
                backend: StoreBackend::Snix,
                state_dir,
                output_dir,
                remote_cache_urls: Vec::new(),
                fallback_mode: StoreFallbackMode::Practical,
                store_dir: "/nix/store".to_string(),
                base_state_dirs: Vec::new(),
                source_admission: Some(Arc::new(crate::source_admission::TestSourceAdmission)),
            })
            .await
            .unwrap(),
        )
    }

    async fn put_blob(store: &StoreHandle, bytes: &[u8]) -> B3Digest {
        let mut writer = store.blob_service().open_write().await;
        writer.write_all(bytes).await.unwrap();
        writer.close().await.unwrap()
    }

    fn bin_contents(name: &str) -> Vec<u8> {
        let mut bytes = format!("#!/bin/sh\n# {name}\necho {name}\n").into_bytes();
        bytes.extend(std::iter::repeat_n(b'A', 4096));
        bytes
    }

    fn lib_contents(seed: u8) -> Vec<u8> {
        (0..6144u32).map(|i| (i % 251) as u8 ^ seed).collect()
    }

    struct Package {
        base: String,
        name: String,
        seed: u8,
        nar_size: u64,
    }

    async fn put_package(store: &StoreHandle, name: &str, seed: u8, references: Vec<StorePath<String>>) -> Package {
        let bin = bin_contents(name);
        let lib = lib_contents(seed);
        let bin_dir = Directory::try_from_iter([(PathComponent::try_from(name).unwrap(), Node::File {
            digest: put_blob(store, &bin).await,
            size: bin.len() as u64,
            executable: true,
        })])
        .unwrap();
        let bin_dir_size = bin_dir.size();
        let bin_dir_digest = store.directory_service().put(bin_dir).await.unwrap();
        let lib_dir = Directory::try_from_iter([(
            PathComponent::try_from(format!("lib{seed}.so").as_str()).unwrap(),
            Node::File {
                digest: put_blob(store, &lib).await,
                size: lib.len() as u64,
                executable: false,
            },
        )])
        .unwrap();
        let lib_dir_size = lib_dir.size();
        let lib_dir_digest = store.directory_service().put(lib_dir).await.unwrap();
        let root_dir = Directory::try_from_iter([
            (PathComponent::try_from("bin").unwrap(), Node::Directory {
                digest: bin_dir_digest,
                size: bin_dir_size,
            }),
            (PathComponent::try_from("current").unwrap(), Node::Symlink {
                target: format!("bin/{name}").as_str().try_into().unwrap(),
            }),
            (PathComponent::try_from("lib").unwrap(), Node::Directory {
                digest: lib_dir_digest,
                size: lib_dir_size,
            }),
        ])
        .unwrap();
        let root_size = root_dir.size();
        let root_digest = store.directory_service().put(root_dir).await.unwrap();
        let node = Node::Directory {
            digest: root_digest,
            size: root_size,
        };
        let mut nar = Vec::new();
        store.render_nar(&node, &mut nar).await.unwrap();
        let mut digest = [seed; 20];
        for (idx, byte) in name.as_bytes().iter().enumerate().take(20) {
            digest[idx] ^= *byte;
        }
        let store_path = StorePath::<String>::from_name_and_digest_fixed(name, digest).unwrap();
        let path_info = PathInfo {
            store_path: store_path.clone(),
            node,
            references,
            nar_sha256: Sha256::digest(&nar).into(),
            nar_size: nar.len() as u64,
            signatures: Vec::new(),
            deriver: None,
            ca: None,
        };
        store.pathinfo_service().put(path_info).await.unwrap();
        Package {
            base: store_path.to_string(),
            name: name.to_string(),
            seed,
            nar_size: nar.len() as u64,
        }
    }

    fn sp(package: &Package) -> StorePath<String> {
        StorePath::<String>::from_bytes(package.base.as_bytes()).unwrap()
    }

    struct CountingProxy {
        addr: SocketAddr,
        log: Arc<StdMutex<Vec<String>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl CountingProxy {
        async fn spawn(upstream: SocketAddr) -> Self {
            let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await.unwrap();
            let addr = listener.local_addr().unwrap();
            let log = Arc::new(StdMutex::new(Vec::new()));
            let task_log = Arc::clone(&log);
            let task = tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let log = Arc::clone(&task_log);
                    tokio::spawn(proxy_one(stream, upstream, log));
                }
            });
            Self { addr, log, task }
        }

        fn base_url(&self) -> String {
            format!("http://{}", self.addr)
        }

        fn take(&self) -> Vec<String> {
            std::mem::take(&mut *self.log.lock().unwrap())
        }
    }

    impl Drop for CountingProxy {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn proxy_one(mut client: TcpStream, upstream: SocketAddr, log: Arc<StdMutex<Vec<String>>>) {
        let mut head = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let Ok(n) = client.read(&mut chunk).await else { return };
            if n == 0 {
                return;
            }
            head.extend_from_slice(&chunk[..n]);
            if head.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
            if head.len() > 64 * 1024 {
                return;
            }
        }
        let text = String::from_utf8_lossy(&head).to_string();
        let mut parts = text.lines().next().unwrap_or_default().split(' ');
        let method = parts.next().unwrap_or_default().to_string();
        let target = parts.next().unwrap_or_default().to_string();
        log.lock().unwrap().push(target.clone());
        let Ok(mut up) = TcpStream::connect(upstream).await else {
            return;
        };
        let request = format!("{method} {target} HTTP/1.1\r\nHost: {upstream}\r\nConnection: close\r\n\r\n");
        if up.write_all(request.as_bytes()).await.is_err() {
            return;
        }
        let mut response = Vec::new();
        if up.read_to_end(&mut response).await.is_err() {
            return;
        }
        let _ = client.write_all(&response).await;
        let _ = client.shutdown().await;
    }

    fn make_tree_writable(path: &Path) {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return;
        };
        if meta.is_dir() {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755));
            if let Ok(entries) = std::fs::read_dir(path) {
                for entry in entries.flatten() {
                    make_tree_writable(&entry.path());
                }
            }
        }
    }

    fn is_nar_request(target: &str) -> bool {
        target.starts_with("/nar/") || target.ends_with(".nar") || target.contains(".nar.")
    }

    struct FourPathFixture {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        _server: NixCacheServerHandle,
        proxy: CountingProxy,
        verifying_key: VerifyingKey,
        packages: Vec<Package>,
    }

    impl FourPathFixture {
        fn config(&self) -> LazyStoreConfig {
            LazyStoreConfig {
                store_dir: "/nix/store".to_string(),
                host_store_root: self.root.join("host-store"),
                user_store_dir: self.root.join("user-store"),
                metadata_cache_dir: self.root.join("lazy-meta"),
                substituters: vec![self.proxy.base_url()],
                trusted_public_keys: vec![self.verifying_key.to_string()],
                prefetch_background: false,
            }
        }

        fn app(&self) -> &Package {
            self.packages.iter().find(|p| p.name == "app-1.0").unwrap()
        }
    }

    impl Drop for FourPathFixture {
        fn drop(&mut self) {
            make_tree_writable(&self.root);
        }
    }

    /// 4-path closure: app-1.0 -> {liba-1.0, libb-1.0}; libb-1.0 -> {libc-1.0}.
    async fn four_path_fixture() -> FourPathFixture {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().to_path_buf();
        let store = open_store(&root.join("cache-store")).await;
        let (signing_key, verifying_key) = test_keypair("lazy-fuse-test-1", 77);

        let libc_pkg = put_package(&store, "libc-1.0", 11, vec![]).await;
        let liba_pkg = put_package(&store, "liba-1.0", 12, vec![]).await;
        let libb_pkg = put_package(&store, "libb-1.0", 13, vec![sp(&libc_pkg)]).await;
        let app_pkg = put_package(&store, "app-1.0", 14, vec![sp(&liba_pkg), sp(&libb_pkg)]).await;

        let server = spawn_nix_cache_server(Arc::clone(&store), NixCacheServerConfig {
            bind: SocketAddr::from(([127, 0, 0, 1], 0)),
            store_dir: "/nix/store".to_string(),
            priority: 30,
            compression: ServeCompression::Zstd { level: 3 },
            signing_key: Some(signing_key),
            allow_upload: false,
            upload_bearer_token: None,
            log_dir: None,
            realisations_dir: None,
        })
        .await
        .unwrap();
        let proxy = CountingProxy::spawn(server.addr()).await;
        std::fs::create_dir_all(root.join("host-store")).unwrap();
        FourPathFixture {
            _tmp: tmp,
            root,
            _server: server,
            proxy,
            verifying_key,
            packages: vec![libc_pkg, liba_pkg, libb_pkg, app_pkg],
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn lazy_fuse_fs_unit_ops_and_rofs_enforcement() {
        let fx = four_path_fixture().await;
        let config = fx.config();
        let app = fx.app();

        let report = hydrate_lazy_closure_metadata(std::slice::from_ref(&app.base), &config).await.unwrap();
        assert_eq!(report.lazy_hydrated, 4);
        let _ = fx.proxy.take();

        let backend = Arc::new(LazyStoreBackend::from_report(config, &report).unwrap());
        let fs = LazyFuseFs::new(Arc::clone(&backend), tokio::runtime::Handle::current());
        let ctx = Context::default();

        // statfs reports read-only and inode count.
        let st = fs.statfs(&ctx, LAZY_ROOT_INODE).unwrap();
        assert_eq!(st.f_flag, libc::ST_RDONLY);
        assert_eq!(st.f_files, backend.table().len() as u64);

        // Write ops fail closed with EROFS.
        let name = CString::new("forbidden").unwrap();
        assert_eq!(fs.mkdir(&ctx, LAZY_ROOT_INODE, &name, 0o755, 0).unwrap_err().raw_os_error(), Some(libc::EROFS));
        assert_eq!(fs.unlink(&ctx, LAZY_ROOT_INODE, &name).unwrap_err().raw_os_error(), Some(libc::EROFS));
        assert_eq!(fs.rmdir(&ctx, LAZY_ROOT_INODE, &name).unwrap_err().raw_os_error(), Some(libc::EROFS));
        assert_eq!(fs.symlink(&ctx, &name, LAZY_ROOT_INODE, &name).unwrap_err().raw_os_error(), Some(libc::EROFS));

        // open with O_WRONLY fails with EROFS without triggering any NAR download.
        let exe_ino = backend.table().resolve(&app.base, &format!("bin/{}", app.name)).unwrap();
        assert_eq!(fs.open(&ctx, exe_ino, libc::O_WRONLY as u32, 0).unwrap_err().raw_os_error(), Some(libc::EROFS));
        assert!(fx.proxy.take().is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn live_fuse3_lazy_store_zero_nar_metadata_and_single_path_demand_read() {
        assert!(check_fuse_available(), "live FUSE 3 test requires readable /dev/fuse and fusermount3");

        let fx = four_path_fixture().await;
        let config = fx.config();
        let app = fx.app();

        // 1. Metadata-only hydration for 4-path closure: ZERO `.nar` requests.
        let report = hydrate_lazy_closure_metadata(std::slice::from_ref(&app.base), &config).await.unwrap();
        assert_eq!(report.total_paths, 4);
        assert_eq!(report.lazy_hydrated, 4);
        assert_eq!(report.nar_bytes_fetched, 0);
        let hydrate_log = fx.proxy.take();
        assert!(
            hydrate_log.iter().all(|target| !is_nar_request(target)),
            "hydration unexpectedly requested a NAR: {hydrate_log:?}"
        );

        // 2. Mount real FUSE 3 filesystem on a temporary mountpoint.
        let mountpoint = fx.root.join("mnt");
        std::fs::create_dir_all(&mountpoint).unwrap();
        let backend = Arc::new(LazyStoreBackend::from_report(config.clone(), &report).unwrap());
        let handle = mount_lazy_fuse_store(Arc::clone(&backend), &mountpoint, tokio::runtime::Handle::current(), 2)
            .expect("mount_lazy_fuse_store must succeed on live FUSE 3 host");
        assert_eq!(handle.mountpoint(), mountpoint.canonicalize().unwrap());

        // 3. Walk ALL 4 store paths via real POSIX syscalls (read_dir, symlink_metadata, read_link). Must
        //    trigger ZERO `.nar` HTTP requests!
        let root_names: BTreeSet<String> = std::fs::read_dir(handle.mountpoint())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        let expected_names: BTreeSet<String> = fx.packages.iter().map(|p| p.base.clone()).collect();
        assert_eq!(root_names, expected_names);

        for pkg in &fx.packages {
            let pkg_dir = handle.mountpoint().join(&pkg.base);
            let pkg_entries: BTreeSet<String> = std::fs::read_dir(&pkg_dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            assert_eq!(pkg_entries, BTreeSet::from(["bin".to_string(), "current".to_string(), "lib".to_string()]));

            let exe_meta = std::fs::symlink_metadata(pkg_dir.join("bin").join(&pkg.name)).unwrap();
            assert!(exe_meta.is_file());
            assert_eq!(exe_meta.len(), bin_contents(&pkg.name).len() as u64);
            assert_eq!(exe_meta.mode() & 0o777, 0o555);

            let lib_meta = std::fs::symlink_metadata(pkg_dir.join("lib").join(format!("lib{}.so", pkg.seed))).unwrap();
            assert!(lib_meta.is_file());
            assert_eq!(lib_meta.len(), lib_contents(pkg.seed).len() as u64);
            assert_eq!(lib_meta.mode() & 0o777, 0o444);

            let link_meta = std::fs::symlink_metadata(pkg_dir.join("current")).unwrap();
            assert!(link_meta.file_type().is_symlink());
            assert_eq!(
                std::fs::read_link(pkg_dir.join("current")).unwrap(),
                PathBuf::from(format!("bin/{}", pkg.name))
            );
        }

        // Verify read-only mount rejects writes with EROFS.
        let write_err = std::fs::write(handle.mountpoint().join("should-fail"), b"nope").unwrap_err();
        assert_eq!(write_err.raw_os_error(), Some(libc::EROFS));

        let metadata_requests = fx.proxy.take();
        assert!(
            metadata_requests.is_empty(),
            "POSIX metadata walk over all 4 paths must perform ZERO HTTP requests, got: {metadata_requests:?}"
        );
        assert_eq!(handle.backend().metrics().demand_fetches, 0);

        // 4. Read 1 regular file via real `std::fs::read`: ONLY that 1 store path's `.nar` downloads!
        let app_exe_path = handle.mountpoint().join(&app.base).join("bin").join(&app.name);
        let actual_bytes = std::fs::read(&app_exe_path).unwrap();
        assert_eq!(actual_bytes, bin_contents(&app.name));

        let read_requests = fx.proxy.take();
        assert_eq!(read_requests.len(), 1, "reading 1 file must download ONLY 1 NAR, got: {read_requests:?}");
        assert!(is_nar_request(&read_requests[0]));
        let app_narinfo = NarInfo::parse(&backend.meta(&app.base).unwrap().narinfo_text).unwrap();
        assert_eq!(read_requests[0], format!("/{}", app_narinfo.url));

        let metrics = handle.backend().metrics();
        assert_eq!(metrics.demand_fetches, 1);
        assert_eq!(metrics.nar_bytes_materialized, app.nar_size);
        assert!(metrics.bytes_avoided_estimate > 0);
        for sibling in fx.packages.iter().filter(|p| p.base != app.base) {
            assert!(
                !config.user_store_dir.join(&sibling.base).exists(),
                "unaccessed sibling {} must not be materialized",
                sibling.base
            );
        }

        // 5. Cleanly unmount and verify unmount succeeds.
        handle.unmount().expect("clean FUSE 3 unmount must succeed");
    }
}
