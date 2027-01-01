//! Real POSIX named-FIFO GNU Make jobserver pool (`--jobserver-auth=fifo:<path>`).
//!
//! Compatible with GNU Make 4.4+, Cargo, Ninja, and Bazel.
//!
//! A jobserver FIFO holds single-byte tokens representing available parallelism slots.
//! When created in [`JobserverMode::ImplicitFirstToken`] (the GNU Make / Cargo default),
//! the FIFO is pre-populated with `total_slots.saturating_sub(1)` token bytes because the
//! parent process implicitly owns one slot. When created in
//! [`JobserverMode::ExplicitAllTokens`], all `total_slots` token bytes are placed in the FIFO.
//!
//! [`JobserverTokenGuard`] provides panic-safe RAII token conservation: dropping a guard
//! always writes its exact acquired token bytes back to the FIFO.
//! [`JobserverPool::inspect_health`] inspects unread bytes in the FIFO read-only, while
//! [`JobserverPool::reclaim_abandoned_tokens`] explicitly replenishes tokens for reaped dead
//! child processes without ever exceeding pool capacity.

#[cfg(unix)]
use std::ffi::CString;
use std::fmt;
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::fd::FromRawFd;
#[cfg(unix)]
use std::os::fd::OwnedFd;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

/// Standard GNU Make jobserver token byte.
pub const JOBSERVER_TOKEN_BYTE: u8 = b'+';

/// Upper bound on FIFO jobserver slots so the full token set fits atomically within POSIX
/// `PIPE_BUF`.
pub const MAX_JOBSERVER_SLOTS: usize = 4096;

/// Prefix for the `MAKEFLAGS` FIFO jobserver authentication token.
pub const MAKEFLAGS_FIFO_PREFIX: &str = "--jobserver-auth=fifo:";

/// Default owner-only POSIX permissions (`0o600`) for newly created jobserver FIFOs.
pub const DEFAULT_FIFO_PERMISSIONS: u32 = 0o600;

/// Shared-group POSIX permissions (`0o660`) for host-wide jobserver FIFOs shared across
/// co-scheduled build planes (e.g. `mantle-daemon`, `p2p-builder-pool`, `aspen-compute-agent`).
pub const SHARED_GROUP_FIFO_PERMISSIONS: u32 = 0o660;

static FIFO_SEQUENCE: AtomicU64 = AtomicU64::new(1);

/// Controls whether the pool reserves an implicit token for the parent process.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum JobserverMode {
    /// GNU Make / Cargo convention: `implicit_first_token = true`, seeding
    /// `total_slots.saturating_sub(1)` tokens.
    #[default]
    ImplicitFirstToken,
    /// Pure pool-manager mode: `implicit_first_token = false`, seeding all `total_slots` tokens
    /// into the FIFO.
    ExplicitAllTokens,
}

impl JobserverMode {
    /// Constructs a mode from the `implicit_first_token` boolean flag.
    pub const fn from_implicit_first_token(implicit_first_token: bool) -> Self {
        if implicit_first_token {
            Self::ImplicitFirstToken
        } else {
            Self::ExplicitAllTokens
        }
    }

    /// Returns `true` when the parent holds one implicit slot outside the FIFO.
    pub const fn implicit_first_token(self) -> bool {
        matches!(self, Self::ImplicitFirstToken)
    }

    /// Computes how many token bytes are seeded into the FIFO for `total_slots`.
    pub const fn initial_fifo_tokens(self, total_slots: usize) -> usize {
        match self {
            Self::ImplicitFirstToken => total_slots.saturating_sub(1),
            Self::ExplicitAllTokens => total_slots,
        }
    }
}

