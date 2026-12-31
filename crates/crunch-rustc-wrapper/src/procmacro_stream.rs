#![forbid(unsafe_code)]
//! Imperative shell helpers for RUNPATH-invariant proc-macro dylib identity
//! computation and live streaming stdout/stderr tee execution of child `rustc`
//! processes (preserving Cargo `--json=artifacts` pipelined compilation).

use std::fmt;
use std::fs::File;
use std::io::ErrorKind;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::ExitStatus;
use std::process::Stdio;
use std::sync::mpsc;
use std::sync::mpsc::RecvTimeoutError;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use crunch_rust_cache_core::procmacro_id::ElfDylibIdPolicy;
use crunch_rust_cache_core::procmacro_id::ElfDylibIdentity;
use crunch_rust_cache_core::procmacro_id::compute_elf_dylib_id;
use crunch_rust_cache_core::procmacro_id::compute_elf_dylib_id_with_policy;

/// Chunk size (8 KiB) used by the live stdout/stderr tee reader threads so
/// small Cargo artifact JSON lines are flushed immediately upon arrival.
pub const STREAM_CHUNK_BYTES: usize = 8_192;

/// Default polling interval while waiting for a child process with a timeout.
pub const DEFAULT_WAIT_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Default bounded drain timeout after a child exits or is killed on timeout,
/// ensuring a leaked grandchild inheriting stdout/stderr FDs cannot hang the
/// wrapper forever.
pub const DEFAULT_POST_EXIT_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);

/// Channel capacity (in chunks) between reader threads and the live sink loop.
const STREAM_EVENT_CHANNEL_CAPACITY: usize = 64;

/// Error returned by proc-macro identity reads or streaming subprocess teeing.
#[derive(Debug)]
pub enum ProcMacroStreamError {
    EmptyPath,
    ZeroMaxBytes,
    FileTooLarge {
        path: PathBuf,
        size_bytes: u64,
        max_bytes: u64,
    },
    Io {
        context: &'static str,
        source: std::io::Error,
    },
    MissingPipe {
        stream: &'static str,
    },
    StreamThreadPanicked {
        stream: &'static str,
    },
}

impl fmt::Display for ProcMacroStreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPath => f.write_str("procmacro-stream-empty-path"),
            Self::ZeroMaxBytes => f.write_str("procmacro-stream-zero-max-bytes"),
            Self::FileTooLarge {
                path,
                size_bytes,
                max_bytes,
            } => write!(
                f,
                "procmacro-stream-file-too-large:path={}:size_bytes={size_bytes}:max_bytes={max_bytes}",
                path.display()
            ),
            Self::Io { context, source } => write!(f, "procmacro-stream-io:{context}:{source}"),
            Self::MissingPipe { stream } => write!(f, "procmacro-stream-missing-pipe:{stream}"),
            Self::StreamThreadPanicked { stream } => write!(f, "procmacro-stream-thread-panicked:{stream}"),
        }
    }
}

impl std::error::Error for ProcMacroStreamError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Configuration for streaming child process stdout/stderr live while teeing
/// bounded captures into memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamTeeConfig {
    /// Maximum bytes captured into `stdout_captured`.
    pub max_stdout_capture_bytes: usize,
    /// Maximum bytes captured into `stderr_captured`.
    pub max_stderr_capture_bytes: usize,
    /// Optional wall-clock execution timeout. When exceeded, the child process
    /// is killed, reaped, and `did_timeout` is set to `true`.
    pub timeout: Option<Duration>,
    /// When `true` (default), `stderr_captured` stops appending before a
    /// partial line when approaching `max_stderr_capture_bytes`, preventing
    /// half-written Cargo `--json=artifacts` / diagnostic JSON lines in memory
    /// while 100% of bytes still stream live to `stderr_sink`.
    pub preserve_complete_lines: bool,
    /// Bounded wait for stdout/stderr reader threads to reach EOF after the
    /// child exits or is killed on timeout (guards against leaked grandchildren
    /// holding pipe write ends open).
    pub post_exit_drain_timeout: Duration,
    /// Polling interval used when waiting for child exit.
    pub poll_interval: Duration,
}

impl Default for StreamTeeConfig {
    fn default() -> Self {
        Self {
            max_stdout_capture_bytes: 64 * 1024,
            max_stderr_capture_bytes: 64 * 1024,
            timeout: None,
            preserve_complete_lines: true,
            post_exit_drain_timeout: DEFAULT_POST_EXIT_DRAIN_TIMEOUT,
            poll_interval: DEFAULT_WAIT_POLL_INTERVAL,
        }
    }
}

