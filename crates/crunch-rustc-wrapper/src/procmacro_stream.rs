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
use std::process::Command;
use std::process::ExitStatus;
use std::process::Stdio;
use std::thread;
use std::time::Instant;

use crunch_rust_cache_core::procmacro_id::ElfDylibIdPolicy;
use crunch_rust_cache_core::procmacro_id::ElfDylibIdentity;
use crunch_rust_cache_core::procmacro_id::compute_elf_dylib_id;
use crunch_rust_cache_core::procmacro_id::compute_elf_dylib_id_with_policy;

/// Chunk size (8 KiB) used by the live stdout/stderr tee reader threads so
/// small Cargo artifact JSON lines are flushed immediately upon arrival.
pub const STREAM_CHUNK_BYTES: usize = 8_192;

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

/// Output captured while streaming a child process's stdout and stderr live to
/// caller-provided sinks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamedProcessOutput {
    pub status: ExitStatus,
    pub stdout_captured: Vec<u8>,
    pub stderr_captured: Vec<u8>,
    pub stdout_total_bytes: u64,
    pub stderr_total_bytes: u64,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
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

struct StreamDrainResult {
    captured: Vec<u8>,
    total_bytes: u64,
    truncated: bool,
    first_chunk_elapsed_ms: Option<u64>,
    io_error: Option<(&'static str, std::io::Error)>,
}

/// Execute `command` with piped stdout and stderr, forwarding every 8 KiB chunk
/// immediately (+ flush) to `stdout_sink` and `stderr_sink` while the child is
/// still running, and simultaneously teeing up to `max_capture_bytes` of each
/// stream into memory.
///
/// Forwarding stderr chunks immediately is essential for Cargo's
/// `--json=artifacts` pipelined compilation, allowing Cargo to start downstream
/// crates as soon as `.rmeta` finishes instead of waiting for full codegen.
pub fn run_command_streaming_tee(
    command: &mut Command,
    stdout_sink: &mut (dyn Write + Send),
    stderr_sink: &mut (dyn Write + Send),
    max_capture_bytes: usize,
) -> Result<StreamedProcessOutput, ProcMacroStreamError> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());

    let started_at = Instant::now();
    let mut child = command.spawn().map_err(|source| ProcMacroStreamError::Io {
        context: "spawn-child",
        source,
    })?;

    let child_stdout = child.stdout.take().ok_or(ProcMacroStreamError::MissingPipe { stream: "stdout" })?;
    let child_stderr = child.stderr.take().ok_or(ProcMacroStreamError::MissingPipe { stream: "stderr" })?;

    let (wait_result, stdout_join, stderr_join) = thread::scope(|scope| {
        let stdout_handle = scope.spawn(move || {
            drain_stream_live(
                child_stdout,
                stdout_sink,
                max_capture_bytes,
                started_at,
                "read-stdout",
                "write-stdout",
                "flush-stdout",
            )
        });
        let stderr_handle = scope.spawn(move || {
            drain_stream_live(
                child_stderr,
                stderr_sink,
                max_capture_bytes,
                started_at,
                "read-stderr",
                "write-stderr",
                "flush-stderr",
            )
        });

        let wait_result = child.wait();
        let stdout_join = stdout_handle.join();
        let stderr_join = stderr_handle.join();
        (wait_result, stdout_join, stderr_join)
    });

    let stdout_drain = stdout_join.map_err(|_| ProcMacroStreamError::StreamThreadPanicked { stream: "stdout" })?;
    let stderr_drain = stderr_join.map_err(|_| ProcMacroStreamError::StreamThreadPanicked { stream: "stderr" })?;
    let status = wait_result.map_err(|source| ProcMacroStreamError::Io {
        context: "wait-child",
        source,
    })?;

    if let Some((context, source)) = stdout_drain.io_error {
        return Err(ProcMacroStreamError::Io { context, source });
    }
    if let Some((context, source)) = stderr_drain.io_error {
        return Err(ProcMacroStreamError::Io { context, source });
    }

    Ok(StreamedProcessOutput {
        status,
        stdout_captured: stdout_drain.captured,
        stderr_captured: stderr_drain.captured,
        stdout_total_bytes: stdout_drain.total_bytes,
        stderr_total_bytes: stderr_drain.total_bytes,
        stdout_truncated: stdout_drain.truncated,
        stderr_truncated: stderr_drain.truncated,
        first_stderr_chunk_elapsed_ms: stderr_drain.first_chunk_elapsed_ms,
    })
}

fn drain_stream_live<R: Read>(
    mut reader: R,
    sink: &mut (dyn Write + Send),
    max_capture_bytes: usize,
    started_at: Instant,
    read_ctx: &'static str,
    write_ctx: &'static str,
    flush_ctx: &'static str,
) -> StreamDrainResult {
    let mut buf = [0u8; STREAM_CHUNK_BYTES];
    let mut captured = Vec::new();
    let mut total_bytes = 0u64;
    let mut truncated = false;
    let mut first_chunk_elapsed_ms = None;
    let mut io_error: Option<(&'static str, std::io::Error)> = None;

    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if first_chunk_elapsed_ms.is_none() {
                    let elapsed = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX);
                    first_chunk_elapsed_ms = Some(elapsed);
                }

                let chunk = &buf[..n];
                total_bytes = total_bytes.saturating_add(n as u64);

                let remaining = max_capture_bytes.saturating_sub(captured.len());
                if remaining > 0 {
                    let to_copy = n.min(remaining);
                    captured.extend_from_slice(&chunk[..to_copy]);
                    if n > to_copy {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }

                if io_error.is_none() {
                    if let Err(err) = sink.write_all(chunk) {
                        io_error = Some((write_ctx, err));
                    } else if let Err(err) = sink.flush() {
                        io_error = Some((flush_ctx, err));
                    }
                }
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => {
                if io_error.is_none() {
                    io_error = Some((read_ctx, err));
                }
                break;
            }
        }
    }

    StreamDrainResult {
        captured,
        total_bytes,
        truncated,
        first_chunk_elapsed_ms,
        io_error,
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
        assert_eq!(stdout_sink, b"out-1\n");
        assert_eq!(stderr_sink, b"err-1\n");
        assert_eq!(output.stdout_captured, b"out-1\n");
        assert_eq!(output.stderr_captured, b"err-1\n");
        assert_eq!(output.stdout_total_bytes, 6);
        assert_eq!(output.stderr_total_bytes, 6);
        assert!(!output.stdout_truncated);
        assert!(!output.stderr_truncated);
        assert!(output.first_stderr_chunk_elapsed_ms.is_some());
    }
}