/// Errors returned by [`JobserverPool`] operations.
#[derive(Debug, thiserror::Error)]
pub enum JobserverError {
    #[error("POSIX FIFO jobserver is not supported on this platform")]
    UnsupportedPlatform,
    #[error("invalid jobserver slot count {total_slots}: must be in 1..={MAX_JOBSERVER_SLOTS}")]
    InvalidSlotCount { total_slots: usize },
    #[error(
        "invalid jobserver FIFO permissions {permissions:#o}: must grant owner rw (0o600) and only bits within 0o660"
    )]
    InvalidFifoPermissions { permissions: u32 },
    #[error("jobserver directory does not exist or is not a directory: {path}")]
    InvalidDirectory { path: PathBuf },
    #[error("jobserver FIFO path contains an interior NUL byte")]
    InvalidPathEncoding,
    #[error("failed to create jobserver FIFO at {path}: {source}")]
    CreateFifo {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to open jobserver FIFO at {path}: {source}")]
    OpenFifo {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("jobserver FIFO I/O error ({operation}): {source}")]
    Io {
        operation: &'static str,
        #[source]
        source: std::io::Error,
    },
}

/// Result of inspecting the FIFO via [`JobserverPool::inspect_health`] or explicitly
/// reclaiming tokens from reaped dead children via [`JobserverPool::reclaim_abandoned_tokens`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JobserverHealthReport {
    /// Expected number of unread token bytes in the FIFO when no external child holds a token
    /// (`initial_fifo_tokens - in_flight_guards`).
    pub expected: usize,
    /// Actual number of unread bytes observed in the FIFO before reclamation.
    pub observed: usize,
    /// Number of abandoned token bytes replenished into the FIFO (always `0` for read-only
    /// [`JobserverPool::inspect_health`]).
    pub repaired: usize,
    /// Number of tokens currently checked out via live [`JobserverTokenGuard`] handles.
    pub in_flight_guards: usize,
}

impl JobserverHealthReport {
    /// Returns `true` when the observed FIFO token count matched `expected` with zero repairs
    /// needed.
    pub const fn is_healthy(&self) -> bool {
        self.observed == self.expected && self.repaired == 0
    }
}

struct JobserverInner {
    fifo_path: PathBuf,
    total_slots: usize,
    mode: JobserverMode,
    initial_fifo_tokens: usize,
    active_guard_tokens: AtomicUsize,
    io_lock: Mutex<()>,
    #[cfg(unix)]
    fd: OwnedFd,
}

/// A POSIX named-FIFO GNU Make jobserver pool.
///
/// Dropping the pool unlinks the FIFO path cleanly. Any outstanding [`JobserverTokenGuard`]s
/// retain a reference to the open FIFO file descriptor so returning tokens on drop never
/// fails even if the pool handle is dropped first.
pub struct JobserverPool {
    inner: Arc<JobserverInner>,
}

impl fmt::Debug for JobserverPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JobserverPool")
            .field("fifo_path", &self.inner.fifo_path)
            .field("total_slots", &self.inner.total_slots)
            .field("mode", &self.inner.mode)
            .field("initial_fifo_tokens", &self.inner.initial_fifo_tokens)
            .field("active_guard_tokens", &self.inner.active_guard_tokens.load(Ordering::Acquire))
            .finish()
    }
}

impl JobserverPool {
    /// Creates a new `0o600` POSIX FIFO jobserver inside `dir` using
    /// [`JobserverMode::ImplicitFirstToken`] (seeding `total_slots.saturating_sub(1)` token bytes).
    pub fn create(dir: &Path, total_slots: usize) -> Result<Self, JobserverError> {
        Self::create_with_mode(dir, total_slots, JobserverMode::ImplicitFirstToken, DEFAULT_FIFO_PERMISSIONS)
    }

    /// Creates a new POSIX FIFO jobserver inside `dir` with an explicit [`JobserverMode`] and
    /// POSIX `fifo_permissions` (e.g. `0o600` owner-only or `0o660` for group-shared `subuid`
    /// build workers).
    pub fn create_with_mode(
        dir: &Path,
        total_slots: usize,
        mode: JobserverMode,
        fifo_permissions: u32,
    ) -> Result<Self, JobserverError> {
        validate_slot_count_and_permissions(total_slots, fifo_permissions)?;
        if !dir.is_dir() {
            return Err(JobserverError::InvalidDirectory {
                path: dir.to_path_buf(),
            });
        }

        #[cfg(not(unix))]
        {
            let _ = (dir, mode, fifo_permissions);
            Err(JobserverError::UnsupportedPlatform)
        }

        #[cfg(unix)]
        {
            let seq = FIFO_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let pid = std::process::id();
            let fifo_path = dir.join(format!("mantle-jobserver-{pid}-{seq}.fifo"));
            Self::create_fifo_at_exact_path(fifo_path, total_slots, mode, fifo_permissions)
        }
    }