/// Output captured while streaming a child process's stdout and stderr live to
/// caller-provided sinks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamedProcessOutput {
    pub status: ExitStatus,
    pub did_timeout: bool,
    pub stdout_captured: Vec<u8>,
    pub stderr_captured: Vec<u8>,
    pub stdout_total_bytes: u64,
    pub stderr_total_bytes: u64,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub stdout_drain_timed_out: bool,
    pub stderr_drain_timed_out: bool,
    pub first_stderr_chunk_elapsed_ms: Option<u64>,
}

/// Read a proc-macro dynamic library file up to `max_bytes` and compute its
/// canonical [`ElfDylibIdentity`] via `crunch_rust_cache_core::procmacro_id`.
pub fn compute_procmacro_file_id(
    path: &Path,
    policy: &ElfDylibIdPolicy,
    max_bytes: u64,
) -> Result<ElfDylibIdentity, ProcMacroStreamError> {
    if path.as_os_str().is_empty() {
        return Err(ProcMacroStreamError::EmptyPath);
    }
    if max_bytes == 0 {
        return Err(ProcMacroStreamError::ZeroMaxBytes);
    }

    let file = File::open(path).map_err(|source| ProcMacroStreamError::Io {
        context: "open-procmacro-file",
        source,
    })?;
    let metadata = file.metadata().map_err(|source| ProcMacroStreamError::Io {
        context: "stat-procmacro-file",
        source,
    })?;
    if metadata.len() > max_bytes {
        return Err(ProcMacroStreamError::FileTooLarge {
            path: path.to_path_buf(),
            size_bytes: metadata.len(),
            max_bytes,
        });
    }

    let initial_cap = usize::try_from(metadata.len().min(max_bytes)).unwrap_or(0);
    let mut bytes = Vec::with_capacity(initial_cap);
    let read_limit = max_bytes.saturating_add(1);
    file.take(read_limit).read_to_end(&mut bytes).map_err(|source| ProcMacroStreamError::Io {
        context: "read-procmacro-file",
        source,
    })?;
    if bytes.len() as u64 > max_bytes {
        return Err(ProcMacroStreamError::FileTooLarge {
            path: path.to_path_buf(),
            size_bytes: bytes.len() as u64,
            max_bytes,
        });
    }

    if *policy == ElfDylibIdPolicy::default() {
        Ok(compute_elf_dylib_id(&bytes))
    } else {
        Ok(compute_elf_dylib_id_with_policy(&bytes, policy))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamChannel {
    Stdout,
    Stderr,
}

enum PipeEvent {
    Data {
        channel: StreamChannel,
        bytes: Vec<u8>,
        elapsed_ms: u64,
    },
    ReadError {
        channel: StreamChannel,
        context: &'static str,
        source: std::io::Error,
    },
    Eof {
        channel: StreamChannel,
    },
}

struct CaptureBuffer {
    captured: Vec<u8>,
    pending: Vec<u8>,
    max_bytes: usize,
    preserve_complete_lines: bool,
    total_bytes: u64,
    truncated: bool,
    first_chunk_elapsed_ms: Option<u64>,
    io_error: Option<(&'static str, std::io::Error)>,
}

impl CaptureBuffer {
    fn new(max_bytes: usize, preserve_complete_lines: bool) -> Self {
        Self {
            captured: Vec::new(),
            pending: Vec::new(),
            max_bytes,
            preserve_complete_lines,
            total_bytes: 0,
            truncated: false,
            first_chunk_elapsed_ms: None,
            io_error: None,
        }
    }

    fn record_chunk(&mut self, chunk: &[u8], elapsed_ms: u64) {
        if self.first_chunk_elapsed_ms.is_none() {
            self.first_chunk_elapsed_ms = Some(elapsed_ms);
        }
        self.total_bytes = self.total_bytes.saturating_add(chunk.len() as u64);

        if self.truncated || chunk.is_empty() {
            return;
        }

        if !self.preserve_complete_lines {
            let remaining = self.max_bytes.saturating_sub(self.captured.len());
            if remaining > 0 {
                let to_copy = chunk.len().min(remaining);
                self.captured.extend_from_slice(&chunk[..to_copy]);
                if chunk.len() > to_copy {
                    self.truncated = true;
                }
            } else {
                self.truncated = true;
            }
            return;
        }

        // Line-boundary-safe capture: never emit a partial line into `captured`
        // once approaching `max_bytes`.
        let mut rest = chunk;
        while !rest.is_empty() {
            if let Some(newline_pos) = rest.iter().position(|&b| b == b'\n') {
                let line_part = &rest[..=newline_pos];
                let full_line_len = self.pending.len().saturating_add(line_part.len());
                if self.captured.len().saturating_add(full_line_len) <= self.max_bytes {
                    self.captured.extend_from_slice(&self.pending);
                    self.pending.clear();
                    self.captured.extend_from_slice(line_part);
                } else {
                    self.pending.clear();
                    self.truncated = true;
                    return;
                }
                rest = &rest[newline_pos + 1..];
            } else {
                let next_total = self.captured.len().saturating_add(self.pending.len()).saturating_add(rest.len());
                if next_total <= self.max_bytes {
                    self.pending.extend_from_slice(rest);
                } else {
                    self.pending.clear();
                    self.truncated = true;
                }
                return;
            }
        }
    }

    fn finish(&mut self) {
        if !self.truncated && !self.pending.is_empty() {
            self.captured.extend_from_slice(&self.pending);
            self.pending.clear();
        }
    }
}

/// Execute `command` with piped stdout and stderr using default
/// [`StreamTeeConfig`] settings (`preserve_complete_lines = true`, no timeout),
/// forwarding every 8 KiB chunk immediately (+ flush) to `stdout_sink` and
/// `stderr_sink` while teeing up to `max_capture_bytes` of each stream.
pub fn run_command_streaming_tee(
    command: &mut Command,
    stdout_sink: &mut (dyn Write + Send),
    stderr_sink: &mut (dyn Write + Send),
    max_capture_bytes: usize,
) -> Result<StreamedProcessOutput, ProcMacroStreamError> {
    run_command_streaming_tee_with_config(command, stdout_sink, stderr_sink, StreamTeeConfig {
        max_stdout_capture_bytes: max_capture_bytes,
        max_stderr_capture_bytes: max_capture_bytes,
        ..StreamTeeConfig::default()
    })
}

/// Execute `command` with piped stdout and stderr under an explicit
/// [`StreamTeeConfig`] (supporting wall-clock timeout, bounded post-kill drain,
/// and line-boundary-safe stderr capture).
pub fn run_command_streaming_tee_with_config(
    command: &mut Command,
    stdout_sink: &mut (dyn Write + Send),
    stderr_sink: &mut (dyn Write + Send),
    config: StreamTeeConfig,
) -> Result<StreamedProcessOutput, ProcMacroStreamError> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|source| ProcMacroStreamError::Io {
        context: "spawn-child",
        source,
    })?;
    stream_pipes_with_tee(&mut child, stdout_sink, stderr_sink, config)
}

/// Stream stdout and stderr pipes from an already-spawned `child` live to
/// `stdout_sink` and `stderr_sink` while enforcing `config.timeout` and a
/// bounded post-exit drain timeout so leaked grandchildren holding inherited
/// pipe FDs cannot hang the caller forever.
pub fn stream_pipes_with_tee(
    child: &mut Child,
    stdout_sink: &mut (dyn Write + Send),
    stderr_sink: &mut (dyn Write + Send),
    config: StreamTeeConfig,
) -> Result<StreamedProcessOutput, ProcMacroStreamError> {
    let started_at = Instant::now();
    let poll_interval = config.poll_interval.max(Duration::from_millis(1));
    let timeout_deadline = config.timeout.map(|dur| started_at + dur);

    let child_stdout = child.stdout.take().ok_or(ProcMacroStreamError::MissingPipe { stream: "stdout" })?;
    let child_stderr = child.stderr.take().ok_or(ProcMacroStreamError::MissingPipe { stream: "stderr" })?;

    let (tx, rx) = mpsc::sync_channel::<PipeEvent>(STREAM_EVENT_CHANNEL_CAPACITY);
    let tx_stdout = tx.clone();
    let stdout_handle = thread::spawn(move || {
        read_pipe_to_channel(child_stdout, StreamChannel::Stdout, started_at, "read-stdout", tx_stdout);
    });
    let stderr_handle = thread::spawn(move || {
        read_pipe_to_channel(child_stderr, StreamChannel::Stderr, started_at, "read-stderr", tx);
    });

    let mut stdout_buf = CaptureBuffer::new(config.max_stdout_capture_bytes, false);
    let mut stderr_buf = CaptureBuffer::new(config.max_stderr_capture_bytes, config.preserve_complete_lines);
    let mut stdout_eof = false;
    let mut stderr_eof = false;
    let mut channel_disconnected = false;

    let mut exit_status: Option<ExitStatus> = None;
    let mut did_timeout = false;
    let mut drain_deadline: Option<Instant> = None;

    loop {
        // 1. Check child completion or wall-clock timeout while still running.
        if exit_status.is_none() {
            if let Some(status) = child.try_wait().map_err(|source| ProcMacroStreamError::Io {
                context: "poll-child",
                source,
            })? {
                exit_status = Some(status);
                drain_deadline = Some(Instant::now() + config.post_exit_drain_timeout);
            } else if let Some(deadline) = timeout_deadline
                && Instant::now() >= deadline
            {
                let status = kill_and_reap_child(child)?;
                exit_status = Some(status);
                did_timeout = true;
                drain_deadline = Some(Instant::now() + config.post_exit_drain_timeout);
            }
        }

        // 2. Exit once child has exited AND either both pipes hit EOF or drain deadline elapsed.
        if exit_status.is_some() {
            if stdout_eof && stderr_eof {
                break;
            }
            if let Some(deadline) = drain_deadline
                && Instant::now() >= deadline
            {
                break;
            }
            if channel_disconnected {
                break;
            }
        }

        // 3. Determine bounded wait budget before the next poll/deadline check.
        let now = Instant::now();
        let wait_duration = if let Some(deadline) = drain_deadline {
            deadline.saturating_duration_since(now).min(poll_interval)
        } else if let Some(deadline) = timeout_deadline {
            deadline.saturating_duration_since(now).min(poll_interval)
        } else {
            poll_interval
        };

        if channel_disconnected || (stdout_eof && stderr_eof) {
            thread::sleep(wait_duration);
            continue;
        }

        match rx.recv_timeout(wait_duration) {
            Ok(event) => {
                handle_pipe_event(
                    event,
                    stdout_sink,
                    stderr_sink,
                    &mut stdout_buf,
                    &mut stderr_buf,
                    &mut stdout_eof,
                    &mut stderr_eof,
                );
                // Drain any already-queued chunks up to a bounded burst before
                // re-checking timeout/exit status.
                for _ in 0..STREAM_EVENT_CHANNEL_CAPACITY {
                    if let Some(deadline) = timeout_deadline
                        && exit_status.is_none()
                        && Instant::now() >= deadline
                    {
                        break;
                    }
                    if let Some(deadline) = drain_deadline
                        && Instant::now() >= deadline
                    {
                        break;
                    }
                    match rx.try_recv() {
                        Ok(ev) => handle_pipe_event(
                            ev,
                            stdout_sink,
                            stderr_sink,
                            &mut stdout_buf,
                            &mut stderr_buf,
                            &mut stdout_eof,
                            &mut stderr_eof,
                        ),
                        Err(mpsc::TryRecvError::Empty) => break,
                        Err(mpsc::TryRecvError::Disconnected) => {
                            channel_disconnected = true;
                            break;
                        }
                    }
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                channel_disconnected = true;
            }
        }
    }

    // Drop receiver first so any detached reader thread blocked on a full
    // channel unblocks immediately instead of staying parked.
    drop(rx);

    let stdout_drain_timed_out = !stdout_eof;
    let stderr_drain_timed_out = !stderr_eof;

    // Only join reader threads that already reached EOF (or exited early when
    // the channel disconnected unexpectedly); joining a thread stuck on a
    // leaked grandchild pipe FD would hang!
    if stdout_eof || (channel_disconnected && stdout_buf.io_error.is_none()) {
        stdout_handle.join().map_err(|_| ProcMacroStreamError::StreamThreadPanicked { stream: "stdout" })?;
    }
    if stderr_eof || (channel_disconnected && stderr_buf.io_error.is_none()) {
        stderr_handle.join().map_err(|_| ProcMacroStreamError::StreamThreadPanicked { stream: "stderr" })?;
    }

    let status = match exit_status {
        Some(status) => status,
        None => child.wait().map_err(|source| ProcMacroStreamError::Io {
            context: "wait-child",
            source,
        })?,
    };

    stdout_buf.finish();
    stderr_buf.finish();

    if let Some((context, source)) = stdout_buf.io_error {
        return Err(ProcMacroStreamError::Io { context, source });
    }
    if let Some((context, source)) = stderr_buf.io_error {
        return Err(ProcMacroStreamError::Io { context, source });
    }

    Ok(StreamedProcessOutput {
        status,
        did_timeout,
        stdout_captured: stdout_buf.captured,
        stderr_captured: stderr_buf.captured,
        stdout_total_bytes: stdout_buf.total_bytes,
        stderr_total_bytes: stderr_buf.total_bytes,
        stdout_truncated: stdout_buf.truncated,
        stderr_truncated: stderr_buf.truncated,
        stdout_drain_timed_out,
        stderr_drain_timed_out,
        first_stderr_chunk_elapsed_ms: stderr_buf.first_chunk_elapsed_ms,
    })
}

fn kill_and_reap_child(child: &mut Child) -> Result<ExitStatus, ProcMacroStreamError> {
    if let Err(err) = child.kill()
        && err.kind() != ErrorKind::InvalidInput
    {
        return Err(ProcMacroStreamError::Io {
            context: "kill-timed-out-child",
            source: err,
        });
    }
    child.wait().map_err(|source| ProcMacroStreamError::Io {
        context: "wait-killed-child",
        source,
    })
}

fn handle_pipe_event(
    event: PipeEvent,
    stdout_sink: &mut (dyn Write + Send),
    stderr_sink: &mut (dyn Write + Send),
    stdout_buf: &mut CaptureBuffer,
    stderr_buf: &mut CaptureBuffer,
    stdout_eof: &mut bool,
    stderr_eof: &mut bool,
) {
    match event {
        PipeEvent::Data {
            channel,
            bytes,
            elapsed_ms,
        } => match channel {
            StreamChannel::Stdout => {
                forward_and_record(stdout_sink, stdout_buf, &bytes, elapsed_ms, "write-stdout", "flush-stdout");
            }
            StreamChannel::Stderr => {
                forward_and_record(stderr_sink, stderr_buf, &bytes, elapsed_ms, "write-stderr", "flush-stderr");
            }
        },
        PipeEvent::ReadError {
            channel,
            context,
            source,
        } => {
            let (buf, eof) = match channel {
                StreamChannel::Stdout => (stdout_buf, stdout_eof),
                StreamChannel::Stderr => (stderr_buf, stderr_eof),
            };
            if buf.io_error.is_none() {
                buf.io_error = Some((context, source));
            }
            *eof = true;
        }
        PipeEvent::Eof { channel } => match channel {
            StreamChannel::Stdout => *stdout_eof = true,
            StreamChannel::Stderr => *stderr_eof = true,
        },
    }
}

fn forward_and_record(
    sink: &mut (dyn Write + Send),
    buf: &mut CaptureBuffer,
    bytes: &[u8],
    elapsed_ms: u64,
    write_ctx: &'static str,
    flush_ctx: &'static str,
) {
    buf.record_chunk(bytes, elapsed_ms);
    if buf.io_error.is_none() {
        if let Err(err) = sink.write_all(bytes) {
            buf.io_error = Some((write_ctx, err));
        } else if let Err(err) = sink.flush() {
            buf.io_error = Some((flush_ctx, err));
        }
    }
}

fn read_pipe_to_channel<R: Read>(
    mut reader: R,
    channel: StreamChannel,
    started_at: Instant,
    read_ctx: &'static str,
    tx: mpsc::SyncSender<PipeEvent>,
) {
    let mut buf = [0u8; STREAM_CHUNK_BYTES];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => {
                let _ = tx.send(PipeEvent::Eof { channel });
                break;
            }
            Ok(n) => {
                let elapsed_ms = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
                if tx
                    .send(PipeEvent::Data {
                        channel,
                        bytes: buf[..n].to_vec(),
                        elapsed_ms,
                    })
                    .is_err()
                {
                    break;
                }
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(source) => {
                let _ = tx.send(PipeEvent::ReadError {
                    channel,
                    context: read_ctx,
                    source,
                });
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crunch_rust_cache_core::procmacro_id::ElfDylibIdentityKind;

    use super::*;

    #[test]
    fn compute_procmacro_file_id_validates_bounds_and_computes_fallback() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file_path = dir.path().join("fake_procmacro.so");
        let payload = b"not-an-elf-payload";
        fs::write(&file_path, payload).expect("write");

        let empty_err = compute_procmacro_file_id(Path::new(""), &ElfDylibIdPolicy::default(), 1024).unwrap_err();
        assert!(matches!(empty_err, ProcMacroStreamError::EmptyPath));

        let zero_err = compute_procmacro_file_id(&file_path, &ElfDylibIdPolicy::default(), 0).unwrap_err();
        assert!(matches!(zero_err, ProcMacroStreamError::ZeroMaxBytes));

        let too_large = compute_procmacro_file_id(&file_path, &ElfDylibIdPolicy::default(), 4).unwrap_err();
        assert!(matches!(too_large, ProcMacroStreamError::FileTooLarge { .. }));

        let id = compute_procmacro_file_id(&file_path, &ElfDylibIdPolicy::default(), 1024).expect("compute");
        let expected = blake3::hash(payload).to_hex().to_string();
        assert_eq!(id.kind, ElfDylibIdentityKind::RawFallback(expected.clone()));
        assert_eq!(id.digest_hex, expected);
    }

    #[test]
    fn run_command_streaming_tee_captures_both_stdout_and_stderr() {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("printf 'out-1\\n'; printf 'err-1\\n' >&2");
        let mut stdout_sink = Vec::new();
        let mut stderr_sink = Vec::new();

        let output = run_command_streaming_tee(&mut cmd, &mut stdout_sink, &mut stderr_sink, 1024).expect("run");
        assert!(output.status.success());
        assert!(!output.did_timeout);
        assert_eq!(stdout_sink, b"out-1\n");
        assert_eq!(stderr_sink, b"err-1\n");
        assert_eq!(output.stdout_captured, b"out-1\n");
        assert_eq!(output.stderr_captured, b"err-1\n");
        assert_eq!(output.stdout_total_bytes, 6);
        assert_eq!(output.stderr_total_bytes, 6);
        assert!(!output.stdout_truncated);
        assert!(!output.stderr_truncated);
        assert!(!output.stdout_drain_timed_out);
        assert!(!output.stderr_drain_timed_out);
        assert!(output.first_stderr_chunk_elapsed_ms.is_some());
    }

    #[test]
    fn line_safe_capture_never_emits_partial_line_across_chunk_boundaries() {
        let mut buf = CaptureBuffer::new(25, true);
        // Line 1: 12 bytes (fits)
        buf.record_chunk(b"{\"line\":1}\n", 1);
        // Line 2 split across chunks: 12 bytes (total 23 <= 25, fits)
        buf.record_chunk(b"{\"lin", 2);
        buf.record_chunk(b"e\":2}\n", 3);
        // Line 3 split across chunks: 11 bytes (total 34 > 25, must NOT leave partial "{\"li")
        buf.record_chunk(b"{\"li", 4);
        buf.record_chunk(b"ne\":3}\n", 5);
        // Line 4: 4 bytes (must stay stopped after truncation)
        buf.record_chunk(b"x\n", 6);
        buf.finish();

        assert!(buf.truncated);
        assert_eq!(buf.captured, b"{\"line\":1}\n{\"line\":2}\n");
    }

    #[test]
    fn timeout_kills_hung_child_and_bounded_drain_survives_leaked_grandchild() {
        let mut cmd = Command::new("sh");
        // Spawn a grandchild holding stdout/stderr open for 5s, while parent sleeps 5s.
        cmd.arg("-c").arg("(sleep 5) & sleep 5");
        let mut stdout_sink = Vec::new();
        let mut stderr_sink = Vec::new();

        let started = Instant::now();
        let output =
            run_command_streaming_tee_with_config(&mut cmd, &mut stdout_sink, &mut stderr_sink, StreamTeeConfig {
                max_stdout_capture_bytes: 1024,
                max_stderr_capture_bytes: 1024,
                timeout: Some(Duration::from_millis(80)),
                preserve_complete_lines: true,
                post_exit_drain_timeout: Duration::from_millis(80),
                poll_interval: Duration::from_millis(10),
            })
            .expect("timeout run should return cleanly");
        let elapsed = started.elapsed();

        assert!(output.did_timeout);
        assert!(!output.status.success());
        assert!(
            elapsed < Duration::from_secs(2),
            "timeout + bounded drain must not wait for 5s leaked grandchild (took {elapsed:?})"
        );
    }
}