    /// Creates (or recreates) a POSIX FIFO jobserver at the exact `fifo_path` with an explicit
    /// [`JobserverMode`] and POSIX `fifo_permissions` (e.g. `0o600` owner-only or `0o660` via
    /// [`SHARED_GROUP_FIFO_PERMISSIONS`] for host-wide shared scheduling).
    ///
    /// Creates missing parent directories automatically, replaces any stale FIFO at `fifo_path`
    /// cleanly, and fails closed if `fifo_path` already exists as a symlink, regular file, or
    /// directory.
    pub fn create_at_path(
        fifo_path: &Path,
        total_slots: usize,
        mode: JobserverMode,
        fifo_permissions: u32,
    ) -> Result<Self, JobserverError> {
        validate_slot_count_and_permissions(total_slots, fifo_permissions)?;
        let Some(parent) = fifo_path.parent().filter(|p| !p.as_os_str().is_empty()) else {
            return Err(JobserverError::InvalidDirectory {
                path: fifo_path.to_path_buf(),
            });
        };
        if fifo_path.file_name().is_none() {
            return Err(JobserverError::InvalidDirectory {
                path: fifo_path.to_path_buf(),
            });
        }

        #[cfg(not(unix))]
        {
            let _ = (parent, mode, fifo_permissions);
            Err(JobserverError::UnsupportedPlatform)
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt as _;

            if parent.exists() {
                if !parent.is_dir() {
                    return Err(JobserverError::InvalidDirectory {
                        path: parent.to_path_buf(),
                    });
                }
            } else {
                std::fs::create_dir_all(parent).map_err(|source| JobserverError::CreateFifo {
                    path: fifo_path.to_path_buf(),
                    source,
                })?;
            }

            match std::fs::symlink_metadata(fifo_path) {
                Ok(meta) => {
                    if meta.file_type().is_fifo() {
                        std::fs::remove_file(fifo_path).map_err(|source| JobserverError::CreateFifo {
                            path: fifo_path.to_path_buf(),
                            source,
                        })?;
                    } else {
                        return Err(JobserverError::CreateFifo {
                            path: fifo_path.to_path_buf(),
                            source: std::io::Error::new(
                                std::io::ErrorKind::AlreadyExists,
                                "refusing to overwrite non-FIFO path",
                            ),
                        });
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(source) => {
                    return Err(JobserverError::CreateFifo {
                        path: fifo_path.to_path_buf(),
                        source,
                    });
                }
            }

            Self::create_fifo_at_exact_path(fifo_path.to_path_buf(), total_slots, mode, fifo_permissions)
        }
    }

    #[cfg(unix)]
    fn create_fifo_at_exact_path(
        fifo_path: PathBuf,
        total_slots: usize,
        mode: JobserverMode,
        fifo_permissions: u32,
    ) -> Result<Self, JobserverError> {
        let c_path = CString::new(fifo_path.as_os_str().as_bytes()).map_err(|_| JobserverError::InvalidPathEncoding)?;
        let fifo_mode = fifo_permissions as libc::mode_t;

        // SAFETY: `c_path` is a valid NUL-terminated path pointer for the duration of the syscall.
        let mkfifo_rc = unsafe { libc::mkfifo(c_path.as_ptr(), fifo_mode) };
        if mkfifo_rc != 0 {
            return Err(JobserverError::CreateFifo {
                path: fifo_path,
                source: std::io::Error::last_os_error(),
            });
        }

        // Enforce exact requested FIFO permissions regardless of process umask.
        // SAFETY: `c_path` is a valid NUL-terminated path pointer to the FIFO just created.
        let chmod_rc = unsafe { libc::chmod(c_path.as_ptr(), fifo_mode) };
        if chmod_rc != 0 {
            let err = std::io::Error::last_os_error();
            let _ = std::fs::remove_file(&fifo_path);
            return Err(JobserverError::CreateFifo {
                path: fifo_path,
                source: err,
            });
        }

        // Open O_RDWR | O_NONBLOCK | O_CLOEXEC so the pool never blocks waiting for a peer
        // and never sees EOF when external child processes close their descriptors.
        // SAFETY: `c_path` is a valid NUL-terminated path pointer; returned fd is checked before
        // wrapping.
        let raw_fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC) };
        if raw_fd < 0 {
            let err = std::io::Error::last_os_error();
            let _ = std::fs::remove_file(&fifo_path);
            return Err(JobserverError::OpenFifo {
                path: fifo_path,
                source: err,
            });
        }

        // SAFETY: `raw_fd` is a newly opened, valid file descriptor owned exclusively by this pool.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let initial_fifo_tokens = mode.initial_fifo_tokens(total_slots);
        if initial_fifo_tokens > 0 {
            let tokens = vec![JOBSERVER_TOKEN_BYTE; initial_fifo_tokens];
            if let Err(err) = write_all_nonblocking(fd.as_raw_fd(), &tokens) {
                drop(fd);
                let _ = std::fs::remove_file(&fifo_path);
                return Err(JobserverError::Io {
                    operation: "seed initial tokens",
                    source: err,
                });
            }
        }

        Ok(Self {
            inner: Arc::new(JobserverInner {
                fifo_path,
                total_slots,
                mode,
                initial_fifo_tokens,
                active_guard_tokens: AtomicUsize::new(0),
                io_lock: Mutex::new(()),
                fd,
            }),
        })
    }

    /// Returns the filesystem path of the underlying POSIX FIFO.
    pub fn fifo_path(&self) -> &Path {
        &self.inner.fifo_path
    }

    /// Returns the configured total slot capacity of the pool.
    pub fn total_slots(&self) -> usize {
        self.inner.total_slots
    }

    /// Returns the configured [`JobserverMode`].
    pub fn mode(&self) -> JobserverMode {
        self.inner.mode
    }

    /// Returns the number of tokens originally seeded into the FIFO.
    pub fn initial_fifo_tokens(&self) -> usize {
        self.inner.initial_fifo_tokens
    }

    /// Returns the number of tokens currently held by live [`JobserverTokenGuard`] handles.
    pub fn active_guard_tokens(&self) -> usize {
        self.inner.active_guard_tokens.load(Ordering::Acquire)
    }

    /// Formats the GNU Make 4.4+ / Cargo / Ninja / Bazel `MAKEFLAGS` value:
    /// `--jobserver-auth=fifo:<path>`.
    pub fn makeflags_value(&self) -> String {
        format!("{MAKEFLAGS_FIFO_PREFIX}{}", self.inner.fifo_path.display())
    }

    /// Attempts to acquire a single token byte from the FIFO without blocking.
    ///
    /// Returns `Ok(None)` if no token is currently available.
    pub fn try_acquire(&self) -> Result<Option<JobserverTokenGuard>, JobserverError> {
        self.acquire_many(1)
    }

    /// Attempts to acquire `count` token bytes from the FIFO atomically without blocking.
    ///
    /// If fewer than `count` tokens are available, any partially read bytes are immediately
    /// returned to the FIFO and `Ok(None)` is returned (preventing partial-acquisition leaks
    /// and deadlocks). Requesting `count == 0` succeeds with a zero-token guard.
    pub fn acquire_many(&self, count: usize) -> Result<Option<JobserverTokenGuard>, JobserverError> {
        if count == 0 {
            return Ok(Some(JobserverTokenGuard {
                inner: Arc::clone(&self.inner),
                tokens: Vec::new(),
            }));
        }
        if count > self.inner.initial_fifo_tokens {
            return Ok(None);
        }

        #[cfg(not(unix))]
        {
            Err(JobserverError::UnsupportedPlatform)
        }

        #[cfg(unix)]
        {
            let _guard = self.inner.io_lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut buf = vec![0_u8; count];
            let mut acquired = 0_usize;

            while acquired < count {
                match read_some_nonblocking(self.inner.fd.as_raw_fd(), &mut buf[acquired..]) {
                    Ok(Some(0)) => break,
                    Ok(Some(n)) => {
                        acquired = acquired.saturating_add(n);
                    }
                    Ok(None) => {
                        // Fewer than `count` tokens available: roll back atomically.
                        if acquired > 0 {
                            write_all_nonblocking(self.inner.fd.as_raw_fd(), &buf[..acquired]).map_err(|source| {
                                JobserverError::Io {
                                    operation: "rollback partial token acquisition",
                                    source,
                                }
                            })?;
                        }
                        return Ok(None);
                    }
                    Err(source) => {
                        if acquired > 0 {
                            let _ = write_all_nonblocking(self.inner.fd.as_raw_fd(), &buf[..acquired]);
                        }
                        return Err(JobserverError::Io {
                            operation: "acquire tokens",
                            source,
                        });
                    }
                }
            }

            if acquired < count {
                if acquired > 0 {
                    write_all_nonblocking(self.inner.fd.as_raw_fd(), &buf[..acquired]).map_err(|source| {
                        JobserverError::Io {
                            operation: "rollback short token acquisition",
                            source,
                        }
                    })?;
                }
                return Ok(None);
            }

            self.inner.active_guard_tokens.fetch_add(count, Ordering::AcqRel);
            Ok(Some(JobserverTokenGuard {
                inner: Arc::clone(&self.inner),
                tokens: buf,
            }))
        }
    }

    /// Read-only inspection of the unread token byte count currently sitting in the FIFO.
    ///
    /// Never injects tokens, because tokens missing from the FIFO may legitimately be held by
    /// live external GNU Make / Cargo / Ninja child processes.
    pub fn inspect_health(&self) -> Result<JobserverHealthReport, JobserverError> {
        #[cfg(not(unix))]
        {
            Err(JobserverError::UnsupportedPlatform)
        }

        #[cfg(unix)]
        {
            let _guard = self.inner.io_lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let in_flight_guards = self.inner.active_guard_tokens.load(Ordering::Acquire);
            let expected = self.inner.initial_fifo_tokens.saturating_sub(in_flight_guards);
            let observed = fifo_readable_bytes(self.inner.fd.as_raw_fd()).map_err(|source| JobserverError::Io {
                operation: "inspect readable FIFO bytes",
                source,
            })?;

            Ok(JobserverHealthReport {
                expected,
                observed,
                repaired: 0,
                in_flight_guards,
            })
        }
    }

    /// Explicitly replenishes up to `dead_child_tokens` abandoned by already-reaped crashed child
    /// processes.
    ///
    /// Strictly capacity-capped so `observed_in_fifo + active_guards + repaired <= capacity`
    /// (`initial_fifo_tokens`), guaranteeing reclamation can NEVER oversubscribe the pool even if
    /// live external children still hold tokens or the caller over-reports `dead_child_tokens`.
    pub fn reclaim_abandoned_tokens(&self, dead_child_tokens: usize) -> Result<JobserverHealthReport, JobserverError> {
        #[cfg(not(unix))]
        {
            let _ = dead_child_tokens;
            Err(JobserverError::UnsupportedPlatform)
        }

        #[cfg(unix)]
        {
            let _guard = self.inner.io_lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let in_flight_guards = self.inner.active_guard_tokens.load(Ordering::Acquire);
            let capacity = self.inner.initial_fifo_tokens;
            let expected = capacity.saturating_sub(in_flight_guards);
            let observed = fifo_readable_bytes(self.inner.fd.as_raw_fd()).map_err(|source| JobserverError::Io {
                operation: "inspect readable FIFO bytes",
                source,
            })?;

            let headroom = capacity.saturating_sub(in_flight_guards.saturating_add(observed));
            let to_inject = dead_child_tokens.min(headroom);
            if to_inject > 0 {
                let replacement = vec![JOBSERVER_TOKEN_BYTE; to_inject];
                write_all_nonblocking(self.inner.fd.as_raw_fd(), &replacement).map_err(|source| {
                    JobserverError::Io {
                        operation: "reclaim abandoned tokens",
                        source,
                    }
                })?;
            }

            Ok(JobserverHealthReport {
                expected,
                observed,
                repaired: to_inject,
                in_flight_guards,
            })
        }
    }
}

impl Drop for JobserverPool {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.inner.fifo_path);
    }
}

/// Panic-safe RAII guard holding one or more jobserver token bytes acquired from a
/// [`JobserverPool`].
///
/// Dropping this guard writes the exact acquired token bytes back to the FIFO and decrements
/// the pool's active guard token counter, preventing slot leaks even during stack unwinding.
pub struct JobserverTokenGuard {
    inner: Arc<JobserverInner>,
    tokens: Vec<u8>,
}

impl fmt::Debug for JobserverTokenGuard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JobserverTokenGuard")
            .field("fifo_path", &self.inner.fifo_path)
            .field("token_count", &self.tokens.len())
            .finish()
    }
}

impl JobserverTokenGuard {
    /// Returns the number of tokens owned by this guard.
    pub fn token_count(&self) -> usize {
        self.tokens.len()
    }

    /// Returns the exact token bytes acquired from the FIFO.
    pub fn token_bytes(&self) -> &[u8] {
        &self.tokens
    }
}

impl Drop for JobserverTokenGuard {
    fn drop(&mut self) {
        if self.tokens.is_empty() {
            return;
        }
        #[cfg(unix)]
        {
            let _guard = self.inner.io_lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let _ = write_all_nonblocking(self.inner.fd.as_raw_fd(), &self.tokens);
            self.inner.active_guard_tokens.fetch_sub(self.tokens.len(), Ordering::AcqRel);
        }
    }
}

fn validate_slot_count_and_permissions(total_slots: usize, fifo_permissions: u32) -> Result<(), JobserverError> {
    if total_slots == 0 || total_slots > MAX_JOBSERVER_SLOTS {
        return Err(JobserverError::InvalidSlotCount { total_slots });
    }
    if (fifo_permissions & 0o600) != 0o600 || (fifo_permissions & !0o660) != 0 {
        return Err(JobserverError::InvalidFifoPermissions {
            permissions: fifo_permissions,
        });
    }
    Ok(())
}

#[cfg(unix)]
fn read_some_nonblocking(fd: libc::c_int, buf: &mut [u8]) -> Result<Option<usize>, std::io::Error> {
    loop {
        // SAFETY: `fd` is a valid open FIFO descriptor and `buf` is a valid writable slice.
        let rc = unsafe { libc::read(fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
        if rc >= 0 {
            return Ok(Some(rc as usize));
        }
        let err = std::io::Error::last_os_error();
        match err.raw_os_error() {
            Some(code) if code == libc::EINTR => continue,
            Some(code) if code == libc::EAGAIN || code == libc::EWOULDBLOCK => return Ok(None),
            _ => return Err(err),
        }
    }
}

#[cfg(unix)]
fn write_all_nonblocking(fd: libc::c_int, mut buf: &[u8]) -> Result<(), std::io::Error> {
    while !buf.is_empty() {
        // SAFETY: `fd` is a valid open FIFO descriptor and `buf` is a valid readable slice.
        let rc = unsafe { libc::write(fd, buf.as_ptr().cast::<libc::c_void>(), buf.len()) };
        if rc > 0 {
            buf = &buf[rc as usize..];
            continue;
        }
        if rc == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::WriteZero, "zero-byte write to jobserver FIFO"));
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return Err(err);
    }
    Ok(())
}

#[cfg(unix)]
fn fifo_readable_bytes(fd: libc::c_int) -> Result<usize, std::io::Error> {
    let mut available: libc::c_int = 0;
    // SAFETY: `fd` is a valid open FIFO descriptor and `FIONREAD` writes a single `c_int`.
    let rc = unsafe { libc::ioctl(fd, libc::FIONREAD, &mut available) };
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }
    usize::try_from(available).map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, format!("negative FIONREAD byte count: {available}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_calculates_initial_fifo_tokens() {
        assert_eq!(JobserverMode::ImplicitFirstToken.initial_fifo_tokens(8), 7);
        assert_eq!(JobserverMode::ImplicitFirstToken.initial_fifo_tokens(1), 0);
        assert_eq!(JobserverMode::ExplicitAllTokens.initial_fifo_tokens(8), 8);
        assert_eq!(JobserverMode::ExplicitAllTokens.initial_fifo_tokens(1), 1);
        assert!(JobserverMode::from_implicit_first_token(true).implicit_first_token());
        assert!(!JobserverMode::from_implicit_first_token(false).implicit_first_token());
    }

    #[test]
    fn rejects_zero_and_oversized_slot_counts() {
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(
            JobserverPool::create(dir.path(), 0),
            Err(JobserverError::InvalidSlotCount { total_slots: 0 })
        ));
        assert!(matches!(
            JobserverPool::create(dir.path(), MAX_JOBSERVER_SLOTS + 1),
            Err(JobserverError::InvalidSlotCount { .. })
        ));
    }

    #[cfg(unix)]
    #[test]
    fn fifo_is_created_with_0600_mode_and_unlinked_on_drop() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let fifo_path = {
            let pool = JobserverPool::create(dir.path(), 4).unwrap();
            let path = pool.fifo_path().to_path_buf();
            assert!(path.exists());
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
            assert_eq!(pool.makeflags_value(), format!("--jobserver-auth=fifo:{}", path.display()));
            assert_eq!(pool.initial_fifo_tokens(), 3);
            let report = pool.inspect_health().unwrap();
            assert_eq!(report.expected, 3);
            assert_eq!(report.observed, 3);
            assert_eq!(report.repaired, 0);
            assert!(report.is_healthy());
            path
        };
        assert!(!fifo_path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn fifo_permissions_support_0660_for_subuid_and_reject_world_accessible() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let pool = JobserverPool::create_with_mode(dir.path(), 4, JobserverMode::ExplicitAllTokens, 0o660).unwrap();
        let mode = std::fs::metadata(pool.fifo_path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o660);

        for invalid in [0o666, 0o777, 0o644, 0o400, 0o000] {
            assert!(matches!(
                JobserverPool::create_with_mode(dir.path(), 4, JobserverMode::ExplicitAllTokens, invalid),
                Err(JobserverError::InvalidFifoPermissions { permissions }) if permissions == invalid
            ));
        }
    }

    #[cfg(unix)]
    #[test]
    fn acquire_many_rolls_back_atomically_when_insufficient() {
        let dir = tempfile::tempdir().unwrap();
        let pool =
            JobserverPool::create_with_mode(dir.path(), 3, JobserverMode::ExplicitAllTokens, DEFAULT_FIFO_PERMISSIONS)
                .unwrap();
        let g1 = pool.acquire_many(2).unwrap().unwrap();
        assert_eq!(g1.token_count(), 2);
        // Only 1 token remains; requesting 2 must fail cleanly without leaking the 1 remaining token.
        assert!(pool.acquire_many(2).unwrap().is_none());
        let g2 = pool.try_acquire().unwrap().unwrap();
        assert_eq!(g2.token_count(), 1);
        assert!(pool.try_acquire().unwrap().is_none());
        drop(g1);
        drop(g2);
        let report = pool.inspect_health().unwrap();
        assert_eq!(report.expected, 3);
        assert_eq!(report.observed, 3);
        assert_eq!(report.repaired, 0);
    }

    #[cfg(unix)]
    #[test]
    fn create_at_path_creates_parent_dirs_sets_0660_and_roundtrips_tokens() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let fifo_path = dir.path().join("nested/mantle-scheduler/jobserver.fifo");
        assert!(!fifo_path.parent().unwrap().exists());

        {
            let pool = JobserverPool::create_at_path(
                &fifo_path,
                4,
                JobserverMode::ExplicitAllTokens,
                SHARED_GROUP_FIFO_PERMISSIONS,
            )
            .unwrap();
            assert_eq!(pool.fifo_path(), fifo_path.as_path());
            assert!(fifo_path.exists());
            let mode = std::fs::metadata(&fifo_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o660, "expected 0o660 mode, got {mode:#o}");
            assert_eq!(pool.makeflags_value(), format!("--jobserver-auth=fifo:{}", fifo_path.display()));
            assert_eq!(pool.initial_fifo_tokens(), 4);

            let g1 = pool.acquire_many(2).unwrap().unwrap();
            let g2 = pool.try_acquire().unwrap().unwrap();
            assert_eq!(pool.active_guard_tokens(), 3);
            let mid = pool.inspect_health().unwrap();
            assert_eq!(mid.expected, 1);
            assert_eq!(mid.observed, 1);
            assert!(mid.is_healthy());

            drop(g1);
            drop(g2);
            let after = pool.inspect_health().unwrap();
            assert_eq!(after.expected, 4);
            assert_eq!(after.observed, 4);
            assert!(after.is_healthy());
        }

        assert!(!fifo_path.exists(), "FIFO created via create_at_path must unlink on drop");
    }

    #[cfg(unix)]
    #[test]
    fn create_at_path_replaces_stale_fifo_and_rejects_non_fifo_paths() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();

        // 1) Stale FIFO at target path is cleanly replaced.
        let stale_fifo = dir.path().join("stale/jobserver.fifo");
        std::fs::create_dir_all(stale_fifo.parent().unwrap()).unwrap();
        let c_stale = CString::new(stale_fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_stale.as_ptr(), 0o600) }, 0);

        let pool = JobserverPool::create_at_path(
            &stale_fifo,
            3,
            JobserverMode::ImplicitFirstToken,
            SHARED_GROUP_FIFO_PERMISSIONS,
        )
        .unwrap();
        let mode = std::fs::metadata(&stale_fifo).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o660);
        assert_eq!(pool.inspect_health().unwrap().observed, 2);
        drop(pool);
        assert!(!stale_fifo.exists());

        // 2) Existing regular file at target path is rejected fail-closed.
        let regular_file = dir.path().join("existing-regular-file");
        std::fs::write(&regular_file, b"keep").unwrap();
        let err = JobserverPool::create_at_path(
            &regular_file,
            2,
            JobserverMode::ImplicitFirstToken,
            SHARED_GROUP_FIFO_PERMISSIONS,
        );
        assert!(matches!(err, Err(JobserverError::CreateFifo { .. })));
        assert_eq!(std::fs::read(&regular_file).unwrap(), b"keep");

        // 3) Existing symlink at target path is rejected fail-closed.
        let symlink_path = dir.path().join("symlink.fifo");
        std::os::unix::fs::symlink(&regular_file, &symlink_path).unwrap();
        let err = JobserverPool::create_at_path(
            &symlink_path,
            2,
            JobserverMode::ImplicitFirstToken,
            SHARED_GROUP_FIFO_PERMISSIONS,
        );
        assert!(matches!(err, Err(JobserverError::CreateFifo { .. })));
        assert!(std::fs::symlink_metadata(&symlink_path).unwrap().file_type().is_symlink());

        // 4) Invalid permissions and zero slots are rejected fail-closed.
        let clean_path = dir.path().join("bad-perms.fifo");
        assert!(matches!(
            JobserverPool::create_at_path(&clean_path, 2, JobserverMode::ImplicitFirstToken, 0o666),
            Err(JobserverError::InvalidFifoPermissions { permissions: 0o666 })
        ));
        assert!(matches!(
            JobserverPool::create_at_path(&clean_path, 0, JobserverMode::ImplicitFirstToken, 0o660),
            Err(JobserverError::InvalidSlotCount { total_slots: 0 })
        ));
    }
}
