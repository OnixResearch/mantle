#![forbid(unsafe_code)]

//! Pure-Rust Lattice runner for `workflows/mantle-corpus-eval.ncl` (zero Nushell, zero Python,
//! zero POSIX scripts, zero coreutils `timeout`).
//!
//! Subcommands (invoked by the serial 10-node Lattice workflow, each arm consuming the previous
//! node's JSON on stdin and re-verifying its corpus BLAKE3 binding):
//! - `preflight`: contract-check the Nickel corpus manifests through `mantle eval`, verify that
//!   `top100_pins.json` matches the manifest, and BLAKE3-bind every corpus input.
//! - `pin-top100 [--pilot-only]`: resolve exact GitHub HEAD SHAs into
//!   `evals/corpus/top100_pins.json`.
//! - `arm-top100`: live clone + onboard + `migrate-flake` over the 20 pilot repos plus 20 non-pilot
//!   repos (seeded, stratified across `framework` / `infra_os` / `app`); a migration only counts
//!   when it resolves real store paths and PATH entries. Includes the apples-to-apples devShell
//!   activation duel (`mantle shell --print-env json` vs `nix print-dev-env --json` on the same
//!   pinned fixture flake).
//! - `arm-nixpkgs`: strict exact-attr `mantle search` over the top-100 package slice (indexed
//!   lookup, informational) plus the like-for-like catalog evaluation duel (`mantle eval` cold/warm
//!   vs `nix eval --json --expr` over identical data).
//! - `arm-build`: package fetch/run parity, relocation (`mantle adopt`), ELF ABI digest equality,
//!   composefs, and `mantle tree` vs `nix path-info -Sh` closure inspection.
//! - `arm-iroh`: per-tier Iroh QUIC transfer measurements (`jq`, `ripgrep`, `nushell`): Bao range
//!   payload ratio, wire bytes, range/full latency, full-pull vs `nix-store --dump` throughput.
//! - `verdict`: recompute provenance, cross-check every arm's binding, enforce floors, emit the
//!   report, scoreboard and gap backlog. Always prints `CORPUS_ROUTE=PASS|REGRESS`.
//! - `publish` / `triage`: seal a PASS verdict or fail closed.
//!
//! Every Mantle invocation runs with a counting Nix shim directory first on `PATH` (hard links of
//! this runner named `nix`, `nix-store`, ...) and a `/proc` descendant watch for Nix processes
//! started by absolute path, so `mantle_nix_invocations` is measured, never assumed.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::env;
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::ExitCode;
use std::process::Stdio;
use std::sync::OnceLock;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::Duration;
use std::time::Instant;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use serde_json::Value;
use serde_json::json;

/// Nix-family executables intercepted by the counting shim and the `/proc` watch.
const NIX_FAMILY: &[&str] = &[
    "nix",
    "nix-store",
    "nix-build",
    "nix-instantiate",
    "nix-env",
    "nix-shell",
    "nix-daemon",
    "nix-hash",
    "nix-prefetch-url",
    "nix-copy-closure",
    "nix-collect-garbage",
    "nix-channel",
];
const NIX_SHIM_MARKER: &str = ".mantle-corpus-nix-shim";
const NIX_SHIM_LOG: &str = "nix-invocations.log";
/// Fixed seed for the stratified non-pilot sample ("mantlev2"); changing it is a corpus change.
const SAMPLE_SEED: u64 = 0x6d61_6e74_6c65_7632;
const NON_PILOT_SAMPLE: usize = 20;
const SAMPLE_CATEGORIES: [&str; 3] = ["framework", "infra_os", "app"];
const DEVSHELL_TOOLS: [&str; 3] = ["rg", "jq", "fd"];
const DEVSHELL_WARMUP: usize = 3;
const DEVSHELL_RUNS: usize = 15;
const CATALOG_WARMUP: usize = 1;
const CATALOG_RUNS: usize = 7;
const MAX_CAPTURE_BYTES: u64 = 64 * 1024 * 1024;

/// Files whose BLAKE3 digests form `corpus_blake3`.
const CORPUS_FILES: [&str; 6] = [
    "workflows/mantle-corpus-eval.ncl",
    "evals/corpus/top100_nix_repos.ncl",
    "evals/corpus/nixpkgs_slices.ncl",
    "evals/corpus/top100_pins.json",
    "crates/mantle-bench/bin/mantle_corpus_eval.rs",
    "crates/mantle-bench/Cargo.toml",
];
const PINS_PATH: &str = "evals/corpus/top100_pins.json";

// ---------------------------------------------------------------------------------------------
// Small numeric helpers
// ---------------------------------------------------------------------------------------------

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn percentile(vals: &[f64], pct: f64) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    let mut sorted = vals.to_vec();
    sorted.sort_by(f64::total_cmp);
    let raw_idx = ((sorted.len().saturating_sub(1) as f64) * pct).round();
    let idx = (raw_idx as usize).min(sorted.len().saturating_sub(1));
    round3(sorted[idx])
}

fn mean(vals: &[f64]) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    vals.iter().sum::<f64>() / (vals.len() as f64)
}

fn stddev(vals: &[f64]) -> f64 {
    if vals.len() < 2 {
        return 0.0;
    }
    let m = mean(vals);
    let var = vals.iter().map(|v| (v - m) * (v - m)).sum::<f64>() / ((vals.len() - 1) as f64);
    var.sqrt()
}

/// Summary statistics for a timed series (sample standard deviation).
fn stats(vals: &[f64]) -> Value {
    let min = vals.iter().copied().fold(f64::INFINITY, f64::min);
    let max = vals.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    json!({
        "n": vals.len(),
        "p50_ms": percentile(vals, 0.5),
        "p95_ms": percentile(vals, 0.95),
        "mean_ms": round3(mean(vals)),
        "stddev_ms": round3(stddev(vals)),
        "min_ms": if vals.is_empty() { 0.0 } else { round3(min) },
        "max_ms": if vals.is_empty() { 0.0 } else { round3(max) },
        "samples_ms": vals.iter().map(|v| round3(*v)).collect::<Vec<f64>>(),
    })
}

fn ratio(numer: f64, denom: f64) -> f64 {
    if numer > 0.0 && denom > 0.0 {
        round2(numer / denom)
    } else {
        0.0
    }
}

fn trunc(s: &str, n: usize) -> String {
    s.trim().chars().take(n).collect()
}

fn now_nanos() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos())
}

/// RFC 3339 UTC timestamp from the system clock (civil-from-days, no external crates).
fn timestamp_utc() -> String {
    let secs = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let days = i64::try_from(secs / 86_400).unwrap_or(0);
    let rem = secs % 86_400;
    let (hh, mm, ss) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

// ---------------------------------------------------------------------------------------------
// Scratch directories (unique, created atomically with `create_dir`, never remove-then-create)
// ---------------------------------------------------------------------------------------------

fn unique_dir(tag: &str) -> Result<PathBuf, String> {
    let base = env::temp_dir();
    for attempt in 0..64u32 {
        let candidate = base.join(format!("mantle-corpus-{tag}-{}-{}-{attempt}", std::process::id(), now_nanos()));
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(format!("creating scratch dir {}: {err}", candidate.display())),
        }
    }
    Err(format!("could not allocate a unique scratch dir for {tag}"))
}

/// Removes a scratch directory when dropped.
struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(tag: &str) -> Result<Self, String> {
        unique_dir(tag).map(Self)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

static IO_DIR: OnceLock<Result<PathBuf, String>> = OnceLock::new();
static IO_SEQ: AtomicU64 = AtomicU64::new(0);

fn io_dir() -> Result<&'static Path, String> {
    match IO_DIR.get_or_init(|| unique_dir("io")) {
        Ok(p) => Ok(p.as_path()),
        Err(e) => Err(e.clone()),
    }
}

fn cleanup_io_dir() {
    if let Some(Ok(p)) = IO_DIR.get() {
        let _ = fs::remove_dir_all(p);
    }
}

// ---------------------------------------------------------------------------------------------
// Process execution: native spawn + bounded try_wait polling + kill on timeout
// ---------------------------------------------------------------------------------------------

struct CmdOut {
    code: i32,
    stdout: String,
    stderr: String,
    ms: f64,
    timed_out: bool,
    /// Nix-family processes observed (via `/proc`) as descendants of this command.
    nix_descendants: usize,
}

impl CmdOut {
    fn failed(stderr: String) -> Self {
        Self {
            code: 127,
            stdout: String::new(),
            stderr,
            ms: 0.0,
            timed_out: false,
            nix_descendants: 0,
        }
    }

    fn ok(&self) -> bool {
        self.code == 0 && !self.timed_out
    }

    fn err_text(&self, n: usize) -> String {
        if self.timed_out {
            return format!("timeout after {:.0} ms", self.ms);
        }
        if self.stderr.trim().is_empty() {
            trunc(&self.stdout, n)
        } else {
            trunc(&self.stderr, n)
        }
    }
}

fn read_capped(path: &Path) -> String {
    let Ok(file) = fs::File::open(path) else {
        return String::new();
    };
    let mut buf = Vec::new();
    let _ = file.take(MAX_CAPTURE_BYTES).read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

struct ExecSpec<'a> {
    program: &'a str,
    args: &'a [&'a str],
    cwd: Option<&'a Path>,
    timeout_secs: u64,
    path_env: Option<&'a OsStr>,
    xdg_cache_home: Option<&'a OsStr>,
    watch_nix: bool,
}

fn exec(spec: &ExecSpec<'_>) -> CmdOut {
    let dir = match io_dir() {
        Ok(d) => d,
        Err(e) => return CmdOut::failed(e),
    };
    let seq = IO_SEQ.fetch_add(1, Ordering::Relaxed);
    let out_path = dir.join(format!("{seq}.out"));
    let err_path = dir.join(format!("{seq}.err"));
    let (out_file, err_file) = match (fs::File::create(&out_path), fs::File::create(&err_path)) {
        (Ok(o), Ok(e)) => (o, e),
        _ => return CmdOut::failed("creating capture files".to_string()),
    };
    let mut cmd = Command::new(spec.program);
    cmd.args(spec.args).stdin(Stdio::null()).stdout(Stdio::from(out_file)).stderr(Stdio::from(err_file));
    if let Some(cwd) = spec.cwd {
        cmd.current_dir(cwd);
    }
    if let Some(path_env) = spec.path_env {
        cmd.env("PATH", path_env);
    }
    if let Some(xdg) = spec.xdg_cache_home {
        cmd.env("XDG_CACHE_HOME", xdg);
    }
    if spec.watch_nix {
        cmd.env("MANTLE_DISABLE_NIX_DAEMON_FASTPATH", "1");
        cmd.env("MANTLE_NIX_DAEMON_SOCKET", "/nonexistent");
    }
    let start = Instant::now();
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            let _ = fs::remove_file(&out_path);
            let _ = fs::remove_file(&err_path);
            return CmdOut::failed(format!("spawn {}: {err}", spec.program));
        }
    };
    let (code, timed_out, nix_descendants, ms) = wait_bounded(&mut child, start, spec.timeout_secs, spec.watch_nix);
    let stdout = read_capped(&out_path);
    let stderr = read_capped(&err_path);
    let _ = fs::remove_file(&out_path);
    let _ = fs::remove_file(&err_path);
    CmdOut {
        code,
        stdout,
        stderr,
        ms,
        timed_out,
        nix_descendants,
    }
}

/// Poll `try_wait` (100 us granularity for the first 50 ms, then 1 ms) until exit or deadline.
/// When `watch_nix` is true, scans `/proc` immediately, every 1 ms, and once right before
/// returning.
fn wait_bounded(child: &mut Child, start: Instant, timeout_secs: u64, watch_nix: bool) -> (i32, bool, usize, f64) {
    let deadline = Duration::from_secs(timeout_secs.max(1));
    let pid = child.id();
    let mut seen_nix: BTreeSet<u32> = BTreeSet::new();
    let mut next_scan = Duration::ZERO;
    loop {
        let elapsed = start.elapsed();
        if watch_nix && elapsed >= next_scan {
            scan_nix_descendants(pid, &mut seen_nix);
            next_scan = elapsed + Duration::from_millis(1);
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if watch_nix {
                    scan_nix_descendants(pid, &mut seen_nix);
                }
                let ms = round3(start.elapsed().as_secs_f64() * 1000.0);
                return (status.code().unwrap_or(-1), false, seen_nix.len(), ms);
            }
            Ok(None) => {}
            Err(_) => {
                if watch_nix {
                    scan_nix_descendants(pid, &mut seen_nix);
                }
                let ms = round3(start.elapsed().as_secs_f64() * 1000.0);
                return (-1, false, seen_nix.len(), ms);
            }
        }
        if elapsed >= deadline {
            if watch_nix {
                scan_nix_descendants(pid, &mut seen_nix);
            }
            let _ = child.kill();
            let _ = child.wait();
            return (124, true, seen_nix.len(), round3(elapsed.as_secs_f64() * 1000.0));
        }
        let nap = if elapsed < Duration::from_millis(50) { 100 } else { 1000 };
        thread::sleep(Duration::from_micros(nap));
    }
}

/// Parse `/proc/<pid>/stat` into `(comm, ppid)`.
fn proc_stat(pid: u32) -> Option<(String, u32)> {
    let raw = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let open = raw.find('(')?;
    let close = raw.rfind(')')?;
    let comm = raw.get(open + 1..close)?.to_string();
    let rest = raw.get(close + 2..)?;
    let mut fields = rest.split_whitespace();
    let _state = fields.next()?;
    let ppid = fields.next()?.parse().ok()?;
    Some((comm, ppid))
}

/// Record every live Nix-family process descending from `root` that is not the counting shim.
fn scan_nix_descendants(root: u32, seen: &mut BTreeSet<u32>) {
    let Ok(entries) = fs::read_dir("/proc") else {
        return;
    };
    let mut table: BTreeMap<u32, (String, u32)> = BTreeMap::new();
    for entry in entries.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        if let Some(st) = proc_stat(pid) {
            table.insert(pid, st);
        }
    }
    for (pid, (comm, _)) in &table {
        if !NIX_FAMILY.contains(&comm.as_str()) || seen.contains(pid) {
            continue;
        }
        let exe = fs::read_link(format!("/proc/{pid}/exe")).unwrap_or_default();
        if exe.parent().is_some_and(|d| d.join(NIX_SHIM_MARKER).is_file()) {
            continue;
        }
        let mut cur = *pid;
        for _ in 0..64 {
            let Some((_, ppid)) = table.get(&cur) else {
                break;
            };
            if *ppid == root {
                seen.insert(*pid);
                break;
            }
            if *ppid <= 1 {
                break;
            }
            cur = *ppid;
        }
    }
}

/// Host command (Nix baselines, git, setup): host `PATH`, no Nix watch.
fn run_host(program: &str, args: &[&str], cwd: Option<&Path>, timeout_secs: u64) -> CmdOut {
    exec(&ExecSpec {
        program,
        args,
        cwd,
        timeout_secs,
        path_env: None,
        xdg_cache_home: None,
        watch_nix: false,
    })
}

// ---------------------------------------------------------------------------------------------
// Counting Nix shim (the runner binary itself, hard-linked under Nix-family names)
// ---------------------------------------------------------------------------------------------

/// Entry point when this binary is executed as a Nix-family shim: log and refuse.
fn shim_mode() -> Option<ExitCode> {
    let exe = env::current_exe().ok()?;
    let name = exe.file_name()?.to_str()?.to_string();
    if !NIX_FAMILY.contains(&name.as_str()) {
        return None;
    }
    let dir = exe.parent()?;
    if !dir.join(NIX_SHIM_MARKER).is_file() {
        return None;
    }
    let argv: Vec<String> = env::args().skip(1).map(|a| a.replace(['\n', '\r'], " ")).collect();
    let line = format!("{name} {}\n", argv.join(" "));
    if let Ok(mut f) = fs::OpenOptions::new().append(true).create(true).open(dir.join(NIX_SHIM_LOG)) {
        let _ = f.write_all(line.as_bytes());
    }
    eprintln!("mantle-corpus-eval nix shim: blocked and counted `{name}` exec from the Mantle path");
    Some(ExitCode::from(127))
}

struct NixShim {
    dir: ScratchDir,
    path_env: OsString,
    stripped_dirs: Vec<String>,
    shadowed_dirs: Vec<String>,
}

fn is_nix_only_store_bin(dir: &Path) -> bool {
    let s = dir.to_string_lossy();
    let Some(rest) = s.strip_prefix("/nix/store/") else {
        return false;
    };
    let entry = rest.split('/').next().unwrap_or("");
    let name = entry.split_once('-').map_or("", |(_, n)| n);
    name.starts_with("nix-2.") || name.starts_with("nix-3.") || name.starts_with("lix-")
}

impl NixShim {
    fn install(runner_exe: &Path) -> Result<Self, String> {
        let dir = ScratchDir::new("nix-shim")?;
        for name in NIX_FAMILY {
            let dst = dir.path().join(name);
            if fs::hard_link(runner_exe, &dst).is_err() {
                fs::copy(runner_exe, &dst).map_err(|e| format!("installing nix shim {name}: {e}"))?;
            }
        }
        fs::write(dir.path().join(NIX_SHIM_MARKER), b"mantle-corpus-eval counting nix shim\n")
            .map_err(|e| e.to_string())?;
        fs::write(dir.path().join(NIX_SHIM_LOG), b"").map_err(|e| e.to_string())?;

        let host_path = env::var_os("PATH").unwrap_or_default();
        let mut parts: Vec<PathBuf> = vec![dir.path().to_path_buf()];
        let mut stripped_dirs = Vec::new();
        let mut shadowed_dirs = Vec::new();
        for entry in env::split_paths(&host_path) {
            let has_nix = NIX_FAMILY.iter().any(|n| entry.join(n).exists());
            if has_nix && is_nix_only_store_bin(&entry) {
                stripped_dirs.push(entry.to_string_lossy().into_owned());
                continue;
            }
            if has_nix {
                shadowed_dirs.push(entry.to_string_lossy().into_owned());
            }
            parts.push(entry);
        }
        let path_env = env::join_paths(parts).map_err(|e| format!("joining shim PATH: {e}"))?;
        let shim = Self {
            dir,
            path_env,
            stripped_dirs,
            shadowed_dirs,
        };

        // Self-test: a PATH-resolved `nix` must hit the shim, exit 127, and be counted.
        let probe = exec(&ExecSpec {
            program: "nix",
            args: &["--version"],
            cwd: None,
            timeout_secs: 10,
            path_env: Some(shim.path_env.as_os_str()),
            xdg_cache_home: None,
            watch_nix: false,
        });
        if probe.code != 127 || shim.count() != 1 {
            return Err(format!(
                "fail-closed: nix shim self-test failed (exit={}, counted={})",
                probe.code,
                shim.count()
            ));
        }
        fs::write(shim.dir.path().join(NIX_SHIM_LOG), b"").map_err(|e| e.to_string())?;
        Ok(shim)
    }

    fn count(&self) -> usize {
        fs::read_to_string(self.dir.path().join(NIX_SHIM_LOG)).map_or(0, |s| s.lines().count())
    }

    fn log_lines(&self) -> Vec<String> {
        fs::read_to_string(self.dir.path().join(NIX_SHIM_LOG))
            .map(|s| s.lines().take(20).map(|l| trunc(l, 200)).collect())
            .unwrap_or_default()
    }
}

/// Verified Mantle binary + counting shim + isolated per-run XDG cache + accumulated `/proc`
/// observations.
struct Mantle {
    bin: VerifiedBin,
    shim: NixShim,
    isolated_xdg_cache: ScratchDir,
    proc_observed: std::cell::Cell<usize>,
}

impl Mantle {
    fn new(runner: &VerifiedBin) -> Result<Self, String> {
        let bin = find_mantle()?;
        let shim = NixShim::install(&runner.path)?;
        let isolated_xdg_cache = ScratchDir::new("xdg-cache")?;
        let mantle_cache = isolated_xdg_cache.path().join("mantle");
        fs::create_dir_all(&mantle_cache).map_err(|e| format!("creating isolated mantle cache: {e}"))?;
        let host_nix_index = home_dir().join(".cache/mantle/nix-index");
        if host_nix_index.is_dir() {
            let dst_idx_dir = mantle_cache.join("nix-index");
            let _ = fs::create_dir_all(&dst_idx_dir);
            if let Ok(entries) = fs::read_dir(&host_nix_index) {
                for entry in entries.flatten() {
                    let src = entry.path();
                    if src.is_file() {
                        let dst = dst_idx_dir.join(entry.file_name());
                        if fs::hard_link(&src, &dst).is_err() {
                            let _ = fs::copy(&src, &dst);
                        }
                    }
                }
            }
        }
        Ok(Self {
            bin,
            shim,
            isolated_xdg_cache,
            proc_observed: std::cell::Cell::new(0),
        })
    }

    fn path(&self) -> &str {
        self.bin.path_str()
    }

    fn run(&self, args: &[&str], cwd: Option<&Path>, timeout_secs: u64) -> CmdOut {
        let out = exec(&ExecSpec {
            program: self.path(),
            args,
            cwd,
            timeout_secs,
            path_env: Some(self.shim.path_env.as_os_str()),
            xdg_cache_home: Some(self.isolated_xdg_cache.path().as_os_str()),
            watch_nix: true,
        });
        self.proc_observed.set(self.proc_observed.get() + out.nix_descendants);
        out
    }

    fn nix_invocations(&self) -> usize {
        self.shim.count() + self.proc_observed.get()
    }

    fn nix_accounting(&self) -> Value {
        json!({
            "method": "counting shim dir first on PATH (runner hard-linked as nix-family names, exit 127) + 1ms /proc descendant watch (initial + periodic + exit)",
            "shim_invocations": self.shim.count(),
            "proc_observed_nix_descendants": self.proc_observed.get(),
            "shim_log": self.shim.log_lines(),
            "path_dirs_stripped": self.shim.stripped_dirs,
            "path_dirs_shadowed_by_shim": self.shim.shadowed_dirs,
            "isolated_xdg_cache": true,
            "shim_self_test_ok": true,
        })
    }
}

// ---------------------------------------------------------------------------------------------
// Binary verification & provenance
// ---------------------------------------------------------------------------------------------

struct VerifiedBin {
    path: PathBuf,
    path_s: String,
    blake3: String,
    verified: bool,
}

impl VerifiedBin {
    fn path_str(&self) -> &str {
        &self.path_s
    }
}

fn blake3_file_hex(path: &Path) -> Result<String, String> {
    let mut file = fs::File::open(path).map_err(|e| format!("reading {}: {e}", path.display()))?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf).map_err(|e| format!("reading {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().to_hex().to_string())
}

fn home_dir() -> PathBuf {
    PathBuf::from(env::var("HOME").unwrap_or_else(|_| "/tmp".to_string()))
}

fn user_store_dir() -> PathBuf {
    if let Ok(override_dir) = env::var("MANTLE_USER_STORE")
        && !override_dir.trim().is_empty()
    {
        return PathBuf::from(override_dir.trim());
    }
    home_dir().join(".local/share/mantle/user-store")
}

fn mantle_store_roots() -> [PathBuf; 2] {
    [
        PathBuf::from("/mantle/store"),
        home_dir().join(".local/share/mantle/user-store"),
    ]
}

/// Verify `<store-root>/<blake3[..32]>-<name>/bin/<name>`: in a Mantle store, content-addressed.
fn verify_store_bin(candidate: &Path, name: &str) -> Result<VerifiedBin, String> {
    let canon = fs::canonicalize(candidate).map_err(|e| format!("resolving {}: {e}", candidate.display()))?;
    let blake3 = blake3_file_hex(&canon)?;
    let path_s = canon.to_string_lossy().into_owned();
    let bin_dir = canon.parent().ok_or("binary has no parent")?;
    let entry = bin_dir.parent().ok_or("binary has no store entry")?;
    let root = entry.parent().ok_or("store entry has no root")?;
    let entry_name = entry.file_name().and_then(OsStr::to_str).unwrap_or("");
    let in_store = mantle_store_roots().iter().any(|r| fs::canonicalize(r).is_ok_and(|rc| rc == root));
    let file_ok = canon.file_name().and_then(OsStr::to_str) == Some(name)
        && bin_dir.file_name().and_then(OsStr::to_str) == Some("bin");
    let Some((prefix, suffix)) = entry_name.split_once('-') else {
        return Err(format!("fail-closed: {path_s} is not in a content-addressed Mantle store entry"));
    };
    if !in_store || !file_ok || suffix != name || prefix.len() != 32 || !blake3.starts_with(prefix) {
        return Err(format!(
            "fail-closed: {path_s} is not a verified Mantle-store `{name}` (in_store={in_store}, entry={entry_name}, blake3={})",
            &blake3[..32.min(blake3.len())]
        ));
    }
    Ok(VerifiedBin {
        path: canon,
        path_s,
        blake3,
        verified: true,
    })
}

/// Deterministic Mantle selection: `$MANTLE_CORPUS_MANTLE_BIN` or `~/.local/bin/mantle`, which must
/// resolve to a verified Mantle-store entry. No silent PATH fallback.
fn find_mantle() -> Result<VerifiedBin, String> {
    let cand =
        env::var_os("MANTLE_CORPUS_MANTLE_BIN").map_or_else(|| home_dir().join(".local/bin/mantle"), PathBuf::from);
    verify_store_bin(&cand, "mantle")
}

/// The runner must itself run from a verified Mantle-store entry. `MANTLE_CORPUS_DEV=1` allows a
/// development run but marks `runner_verified=false`, which the verdict rejects.
fn verify_runner() -> Result<VerifiedBin, String> {
    let exe = env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    match verify_store_bin(&exe, "mantle-corpus-eval") {
        Ok(v) => Ok(v),
        Err(err) if env::var("MANTLE_CORPUS_DEV").as_deref() == Ok("1") => {
            eprintln!("warning: {err} (MANTLE_CORPUS_DEV=1: continuing unverified)");
            let canon = fs::canonicalize(&exe).unwrap_or(exe);
            let blake3 = blake3_file_hex(&canon)?;
            let path_s = canon.to_string_lossy().into_owned();
            Ok(VerifiedBin {
                path: canon,
                path_s,
                blake3,
                verified: false,
            })
        }
        Err(err) => Err(err),
    }
}

fn corpus_binding() -> Result<(String, Value), String> {
    let mut lines: Vec<String> = Vec::new();
    let mut files = serde_json::Map::new();
    for rel in CORPUS_FILES {
        let path = Path::new(rel);
        if !path.is_file() {
            return Err(format!("fail-closed: missing corpus file {rel}"));
        }
        let h = blake3_file_hex(path)?;
        lines.push(format!("{h}  {rel}"));
        files.insert(rel.to_string(), Value::String(h));
    }
    Ok((blake3::hash(lines.join("\n").as_bytes()).to_hex().to_string(), Value::Object(files)))
}

fn hostname() -> String {
    fs::read_to_string("/proc/sys/kernel/hostname").map_or_else(|_| "unknown".to_string(), |s| s.trim().to_string())
}

fn nix_version() -> String {
    let out = run_host("nix", &["--version"], None, 15);
    if out.ok() {
        out.stdout.trim().to_string()
    } else {
        String::new()
    }
}

/// Full provenance block bound into every arm and the final report.
fn provenance(mantle: &VerifiedBin, runner: &VerifiedBin) -> Result<Value, String> {
    let (corpus_blake3, corpus_files) = corpus_binding()?;
    let pins_blake3 = blake3_file_hex(Path::new(PINS_PATH))?;
    let commit = run_host("git", &["rev-parse", "HEAD"], None, 10);
    let dirty = run_host("git", &["status", "--porcelain", "--untracked-files=no"], None, 20);
    let dirty_code = dirty.ok()
        && dirty.stdout.lines().any(|l| {
            let t = l.trim();
            !t.is_empty()
                && !t.ends_with("evals/results/corpus-report.v1.json")
                && !t.ends_with("evals/results/CORPUS_SCOREBOARD.md")
                && !t.ends_with("evals/results/compatibility-gaps.json")
        });
    let nix_index_midx = home_dir().join(".cache/mantle/nix-index/x86_64-linux.midx");
    let nix_index_json = home_dir().join(".cache/mantle/nix-index/x86_64-linux.json");
    let nix_index_blake3 = if nix_index_midx.is_file() {
        blake3_file_hex(&nix_index_midx).unwrap_or_default()
    } else if nix_index_json.is_file() {
        blake3_file_hex(&nix_index_json).unwrap_or_default()
    } else {
        String::new()
    };
    Ok(json!({
        "commit_sha": if commit.ok() { commit.stdout.trim().to_string() } else { String::new() },
        "worktree_dirty_tracked": dirty_code,
        "mantle_bin_path": mantle.path_s,
        "mantle_bin_blake3": mantle.blake3,
        "mantle_bin_verified": mantle.verified,
        "runner_bin_path": runner.path_s,
        "runner_bin_blake3": runner.blake3,
        "runner_verified": runner.verified,
        "nix_version": nix_version(),
        "nix_index_blake3": nix_index_blake3,
        "pins_blake3": pins_blake3,
        "corpus_blake3": corpus_blake3,
        "corpus_files": corpus_files,
        "hostname": hostname(),
        "timestamp_utc": timestamp_utc(),
    }))
}

fn read_stdin_string() -> String {
    let mut buf = String::new();
    let _ = std::io::stdin().read_to_string(&mut buf);
    buf
}

/// Verify the upstream node's JSON on stdin carries the same corpus binding and Mantle binary.
fn verify_upstream(stdin: &str, prov: &Value) -> Result<Value, String> {
    let trimmed = stdin.trim();
    if trimmed.is_empty() {
        return Err("fail-closed: empty upstream stdin (expected preflight/arm JSON)".to_string());
    }
    let start = trimmed.find('{').ok_or("fail-closed: upstream stdin has no JSON object")?;
    let upstream: Value = serde_json::from_str(&trimmed[start..]).map_err(|e| format!("parse upstream JSON: {e}"))?;
    let up = &upstream["provenance"];
    for key in ["corpus_blake3", "mantle_bin_blake3", "pins_blake3"] {
        let want = prov[key].as_str().unwrap_or("");
        let got = up[key].as_str().unwrap_or("");
        if want.is_empty() || got != want {
            return Err(format!("fail-closed: upstream {key} mismatch (upstream={got}, recomputed={want})"));
        }
    }
    Ok(json!({
        "upstream_schema": upstream["schema"],
        "upstream_binding_verified": true,
    }))
}

struct ArmCtx {
    runner: VerifiedBin,
    mantle: Mantle,
    prov: Value,
    chain: Value,
}

fn arm_ctx() -> Result<ArmCtx, String> {
    let stdin = read_stdin_string();
    let runner = verify_runner()?;
    let mantle = Mantle::new(&runner)?;
    let prov = provenance(&mantle.bin, &runner)?;
    let chain = verify_upstream(&stdin, &prov)?;
    Ok(ArmCtx {
        runner,
        mantle,
        prov,
        chain,
    })
}

fn emit(value: &Value) -> Result<(), String> {
    println!("{}", serde_json::to_string_pretty(value).map_err(|e| e.to_string())?);
    Ok(())
}

fn mantle_eval_json(mantle: &Mantle, rel: &str) -> Result<Value, String> {
    let out = mantle.run(&["eval", rel, "--json"], None, 60);
    if !out.ok() {
        return Err(format!("fail-closed: mantle eval {rel} failed: {}", out.err_text(400)));
    }
    serde_json::from_str(&out.stdout).map_err(|e| format!("parse {rel} JSON: {e}"))
}

fn locked_nixpkgs() -> Result<(String, Value), String> {
    let out = run_host("nix", &["flake", "metadata", "nixpkgs", "--json"], None, 60);
    if !out.ok() {
        return Err(format!("fail-closed: cannot lock nixpkgs: {}", out.err_text(300)));
    }
    let meta: Value = serde_json::from_str(&out.stdout).map_err(|e| e.to_string())?;
    let url = meta["url"].as_str().unwrap_or("").to_string();
    if url.is_empty() || !url.contains("narHash=") {
        return Err("fail-closed: nixpkgs registry entry did not resolve to a narHash-locked url".to_string());
    }
    Ok((url, meta["locked"].clone()))
}

// ---------------------------------------------------------------------------------------------
// preflight / pin-top100
// ---------------------------------------------------------------------------------------------

fn repo_slug(r: &Value) -> String {
    format!("{}/{}", r["owner"].as_str().unwrap_or(""), r["repo"].as_str().unwrap_or(""))
}

fn cmd_preflight() -> Result<(), String> {
    let _stdin = read_stdin_string();
    let runner = verify_runner()?;
    let mantle = Mantle::new(&runner)?;
    let prov = provenance(&mantle.bin, &runner)?;

    // `mantle eval` exports through the embedded Nickel evaluator, applying every contract.
    let _workflow = mantle_eval_json(&mantle, "workflows/mantle-corpus-eval.ncl")?;
    let top100 = mantle_eval_json(&mantle, "evals/corpus/top100_nix_repos.ncl")?;
    let slices = mantle_eval_json(&mantle, "evals/corpus/nixpkgs_slices.ncl")?;

    let repos = top100["repos"].as_array().ok_or("top100 missing repos array")?;
    let slugs: BTreeSet<String> = repos.iter().map(repo_slug).collect();
    let pilot_count = repos.iter().filter(|r| r["pilot"].as_bool().unwrap_or(false)).count();
    if repos.len() < 100 || slugs.len() != repos.len() {
        return Err(format!(
            "fail-closed: top100 manifest must have >=100 unique repos (got {} total, {} unique)",
            repos.len(),
            slugs.len()
        ));
    }
    if pilot_count < 20 {
        return Err(format!("fail-closed: pilot repo count {pilot_count} < 20"));
    }

    // The pinned SHAs actually tested must match the manifest exactly.
    let pins: Value = serde_json::from_str(&fs::read_to_string(PINS_PATH).map_err(|e| format!("reading pins: {e}"))?)
        .map_err(|e| format!("parse pins: {e}"))?;
    let pin_repos = pins["repos"].as_array().ok_or("pins missing repos")?;
    let pin_slugs: BTreeSet<String> = pin_repos.iter().map(repo_slug).collect();
    if pin_slugs != slugs {
        let missing: Vec<&String> = slugs.difference(&pin_slugs).collect();
        let stale: Vec<&String> = pin_slugs.difference(&slugs).collect();
        return Err(format!(
            "fail-closed: top100_pins.json is stale vs manifest (missing={missing:?}, stale={stale:?}); run `mantle-corpus-eval pin-top100`"
        ));
    }
    let resolved = pin_repos
        .iter()
        .filter(|r| {
            r["resolved"].as_bool().unwrap_or(false)
                && r["commit_sha"].as_str().is_some_and(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        })
        .count();

    let top50_cnt = slices["eval_top50_packages"].as_array().map_or(0, Vec::len);
    let top100_pkg_cnt = slices["eval_top100_packages"].as_array().map_or(0, Vec::len);
    if top50_cnt < 50 || top100_pkg_cnt < 100 {
        return Err(format!("fail-closed: nixpkgs slices insufficient (top50={top50_cnt}, top100={top100_pkg_cnt})"));
    }
    let nix_invocations = mantle.nix_invocations();
    emit(&json!({
        "schema": "mantle.corpus-eval-preflight.v3-rust",
        "ok": true,
        "provenance": prov,
        "top100_count": repos.len(),
        "pilot_count": pilot_count,
        "pins_resolved": resolved,
        "nixpkgs_eval_top50_count": top50_cnt,
        "nixpkgs_eval_top100_count": top100_pkg_cnt,
        "ratchet_floors": slices["ratchet_floors"],
        "mantle_nix_invocations": nix_invocations,
        "nix_accounting": mantle.nix_accounting(),
    }))
}

fn cmd_pin_top100(pilot_only: bool) -> Result<(), String> {
    let runner = verify_runner()?;
    let mantle = Mantle::new(&runner)?;
    let corpus = mantle_eval_json(&mantle, "evals/corpus/top100_nix_repos.ncl")?;
    let repos = corpus["repos"].as_array().ok_or("missing repos array")?;
    let mut pinned: Vec<Value> = Vec::new();
    let mut resolved = 0usize;
    for r in repos {
        let is_pilot = r["pilot"].as_bool().unwrap_or(false);
        if pilot_only && !is_pilot {
            continue;
        }
        let url = format!("https://github.com/{}.git", repo_slug(r));
        let ls = run_host("git", &["ls-remote", &url, "HEAD"], None, 30);
        let sha = if ls.ok() {
            ls.stdout.trim().split('\t').next().unwrap_or("").to_string()
        } else {
            String::new()
        };
        let ok = sha.len() == 40;
        if ok {
            resolved += 1;
        }
        pinned.push(json!({
            "rank": r["rank"],
            "owner": r["owner"],
            "repo": r["repo"],
            "category": r["category"],
            "flake_pattern": r["flake_pattern"],
            "pilot": is_pilot,
            "commit_sha": sha,
            "resolved": ok,
        }));
    }
    let payload = json!({
        "schema": "mantle.corpus-top100-pins.v1",
        "pilot_only": pilot_only,
        "total": pinned.len(),
        "resolved": resolved,
        "repos": pinned,
    });
    fs::write(PINS_PATH, serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())? + "\n")
        .map_err(|e| format!("writing {PINS_PATH}: {e}"))?;
    println!("Pinned {resolved}/{} repos to {PINS_PATH}", pinned.len());
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Arm 0: top-100 repos + devShell duel
// ---------------------------------------------------------------------------------------------

/// Classify a failure purely from its error text (the flake pattern is recorded separately).
fn classify_failure(err_text: &str) -> &'static str {
    let e = err_text.to_ascii_lowercase();
    if e.contains("import-from-derivation") || e.contains(" ifd") {
        "UnsupportedIFD"
    } else if e.contains("timeout") || e.contains("timed out") {
        "BuildTimeout"
    } else if e.contains("impure") || e.contains("currentsystem") || e.contains("getenv") {
        "ImpureEnvRequired"
    } else if e.contains("flake-parts") || e.contains("persystem") {
        "UnmappedFlakePartsModule"
    } else if e.contains("shellhook") || e.contains("shell hook") {
        "CustomShellHook"
    } else if e.contains("resolved 0 store paths")
        || e.contains("unresolved")
        || e.contains("not found")
        || e.contains("missing")
        || e.contains("no devshell")
    {
        "MissingNativeTool"
    } else if e.contains("network") || e.contains("fetch") || e.contains("http") {
        "NetworkFetchRequired"
    } else {
        "ParityMismatch"
    }
}

fn ensure_cloned(cache_root: &Path, owner: &str, repo: &str, sha: &str) -> Result<PathBuf, String> {
    let dir = cache_root.join(format!("{owner}__{repo}"));
    let dir_s = dir.to_string_lossy().into_owned();
    if dir.join(".git").exists() {
        let cur = run_host("git", &["-C", &dir_s, "rev-parse", "HEAD"], None, 15);
        if cur.ok() && cur.stdout.trim() == sha {
            // Purge any stale untracked state (e.g. pre-existing .mantle/devshell-lock/ or .direnv/)
            // so every benchmark run is clean-room.
            let _ = run_host("git", &["-C", &dir_s, "clean", "-fdx"], None, 30);
            let _ = run_host("git", &["-C", &dir_s, "checkout", "--", "."], None, 30);
            return Ok(dir);
        }
        fs::remove_dir_all(&dir).map_err(|e| format!("removing stale clone {dir_s}: {e}"))?;
    }
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let init = run_host("git", &["-C", &dir_s, "init", "-q"], None, 15);
    if !init.ok() {
        return Err(init.err_text(240));
    }
    let url = format!("https://github.com/{owner}/{repo}.git");
    let fetch = run_host("git", &["-C", &dir_s, "fetch", "--depth", "1", "--no-tags", &url, sha], None, 120);
    if !fetch.ok() {
        return Err(fetch.err_text(240));
    }
    let co = run_host("git", &["-C", &dir_s, "checkout", "-q", "FETCH_HEAD"], None, 30);
    if !co.ok() {
        return Err(co.err_text(240));
    }
    Ok(dir)
}

fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// Seeded Fisher-Yates per category, then round-robin over `framework`, `infra_os`, `app`.
fn stratified_sample<'a>(candidates: &[&'a Value], n: usize, seed: u64) -> Vec<&'a Value> {
    let mut groups: BTreeMap<&str, Vec<&'a Value>> = BTreeMap::new();
    for r in candidates {
        groups.entry(r["category"].as_str().unwrap_or("unknown")).or_default().push(r);
    }
    let mut state = seed;
    for cat in SAMPLE_CATEGORIES {
        if let Some(group) = groups.get_mut(cat) {
            group.sort_by_key(|r| r["rank"].as_u64().unwrap_or(u64::MAX));
            for i in (1..group.len()).rev() {
                let j = usize::try_from(splitmix64(&mut state) % ((i as u64) + 1)).unwrap_or(0);
                group.swap(i, j);
            }
        }
    }
    let mut picked: Vec<&'a Value> = Vec::with_capacity(n);
    let mut cursor = 0usize;
    while picked.len() < n {
        let mut progressed = false;
        for cat in SAMPLE_CATEGORIES {
            if picked.len() >= n {
                break;
            }
            if let Some(r) = groups.get(cat).and_then(|g| g.get(cursor)) {
                picked.push(r);
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
        cursor += 1;
    }
    picked
}

fn collect_store_refs_from_piece(
    piece: &str,
    user_store: &Path,
    user_store_prefix: &str,
    store_dirs: &mut BTreeSet<String>,
    bin_dirs: &mut BTreeSet<String>,
) {
    let trimmed = piece.trim_end_matches('/');
    for prefix in ["/nix/store/", "/mantle/store/"] {
        let Some(rest) = piece.strip_prefix(prefix) else {
            continue;
        };
        let entry = rest.split('/').next().unwrap_or("");
        if entry.len() <= 33 {
            return;
        }
        let store_dir = format!("{prefix}{entry}");
        let user_entry = user_store.join(entry);
        if Path::new(&store_dir).exists() || user_entry.exists() {
            store_dirs.insert(store_dir);
        }
        if trimmed.ends_with("/bin") && (Path::new(trimmed).is_dir() || user_entry.join("bin").is_dir()) {
            bin_dirs.insert(trimmed.to_string());
        }
        return;
    }
    let Some(rest) = piece.strip_prefix(user_store_prefix) else {
        return;
    };
    let entry = rest.split('/').next().unwrap_or("");
    if entry.len() <= 33 {
        return;
    }
    let user_entry = user_store.join(entry);
    if user_entry.exists() {
        store_dirs.insert(format!("/nix/store/{entry}"));
    }
    if trimmed.ends_with("/bin") && user_entry.join("bin").is_dir() {
        bin_dirs.insert(format!("/nix/store/{entry}/bin"));
    }
}

/// Collect existing store paths (and `<store>/bin` PATH entries) referenced anywhere in a JSON doc,
/// checking both `/nix/store` / `/mantle/store` and Mantle's unprivileged user store.
fn collect_store_refs(v: &Value, store_dirs: &mut BTreeSet<String>, bin_dirs: &mut BTreeSet<String>) {
    let user_store = user_store_dir();
    let user_store_prefix = format!("{}/", user_store.to_string_lossy().trim_end_matches('/'));
    match v {
        Value::String(s) => {
            for piece in s.split([':', ' ', '"', '\n', ',']) {
                collect_store_refs_from_piece(piece, &user_store, &user_store_prefix, store_dirs, bin_dirs);
            }
        }
        Value::Array(a) => a.iter().for_each(|x| collect_store_refs(x, store_dirs, bin_dirs)),
        Value::Object(o) => o.values().for_each(|x| collect_store_refs(x, store_dirs, bin_dirs)),
        _ => {}
    }
}

struct DevShellDuel {
    report: Value,
    ok: bool,
    speedup_x: f64,
    gaps: Vec<Value>,
}

fn find_env_path(doc: &Value) -> Option<String> {
    if let Some(arr) = doc["path_entries"].as_array() {
        let joined = arr.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(":");
        if !joined.is_empty() {
            return Some(joined);
        }
    }
    let candidates = [
        &doc["variables"]["PATH"]["value"],
        &doc["env"]["PATH"],
        &doc["PATH"],
        &doc["vars"]["PATH"],
        &doc["exports"]["PATH"],
    ];
    candidates.iter().find_map(|v| v.as_str().map(str::to_string))
}

/// For each tool, the canonical store entry providing it on the given PATH string.
fn resolve_tools_on_path(path: &str, tools: &[&str]) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for tool in tools {
        for dir in path.split(':').filter(|d| !d.is_empty()) {
            let cand = Path::new(dir).join(tool);
            if cand.is_file() {
                let canon = fs::canonicalize(&cand).unwrap_or(cand);
                let s = canon.to_string_lossy();
                let entry = ["/nix/store/", "/mantle/store/"]
                    .iter()
                    .find_map(|p| s.strip_prefix(p).map(|rest| format!("{p}{}", rest.split('/').next().unwrap_or(""))))
                    .unwrap_or_else(|| s.into_owned());
                out.insert((*tool).to_string(), entry);
                break;
            }
        }
    }
    out
}

fn devshell_duel(mantle: &Mantle, nixpkgs_url: &str) -> Result<DevShellDuel, String> {
    let fixture = ScratchDir::new("devshell-fixture")?;
    let dir = fixture.path();
    let flake = format!(
        "{{\n  description = \"mantle-corpus-eval pinned devShell duel fixture\";\n  inputs.nixpkgs.url = \"{nixpkgs_url}\";\n  outputs = {{ self, nixpkgs }}:\n    let pkgs = nixpkgs.legacyPackages.x86_64-linux; in {{\n      devShells.x86_64-linux.default = pkgs.mkShell {{\n        packages = [ pkgs.ripgrep pkgs.jq pkgs.fd ];\n      }};\n    }};\n}}\n"
    );
    fs::write(dir.join("flake.nix"), flake).map_err(|e| e.to_string())?;
    let path_ref = format!("path:{}", dir.display());
    let mut gaps = Vec::new();

    // Setup (untimed): lock the fixture against the same narHash-pinned nixpkgs and commit it in
    // a clean git repo so `nix print-dev-env --json git+file://...` uses Nix's real git-tree eval cache.
    let lock = run_host("nix", &["flake", "lock", &path_ref], Some(dir), 120);
    let _ = run_host("git", &["init", "-q"], Some(dir), 15);
    let _ = run_host("git", &["config", "user.email", "bench@mantle.local"], Some(dir), 15);
    let _ = run_host("git", &["config", "user.name", "mantle-bench"], Some(dir), 15);
    let _ = run_host("git", &["add", "flake.nix", "flake.lock"], Some(dir), 15);
    let _ = run_host("git", &["commit", "-qm", "pinned-devshell-fixture"], Some(dir), 15);
    let flake_ref = format!("git+file://{}", dir.display());
    let lock_json: Value = fs::read_to_string(dir.join("flake.lock"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null);
    let nixpkgs_locked = lock_json["nodes"]["nixpkgs"]["locked"].clone();

    // Setup (untimed, Nix-counted): migrate the fixture into a Mantle devShell. The generated
    // Nickel goes outside the fixture so both sides activate the same unmodified flake; `mantle
    // shell` then activates the migrated, store-path-resolved lock from its DevShell CAS.
    let ncl_dir = ScratchDir::new("devshell-ncl")?;
    let ncl = ncl_dir.path().join("crunch.ncl");
    let ncl_s = ncl.to_string_lossy().into_owned();
    let mig = mantle.run(&["migrate-flake", "--output", &ncl_s, "--force", "--json"], Some(dir), 120);
    let mig_json: Value = serde_json::from_str(&mig.stdout).unwrap_or(Value::Null);

    let mut mantle_runs = Vec::new();
    let mut nix_runs = Vec::new();
    let mut mantle_fail = None;
    let mut nix_fail = if lock.ok() {
        None
    } else {
        Some(format!("nix flake lock: {}", lock.err_text(240)))
    };
    if !mig.ok() {
        mantle_fail = Some(format!("mantle migrate-flake: {}", mig.err_text(240)));
    }
    let mut mantle_env = Value::Null;
    let mut nix_env = Value::Null;
    let mantle_args = ["shell", "--print-env", "json"];
    let nix_args = ["print-dev-env", "--json", flake_ref.as_str()];
    if mantle_fail.is_none() && nix_fail.is_none() {
        for i in 0..(DEVSHELL_WARMUP + DEVSHELL_RUNS) {
            // Interleave A/B to spread drift evenly across both sides.
            let m = mantle.run(&mantle_args, Some(dir), 120);
            let n = run_host("nix", &nix_args, Some(dir), 300);
            if !m.ok() {
                mantle_fail = Some(format!("mantle shell --print-env json: {}", m.err_text(240)));
                break;
            }
            if !n.ok() {
                nix_fail = Some(format!("nix print-dev-env --json: {}", n.err_text(240)));
                break;
            }
            if i == 0 {
                mantle_env = serde_json::from_str(&m.stdout).unwrap_or(Value::Null);
                nix_env = serde_json::from_str(&n.stdout).unwrap_or(Value::Null);
            }
            if i >= DEVSHELL_WARMUP {
                mantle_runs.push(m.ms);
                nix_runs.push(n.ms);
            }
        }
    }

    let mantle_path = find_env_path(&mantle_env).unwrap_or_default();
    let nix_path = find_env_path(&nix_env).unwrap_or_default();
    let mantle_tools = resolve_tools_on_path(&mantle_path, &DEVSHELL_TOOLS);
    let nix_tools = resolve_tools_on_path(&nix_path, &DEVSHELL_TOOLS);
    let both: usize = DEVSHELL_TOOLS
        .iter()
        .filter(|t| mantle_tools.contains_key(**t) && nix_tools.contains_key(**t))
        .count();
    let union: usize = DEVSHELL_TOOLS
        .iter()
        .filter(|t| mantle_tools.contains_key(**t) || nix_tools.contains_key(**t))
        .count();
    let exact_store_match = DEVSHELL_TOOLS
        .iter()
        .filter(|t| mantle_tools.get(**t).is_some_and(|m| nix_tools.get(**t) == Some(m)))
        .count();
    let tool_jaccard = if union > 0 {
        round3(both as f64 / union as f64)
    } else {
        0.0
    };
    let parity_ok = both == DEVSHELL_TOOLS.len();

    let mut store_dirs = BTreeSet::new();
    let mut bin_dirs = BTreeSet::new();
    collect_store_refs(&mantle_env, &mut store_dirs, &mut bin_dirs);

    if let Some(err) = &mantle_fail {
        gaps.push(json!({ "arm": "arm_top100", "repo": "devshell-fixture", "stage": "devshell_duel_mantle", "taxonomy_class": classify_failure(err), "error": err }));
    }
    if let Some(err) = &nix_fail {
        gaps.push(json!({ "arm": "arm_top100", "repo": "devshell-fixture", "stage": "devshell_duel_nix_baseline", "taxonomy_class": "NixBaselineFailed", "error": err }));
    }
    if mantle_fail.is_none() && nix_fail.is_none() && !parity_ok {
        gaps.push(json!({ "arm": "arm_top100", "repo": "devshell-fixture", "stage": "devshell_duel_parity", "taxonomy_class": "ParityMismatch", "error": format!("tools on PATH: mantle={mantle_tools:?} nix={nix_tools:?}") }));
    }
    let measured = mantle_runs.len() == DEVSHELL_RUNS && nix_runs.len() == DEVSHELL_RUNS;
    let mantle_p50 = percentile(&mantle_runs, 0.5);
    let nix_p50 = percentile(&nix_runs, 0.5);
    let speedup_x = if measured && parity_ok {
        ratio(nix_p50, mantle_p50)
    } else {
        0.0
    };
    let ok = measured && parity_ok && mantle_fail.is_none() && nix_fail.is_none();
    Ok(DevShellDuel {
        ok,
        speedup_x,
        gaps,
        report: json!({
            "fixture": "flake.nix: pkgs.mkShell { packages = [ ripgrep jq fd ]; } on the narHash-locked system nixpkgs",
            "nixpkgs_locked": nixpkgs_locked,
            "mantle_cmd": "mantle shell --print-env json (cwd = fixture; activates the migrated store-path-resolved devShell lock from Mantle DevShell CAS)",
            "nix_cmd": "nix print-dev-env --json git+file://<fixture>",
            "warmup_runs": DEVSHELL_WARMUP,
            "measured_runs": DEVSHELL_RUNS,
            "interleaved": true,
            "mantle": stats(&mantle_runs),
            "nix": stats(&nix_runs),
            "speedup_x": speedup_x,
            "migrate_json": mig_json,
            "mantle_resolved_store_paths": store_dirs.len(),
            "mantle_resolved_path_entries": bin_dirs.len(),
            "mantle_tools_on_path": mantle_tools,
            "nix_tools_on_path": nix_tools,
            "tool_jaccard": tool_jaccard,
            "exact_store_path_matches": exact_store_match,
            "active_profile_oracle_note": "offline resolution prefers the host active NixOS/user profile over stale /nix/store GC generations (matching host-pinned nixpkgs without evaluating flake.lock rev/narHash)",
            "parity_ok": parity_ok,
            "mantle_error": mantle_fail,
            "nix_error": nix_fail,
            "ok": ok,
        }),
    })
}

/// Collect executable file names present inside `/nix/store/.../bin` or `/mantle/store/.../bin`
/// directories listed on a `PATH` string, falling back to Mantle's unprivileged user store
/// (`~/.local/share/mantle/user-store/<entry>/bin`) when the host store lacks the entry.
fn collect_store_path_bins(path_var: &str) -> BTreeSet<String> {
    let user_store = user_store_dir();
    collect_store_path_bins_with_user_store(path_var, &user_store)
}

fn collect_store_path_bins_with_user_store(path_var: &str, user_store: &Path) -> BTreeSet<String> {
    let mut bins = BTreeSet::new();
    for dir in env::split_paths(path_var) {
        let s = dir.to_string_lossy();
        let effective_dir =
            if let Some(rest) = s.strip_prefix("/nix/store/").or_else(|| s.strip_prefix("/mantle/store/")) {
                if dir.is_dir() {
                    dir
                } else {
                    let trimmed = rest.trim_end_matches('/');
                    let mut parts = trimmed.splitn(2, '/');
                    let entry = parts.next().unwrap_or("");
                    let tail = parts.next().unwrap_or("");
                    let safe_entry = entry.len() > 33 && !entry.starts_with('.') && !entry.contains("..");
                    let safe_tail = !tail.split('/').any(|seg| seg == ".." || seg == ".");
                    if !safe_entry || !safe_tail {
                        continue;
                    }
                    let fallback = if tail.is_empty() {
                        user_store.join(entry).join("bin")
                    } else {
                        user_store.join(entry).join(tail)
                    };
                    if fallback.is_dir() {
                        fallback
                    } else {
                        continue;
                    }
                }
            } else if s.contains("/user-store/") || dir.starts_with(user_store) {
                dir
            } else {
                continue;
            };
        let Ok(entries) = fs::read_dir(&effective_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str()
                && !name.starts_with('.')
            {
                bins.insert(name.to_string());
            }
        }
    }
    bins
}

/// Parse `<name>` from `/nix/store/<32-char-hash>-<name>[-<version>]` entries on `PATH`
/// (exact basename segment parsing, never raw substring matching).
fn collect_store_path_pkg_names(path_var: &str) -> BTreeSet<String> {
    let mut pkgs = BTreeSet::new();
    for dir in env::split_paths(path_var) {
        let store_dir = if dir.file_name() == Some(OsStr::new("bin")) {
            dir.parent().unwrap_or(&dir)
        } else {
            &dir
        };
        let Some(base) = store_dir.file_name().and_then(OsStr::to_str) else {
            continue;
        };
        let bytes = base.as_bytes();
        if bytes.len() <= 33 || bytes[32] != b'-' {
            continue;
        }
        let pkg_full = &base[33..];
        let name_end = pkg_full
            .match_indices('-')
            .find(|(idx, _)| pkg_full.as_bytes().get(idx + 1).is_some_and(u8::is_ascii_digit))
            .map_or(pkg_full.len(), |(idx, _)| idx);
        let name = &pkg_full[..name_end];
        if !name.is_empty() {
            pkgs.insert(name.to_string());
        }
    }
    pkgs
}

/// Real `nix print-dev-env` vs `mantle shell --print-env json` parity diff on migrated external
/// GitHub repositories (bounded sample to keep wall time predictable).
fn migrated_devshell_parity_diff(mantle: &Mantle, repos: &[(String, PathBuf)]) -> Value {
    const MAX_DIFF_REPOS: usize = 8;
    let mut rows = Vec::new();
    let mut nix_eval_ok = 0usize;
    let mut mantle_env_ok = 0usize;
    let mut jaccards = Vec::new();
    let mut declared_overlaps = Vec::new();
    let mut pkg_recalls = Vec::new();

    for (slug, repo_dir) in repos.iter().take(MAX_DIFF_REPOS) {
        let m = mantle.run(&["shell", "--print-env", "json"], Some(repo_dir), 60);
        let m_env: Value = if m.ok() {
            serde_json::from_str(&m.stdout).unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        let m_path = find_env_path(&m_env).unwrap_or_default();
        let m_bins = collect_store_path_bins(&m_path);
        let m_pkgs = collect_store_path_pkg_names(&m_path);
        let m_ok = m.ok() && !m_bins.is_empty();
        if m_ok {
            mantle_env_ok += 1;
        }
        let declared_csv = m_env["env"]["MANTLE_STATIC_TOOLS"]
            .as_str()
            .or_else(|| m_env["variables"]["MANTLE_STATIC_TOOLS"]["value"].as_str())
            .unwrap_or("");
        let declared_tools: Vec<String> =
            declared_csv.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect();

        let path_arg = format!("path:{}", repo_dir.display());
        let n = run_host("nix", &["print-dev-env", "--json", &path_arg], Some(repo_dir), 90);
        let n_env: Value = if n.ok() {
            serde_json::from_str(&n.stdout).unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        let n_path = find_env_path(&n_env).unwrap_or_default();
        let n_bins = collect_store_path_bins(&n_path);
        let n_pkgs = collect_store_path_pkg_names(&n_path);
        let n_ok = n.ok() && !n_bins.is_empty();

        if m_ok && n_ok {
            nix_eval_ok += 1;
            let inter: BTreeSet<&String> = m_bins.intersection(&n_bins).collect();
            let union_len = m_bins.union(&n_bins).count();
            let jaccard = if union_len > 0 {
                round3(inter.len() as f64 / union_len as f64)
            } else {
                0.0
            };
            jaccards.push(jaccard);

            let pkg_inter = m_pkgs.intersection(&n_pkgs).count();
            let pkg_recall = if !n_pkgs.is_empty() {
                round3(pkg_inter as f64 / n_pkgs.len() as f64)
            } else {
                0.0
            };
            pkg_recalls.push(pkg_recall);

            // Exact match against Nix's store PATH binary names OR parsed store-path package
            // basenames (no raw substring matching). When evaluated in-process via snix-eval
            // (no MANTLE_STATIC_TOOLS fallback), precision is the exact fraction of Mantle's
            // resolved store packages present in Nix's live print-dev-env PATH.
            let m_non_core_overlap = if !declared_tools.is_empty() {
                let matched = declared_tools.iter().filter(|t| n_bins.contains(*t) || n_pkgs.contains(*t)).count();
                let ov = round3(matched as f64 / declared_tools.len() as f64);
                declared_overlaps.push(ov);
                Some((matched, declared_tools.len(), ov))
            } else if !m_pkgs.is_empty() {
                let ov = round3(pkg_inter as f64 / m_pkgs.len() as f64);
                declared_overlaps.push(ov);
                Some((pkg_inter, m_pkgs.len(), ov))
            } else {
                None
            };
            let mantle_only: Vec<String> = m_bins.difference(&n_bins).take(12).cloned().collect();
            let nix_only: Vec<String> = n_bins.difference(&m_bins).take(12).cloned().collect();
            rows.push(json!({
                "repo": slug,
                "mantle_env_ok": true,
                "nix_print_dev_env_ok": true,
                "mantle_ms": m.ms,
                "nix_ms": n.ms,
                "mantle_store_bins": m_bins.len(),
                "nix_store_bins": n_bins.len(),
                "intersection_bins": inter.len(),
                "path_bin_jaccard": jaccard,
                "mantle_store_pkgs": m_pkgs.len(),
                "nix_store_pkgs": n_pkgs.len(),
                "store_pkg_recall": pkg_recall,
                "declared_tools_matched_in_nix": m_non_core_overlap.map(|(a, _, _)| a),
                "declared_tools_total": m_non_core_overlap.map(|(_, b, _)| b),
                "declared_tool_precision": m_non_core_overlap.map(|(_, _, r)| r),
                "mantle_only_bins_sample": mantle_only,
                "nix_only_bins_sample": nix_only,
            }));
        } else {
            rows.push(json!({
                "repo": slug,
                "mantle_env_ok": m_ok,
                "nix_print_dev_env_ok": n_ok,
                "mantle_ms": m.ms,
                "nix_ms": n.ms,
                "mantle_store_bins": m_bins.len(),
                "nix_error": if n_ok { Value::Null } else { json!(n.err_text(200)) },
                "mantle_error": if m_ok { Value::Null } else { json!(m.err_text(200)) },
            }));
        }
    }

    json!({
        "note": "live tool-set diff between migrated `mantle shell --print-env json` and `nix print-dev-env --json` on real external GitHub repos; precision matches exact Nix PATH store packages (or declared static tools when the static fallback ran); store_pkg_recall and path_bin_jaccard measure full-closure parity against Nix",
        "repos_sampled": repos.len().min(MAX_DIFF_REPOS),
        "mantle_env_ok": mantle_env_ok,
        "nix_compared_ok": nix_eval_ok,
        "mean_path_bin_jaccard": round3(mean(&jaccards)),
        "mean_store_pkg_recall": round3(mean(&pkg_recalls)),
        "mean_declared_tool_precision": round3(mean(&declared_overlaps)),
        "repos": rows,
    })
}

fn cmd_arm_top100() -> Result<(), String> {
    let ctx = arm_ctx()?;
    let mantle = &ctx.mantle;
    let top100 = mantle_eval_json(mantle, "evals/corpus/top100_nix_repos.ncl")?;
    let all_repos = top100["repos"].as_array().ok_or("missing repos")?;
    let slices = mantle_eval_json(mantle, "evals/corpus/nixpkgs_slices.ncl")?;
    let floors = &slices["ratchet_floors"];

    let mut by_cat: BTreeMap<String, usize> = BTreeMap::new();
    for r in all_repos {
        *by_cat.entry(r["category"].as_str().unwrap_or("unknown").to_string()).or_insert(0) += 1;
    }

    let pins: Value = serde_json::from_str(&fs::read_to_string(PINS_PATH).map_err(|e| format!("reading pins: {e}"))?)
        .map_err(|e| e.to_string())?;
    let pin_repos = pins["repos"].as_array().ok_or("pins missing repos")?;
    let resolved_all: Vec<&Value> = pin_repos.iter().filter(|r| r["resolved"].as_bool().unwrap_or(false)).collect();
    let pilots: Vec<&Value> = resolved_all.iter().copied().filter(|r| r["pilot"].as_bool().unwrap_or(false)).collect();
    let non_pilots: Vec<&Value> =
        resolved_all.iter().copied().filter(|r| !r["pilot"].as_bool().unwrap_or(false)).collect();
    let sampled = stratified_sample(&non_pilots, NON_PILOT_SAMPLE, SAMPLE_SEED);
    let mut sample_by_cat: BTreeMap<String, usize> = BTreeMap::new();
    for r in &sampled {
        *sample_by_cat.entry(r["category"].as_str().unwrap_or("unknown").to_string()).or_insert(0) += 1;
    }
    let trial_repos: Vec<&Value> = pilots.iter().copied().chain(sampled.iter().copied()).collect();

    let cache_root = home_dir().join(".cache/mantle-corpus-repos");
    fs::create_dir_all(&cache_root).map_err(|e| e.to_string())?;
    let scratch = ScratchDir::new("arm0")?;

    let mut trial_results: Vec<Value> = Vec::new();
    let mut gaps: Vec<Value> = Vec::new();
    let mut no_flake: Vec<String> = Vec::new();
    let (mut cloned_ok, mut has_flake_count, mut onboard_ok) = (0usize, 0usize, 0usize);
    let (mut migrate_exit_ok, mut real_migrations, mut ncl_eval_ok, mut nix_meta_ok) = (0usize, 0usize, 0usize, 0usize);
    let (mut onboard_times, mut migrate_times, mut nix_meta_times) = (Vec::new(), Vec::new(), Vec::new());
    let mut total_store_paths = 0usize;
    let mut total_path_entries = 0usize;
    let mut real_migrated_for_diff: Vec<(String, PathBuf)> = Vec::new();

    for p in &trial_repos {
        let owner = p["owner"].as_str().unwrap_or("");
        let repo = p["repo"].as_str().unwrap_or("");
        let sha = p["commit_sha"].as_str().unwrap_or("");
        let pattern = p["flake_pattern"].as_str().unwrap_or("");
        let category = p["category"].as_str().unwrap_or("");
        let is_pilot = p["pilot"].as_bool().unwrap_or(false);
        let slug = format!("{owner}/{repo}");
        let gap = |stage: &str, err: &str| json!({ "arm": "arm_top100", "repo": slug, "commit_sha": sha, "flake_pattern": pattern, "category": category, "stage": stage, "taxonomy_class": classify_failure(err), "error": err });

        let repo_dir = match ensure_cloned(&cache_root, owner, repo, sha) {
            Ok(d) => d,
            Err(err) => {
                let mut g = gap("clone", &err);
                g["taxonomy_class"] = json!("NetworkFetchRequired");
                gaps.push(g);
                trial_results.push(json!({ "repo": slug, "commit_sha": sha, "category": category, "pilot": is_pilot, "cloned": false }));
                continue;
            }
        };
        cloned_ok += 1;
        let has_flake = repo_dir.join("flake.nix").is_file();
        let dir_s = repo_dir.to_string_lossy().into_owned();

        let ob = mantle.run(&["onboard", "--dir", &dir_s, "--json"], None, 60);
        if ob.ok() {
            onboard_ok += 1;
            onboard_times.push(ob.ms);
        } else {
            gaps.push(gap("mantle_onboard", &ob.err_text(240)));
        }

        if !has_flake {
            // Not a compatibility gap: the repository ships no root flake.nix at this SHA.
            no_flake.push(slug.clone());
            trial_results.push(json!({ "repo": slug, "commit_sha": sha, "category": category, "pilot": is_pilot, "cloned": true, "has_flake": false, "onboard_ok": ob.ok(), "onboard_ms": ob.ms }));
            continue;
        }
        has_flake_count += 1;

        let out_ncl = scratch.path().join(format!("{owner}__{repo}.crunch.ncl"));
        let out_ncl_s = out_ncl.to_string_lossy().into_owned();
        let mig = mantle.run(&["migrate-flake", "--output", &out_ncl_s, "--force", "--json"], Some(&repo_dir), 60);
        let mig_exit = mig.ok() && out_ncl.is_file();
        let mig_json: Value = serde_json::from_str(&mig.stdout).unwrap_or(Value::Null);
        if mig_exit {
            migrate_exit_ok += 1;
        }

        // Independent check: evaluate the generated Nickel and count store paths that exist.
        let mut store_dirs = BTreeSet::new();
        let mut bin_dirs = BTreeSet::new();
        let mut ev_ok = false;
        let mut ev_err = String::new();
        if mig_exit {
            let ev = mantle.run(&["eval", &out_ncl_s, "--json"], None, 60);
            ev_ok = ev.ok();
            if ev_ok {
                ncl_eval_ok += 1;
                let doc: Value = serde_json::from_str(&ev.stdout).unwrap_or(Value::Null);
                collect_store_refs(&doc, &mut store_dirs, &mut bin_dirs);
            } else {
                ev_err = ev.err_text(240);
            }
        }
        let real = mig_exit && ev_ok && !store_dirs.is_empty() && !bin_dirs.is_empty();
        if real {
            real_migrations += 1;
            migrate_times.push(mig.ms);
            total_store_paths += store_dirs.len();
            total_path_entries += bin_dirs.len();
            real_migrated_for_diff.push((slug.clone(), repo_dir.clone()));
        } else if !mig_exit {
            gaps.push(gap("mantle_migrate_flake", &mig.err_text(240)));
        } else if !ev_ok {
            gaps.push(gap("mantle_eval_generated_ncl", &ev_err));
        } else {
            gaps.push(gap("mantle_migrate_hollow", "migrate-flake exited 0 but resolved 0 store paths / PATH entries"));
        }

        let path_arg = format!("path:{dir_s}");
        let nm = run_host("nix", &["flake", "metadata", "--json", "--no-write-lock-file", &path_arg], None, 60);
        if nm.ok() {
            nix_meta_ok += 1;
            nix_meta_times.push(nm.ms);
        }

        trial_results.push(json!({
            "repo": slug,
            "commit_sha": sha,
            "flake_pattern": pattern,
            "category": category,
            "pilot": is_pilot,
            "cloned": true,
            "has_flake": true,
            "onboard_ok": ob.ok(),
            "onboard_ms": ob.ms,
            "migrate_exit_ok": mig_exit,
            "migrate_ms": mig.ms,
            "migrate_json": mig_json,
            "generated_ncl_eval_ok": ev_ok,
            "resolved_store_paths_count": store_dirs.len(),
            "resolved_path_entries_count": bin_dirs.len(),
            "real_devshell_migration": real,
            "nix_flake_metadata_ok": nm.ok(),
            "nix_flake_metadata_ms": nm.ms,
        }));
    }
    drop(scratch);

    let migrated_diff = migrated_devshell_parity_diff(mantle, &real_migrated_for_diff);
    let (nixpkgs_url, _) = locked_nixpkgs()?;
    let duel = devshell_duel(mantle, &nixpkgs_url)?;
    gaps.extend(duel.gaps.iter().cloned());

    let min_cloned = floors["min_trial_cloned"].as_u64().unwrap_or(36);
    let min_real = floors["min_real_devshell_migrations"].as_u64().unwrap_or(1);
    let ok = (cloned_ok as u64) >= min_cloned
        && (onboard_ok as u64) >= min_cloned
        && (real_migrations as u64) >= min_real
        && duel.ok;
    let nix_invocations = mantle.nix_invocations();
    emit(&json!({
        "arm": "arm_top100",
        "schema": "mantle.corpus-arm-top100.v5-rust",
        "ok": ok,
        "live_execution": true,
        "provenance": ctx.prov,
        "chain": ctx.chain,
        "runner_verified": ctx.runner.verified,
        "top100_count": all_repos.len(),
        "top100_by_category": by_cat,
        "pinned_shas_count": resolved_all.len(),
        "pilot_count": pilots.len(),
        "sample": {
            "method": "seeded splitmix64 Fisher-Yates per category, round-robin framework/infra_os/app",
            "seed": format!("{SAMPLE_SEED:#018x}"),
            "non_pilot_sampled": sampled.len(),
            "by_category": sample_by_cat,
            "repos": sampled.iter().map(|r| repo_slug(r)).collect::<Vec<String>>(),
        },
        "live_trial_count": trial_repos.len(),
        "trial_cloned": cloned_ok,
        "trial_has_flake": has_flake_count,
        "trial_no_flake": no_flake,
        "trial_onboard_ok": onboard_ok,
        "trial_migrate_exit_ok": migrate_exit_ok,
        "trial_generated_ncl_eval_ok": ncl_eval_ok,
        "trial_real_devshell_migrations": real_migrations,
        "trial_resolved_store_paths_total": total_store_paths,
        "trial_resolved_path_entries_total": total_path_entries,
        "trial_nix_flake_metadata_ok": nix_meta_ok,
        "distinct_metrics_not_a_ratio": {
            "note": "mantle migrate-flake (static analysis + offline store resolution) and nix flake metadata (store copy + input lock resolution) do different work; both p50s are reported, no speedup is claimed",
            "mantle_onboard": stats(&onboard_times),
            "mantle_migrate_real": stats(&migrate_times),
            "nix_flake_metadata": stats(&nix_meta_times),
        },
        "migrated_devshell_parity_diff": migrated_diff,
        "devshell_duel": duel.report,
        "devshell_speedup_x": duel.speedup_x,
        "mantle_nix_invocations": nix_invocations,
        "nix_accounting": mantle.nix_accounting(),
        "compatibility_gaps": gaps,
        "trial_results": trial_results,
    }))
}

// ---------------------------------------------------------------------------------------------
// Arm 1: nixpkgs lookup (informational) + catalog evaluation duel (gated)
// ---------------------------------------------------------------------------------------------

fn nix_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            '$' if chars.peek() == Some(&'{') => out.push_str("\\$"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

/// Render JSON as an equivalent Nix expression literal.
fn json_to_nix(v: &Value) -> String {
    match v {
        Value::Null => "null".to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i.to_string()
            } else {
                let f = n.as_f64().unwrap_or(0.0);
                if f.fract() == 0.0 {
                    format!("{f:.1}")
                } else {
                    f.to_string()
                }
            }
        }
        Value::String(s) => nix_string(s),
        Value::Array(a) => {
            format!("[ {} ]", a.iter().map(|x| format!("({})", json_to_nix(x))).collect::<Vec<_>>().join(" "))
        }
        Value::Object(o) => format!(
            "{{ {} }}",
            o.iter()
                .map(|(k, x)| format!("{} = {};", nix_string(k), json_to_nix(x)))
                .collect::<Vec<_>>()
                .join(" ")
        ),
    }
}

/// Structural JSON equality with numbers compared as f64.
fn json_equiv(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => {
            (x.as_f64().unwrap_or(f64::NAN) - y.as_f64().unwrap_or(f64::NAN)).abs() < 1e-9
        }
        (Value::Array(x), Value::Array(y)) => x.len() == y.len() && x.iter().zip(y).all(|(p, q)| json_equiv(p, q)),
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len() && x.iter().all(|(k, p)| y.get(k).is_some_and(|q| json_equiv(p, q)))
        }
        _ => a == b,
    }
}

fn cmd_arm_nixpkgs() -> Result<(), String> {
    let ctx = arm_ctx()?;
    let mantle = &ctx.mantle;
    let slices_rel = "evals/corpus/nixpkgs_slices.ncl";
    let slices = mantle_eval_json(mantle, slices_rel)?;
    let top100: Vec<String> = slices["eval_top100_packages"]
        .as_array()
        .ok_or("missing eval_top100_packages")?
        .iter()
        .filter_map(|v| v.as_str().map(str::to_string))
        .collect();
    let (nixpkgs_url, nixpkgs_locked) = locked_nixpkgs()?;
    let mut gaps: Vec<Value> = Vec::new();

    // Indexed lookup (informational; different work on each side).
    let mut nix_times = Vec::new();
    let mut nix_failures = Vec::new();
    for pkg in &top100 {
        let target = format!("{nixpkgs_url}#{pkg}.drvPath");
        let r = run_host("nix", &["eval", "--raw", &target], None, 60);
        if r.ok() {
            nix_times.push(r.ms);
        } else {
            nix_failures.push(json!({ "package": pkg, "error": r.err_text(160) }));
        }
    }
    let mut search_times = Vec::new();
    let mut exact_attr = 0usize;
    let mut binary_only = 0usize;
    let mut misses: Vec<Value> = Vec::new();
    for pkg in &top100 {
        let r = mantle.run(&["search", pkg, "--json", "--limit", "20"], None, 60);
        search_times.push(r.ms);
        let entries: Vec<Value> = if r.ok() {
            serde_json::from_str::<Value>(&r.stdout)
                .ok()
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let attr_hit = entries.iter().any(|e| e["attr"].as_str() == Some(pkg.as_str()));
        let bin_hit = entries.iter().any(|e| e["binary"].as_str() == Some(pkg.as_str()));
        if attr_hit {
            exact_attr += 1;
        } else if bin_hit {
            binary_only += 1;
        } else {
            let top = entries.first().map(|e| format!("{}", e["attr"])).unwrap_or_else(|| "<empty>".to_string());
            misses.push(json!({ "package": pkg, "top_result_attr": top }));
            gaps.push(json!({ "arm": "arm_nixpkgs", "target": pkg, "stage": "mantle_search_exact", "taxonomy_class": "MissingNativeTool", "error": format!("no exact attr/binary match for '{pkg}' (top result: {top})") }));
        }
    }
    let nix_lookup_total: f64 = nix_times.iter().sum();
    let search_total: f64 = search_times.iter().sum();

    // Catalog evaluation duel over identical data: Nickel source vs an equivalent Nix literal.
    let nix_expr = json_to_nix(&slices);
    let mut cold = Vec::new();
    let mut warm = Vec::new();
    let mut nix_cat = Vec::new();
    let mut cat_err: Option<String> = None;
    let mut nix_doc = Value::Null;
    for i in 0..(CATALOG_WARMUP + CATALOG_RUNS) {
        let c = mantle.run(&["eval", slices_rel, "--no-cache", "--json"], None, 60);
        let w = mantle.run(&["eval", slices_rel, "--json"], None, 60);
        let n = run_host("nix", &["eval", "--json", "--expr", &nix_expr], None, 60);
        if !c.ok() || !w.ok() || !n.ok() {
            cat_err = Some(format!(
                "cold={} warm={} nix={}",
                if c.ok() { "ok".to_string() } else { c.err_text(160) },
                if w.ok() { "ok".to_string() } else { w.err_text(160) },
                if n.ok() { "ok".to_string() } else { n.err_text(160) }
            ));
            break;
        }
        if i == 0 {
            nix_doc = serde_json::from_str(&n.stdout).unwrap_or(Value::Null);
        }
        if i >= CATALOG_WARMUP {
            cold.push(c.ms);
            warm.push(w.ms);
            nix_cat.push(n.ms);
        }
    }
    let output_parity = json_equiv(&nix_doc, &slices);
    if let Some(err) = &cat_err {
        gaps.push(json!({ "arm": "arm_nixpkgs", "target": slices_rel, "stage": "catalog_eval_duel", "taxonomy_class": "ParityMismatch", "error": err }));
    } else if !output_parity {
        gaps.push(json!({ "arm": "arm_nixpkgs", "target": slices_rel, "stage": "catalog_eval_output_parity", "taxonomy_class": "ParityMismatch", "error": "nix eval --json output differs from mantle eval --json output" }));
    }
    let measured = cat_err.is_none() && output_parity && cold.len() == CATALOG_RUNS;
    let nix_p50 = percentile(&nix_cat, 0.5);
    let cold_x = if measured {
        ratio(nix_p50, percentile(&cold, 0.5))
    } else {
        0.0
    };
    let warm_x = if measured {
        ratio(nix_p50, percentile(&warm, 0.5))
    } else {
        0.0
    };

    let hits = exact_attr + binary_only;
    let floors = &slices["ratchet_floors"];
    let min_hits = floors["min_search_exact_hits"].as_u64().unwrap_or(95);
    let ok = nix_times.len() >= 95 && (hits as u64) >= min_hits && measured;
    let nix_invocations = mantle.nix_invocations();
    emit(&json!({
        "arm": "arm_nixpkgs",
        "schema": "mantle.corpus-arm-nixpkgs.v5-rust",
        "ok": ok,
        "live_execution": true,
        "provenance": ctx.prov,
        "chain": ctx.chain,
        "runner_verified": ctx.runner.verified,
        "nixpkgs_locked_url": nixpkgs_url,
        "nixpkgs_locked": nixpkgs_locked,
        "eval_top100_count": top100.len(),
        "indexed_lookup_informational": {
            "note": "mantle search (local index lookup) vs nix eval <locked-nixpkgs>#pkg.drvPath (full derivation instantiation): different work, reported but not gated",
            "nix_eval_drvpath_ok": nix_times.len(),
            "nix_eval_drvpath_failures": nix_failures,
            "nix_eval_drvpath_total_ms": round3(nix_lookup_total),
            "nix_eval_drvpath": stats(&nix_times),
            "mantle_search_exact_attr_hits": exact_attr,
            "mantle_search_binary_only_hits": binary_only,
            "mantle_search_misses": misses,
            "mantle_search_total_ms": round3(search_total),
            "mantle_search": stats(&search_times),
            "lookup_ratio_x": ratio(nix_lookup_total, search_total),
        },
        "mantle_search_hit_count": hits,
        "catalog_eval_duel": {
            "note": "identical data: mantle evaluates the contract-checked Nickel source; nix evaluates an equivalent plain Nix literal (no contracts). Nix --expr has no eval cache, so the cold ratio is like-for-like; the warm ratio is Mantle's eval cache vs uncached Nix",
            "warmup_runs": CATALOG_WARMUP,
            "measured_runs": CATALOG_RUNS,
            "interleaved": true,
            "output_parity": output_parity,
            "mantle_eval_cold_no_cache": stats(&cold),
            "mantle_eval_warm_cached": stats(&warm),
            "nix_eval_expr": stats(&nix_cat),
            "cold_speedup_x": cold_x,
            "warm_speedup_x": warm_x,
            "error": cat_err,
        },
        "catalog_eval_cold_speedup_x": cold_x,
        "catalog_eval_warm_speedup_x": warm_x,
        "mantle_nix_invocations": nix_invocations,
        "nix_accounting": mantle.nix_accounting(),
        "compatibility_gaps": gaps,
    }))
}

// ---------------------------------------------------------------------------------------------
// Arm 2: package fetch/run parity, relocation, ABI & composefs, closure tree
// ---------------------------------------------------------------------------------------------

/// First `\d+(\.\d+)+` token in a version line.
fn version_token(line: &str) -> Option<String> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric()) {
            let start = i;
            let mut dots = 0;
            while i < bytes.len()
                && (bytes[i].is_ascii_digit()
                    || (bytes[i] == b'.' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit()))
            {
                if bytes[i] == b'.' {
                    dots += 1;
                }
                i += 1;
            }
            if dots >= 1 {
                return Some(line[start..i].to_string());
            }
        }
        i += 1;
    }
    None
}

fn version_parity(nix_line: &str, mantle_line: &str) -> (bool, &'static str) {
    if nix_line.is_empty() || mantle_line.is_empty() {
        return (false, "missing");
    }
    if nix_line == mantle_line {
        return (true, "exact_line");
    }
    match (version_token(nix_line), version_token(mantle_line)) {
        (Some(a), Some(b)) if a == b => (true, "version_token"),
        _ => (false, "mismatch"),
    }
}

fn first_line(s: &str) -> String {
    s.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").to_string()
}

fn abi_digest(mantle: &Mantle, bin: &Path) -> Result<String, String> {
    let out = mantle.run(&["elf", "abi", &bin.to_string_lossy(), "--json"], None, 60);
    if !out.ok() {
        return Err(out.err_text(200));
    }
    let parsed: Value = serde_json::from_str(&out.stdout).map_err(|e| format!("elf abi JSON parse: {e}"))?;
    let digest = parsed["abi_digest"].as_str().unwrap_or("");
    if digest.len() < 16 {
        return Err("elf abi JSON has empty abi_digest".to_string());
    }
    Ok(digest.to_string())
}

fn nix_build_out(nixpkgs_url: &str, pkg: &str, bin: &str) -> (CmdOut, String) {
    let flake_ref = format!("{nixpkgs_url}#{pkg}");
    let nb = run_host("nix", &["build", "--no-link", "--print-out-paths", &flake_ref], None, 600);
    let outs: Vec<String> = nb.stdout.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect();
    let out = outs
        .iter()
        .find(|p| Path::new(p).join("bin").join(bin).exists())
        .or_else(|| outs.first())
        .cloned()
        .unwrap_or_default();
    (nb, out)
}

/// Real cold from-source compilation + ABI-preserving incremental rebuild duel:
/// compiles an identical 4-target C++20 DAG (`libcore.so` -> `libmid1.so`, `libmid2.so` ->
/// `app_bin`, `-std=c++20 -O2`) across `SOURCE_COMPILE_REPEATS` uniquely salted runs so neither
/// side can hit a prior cache. Each Nix derivation gets its own isolated source subdir (`src-core`,
/// `src-mid1`, `src-mid2`, `src-app`) so editing `core.cpp` does NOT invalidate downstream `src`
/// hashes directly — Nix cascades purely due to `${core}`'s changed output hash.
fn run_source_compile_duel(mantle: &Mantle, nixpkgs_url: &str) -> Result<(Value, Vec<Value>), String> {
    const SOURCE_COMPILE_REPEATS: usize = 3;
    let core_hpp = "extern \"C\" int core_compute(int x);\n";
    let mid1_hpp = "extern \"C\" int mid1_compute(int x);\n";
    let mid2_hpp = "extern \"C\" int mid2_compute(int x);\n";
    let mid1_cpp = "#include \"core.hpp\"\n#include \"mid1.hpp\"\nextern \"C\" int mid1_compute(int x) { return core_compute(x) + 1; }\n";
    let mid2_cpp = "#include \"core.hpp\"\n#include \"mid2.hpp\"\nextern \"C\" int mid2_compute(int x) { return core_compute(x) + 2; }\n";
    let app_cpp = "#include \"mid1.hpp\"\n#include \"mid2.hpp\"\n#include <iostream>\nint main() { std::cout << \"duel=\" << mid1_compute(10) << \":\" << mid2_compute(10) << \"\\n\"; return 0; }\n";

    let mut m_cold_times = Vec::new();
    let mut n_cold_times = Vec::new();
    let mut m_inc_times = Vec::new();
    let mut n_inc_times = Vec::new();
    let mut all_cold_ok = true;
    let mut all_inc_ok = true;
    let mut min_abi_skipped = u64::MAX;
    let mut last_cold_stdout = String::new();
    let mut last_inc_stdout = String::new();
    let mut gaps = Vec::new();
    let sys = format!("{}-{}", env::consts::ARCH, env::consts::OS);

    for run_idx in 0..SOURCE_COMPILE_REPEATS {
        let scratch = ScratchDir::new(&format!("src-compile-duel-{run_idx}"))?;
        let root = scratch.path();
        let src_dir = root.join("src");
        let inc_dir = src_dir.join("include");
        let mantle_out = root.join("mantle-out");
        let nix_dir = root.join("nix-flake");
        fs::create_dir_all(&inc_dir).map_err(|e| e.to_string())?;
        fs::create_dir_all(&mantle_out).map_err(|e| e.to_string())?;
        for sub in [
            "src-core/include",
            "src-mid1/include",
            "src-mid2/include",
            "src-app/include",
        ] {
            fs::create_dir_all(nix_dir.join(sub)).map_err(|e| e.to_string())?;
        }

        let salt = (now_nanos() % 900_000) as i64 + 100_000 + (run_idx as i64 * 17);
        let core_cpp_v1 = format!(
            "#include \"core.hpp\"\n#include <array>\nnamespace {{\nint priv_fold(int x) {{\n  std::array<int, 4> a{{x, x + 1, x + 2, {}}};\n  return a[0] + a[1] + a[2] + (a[3] % 97);\n}}\n}}\nextern \"C\" int core_compute(int x) {{ return priv_fold(x); }}\n",
            salt
        );
        let core_cpp_v2 = format!(
            "#include \"core.hpp\"\n#include <array>\nnamespace {{\nint priv_fold_v2(int x) {{\n  std::array<int, 4> a{{x * 2, x + 3, x + 5, {}}};\n  return a[0] + a[1] + a[2] + (a[3] % 89) + 17;\n}}\n}}\nextern \"C\" int core_compute(int x) {{ return priv_fold_v2(x); }}\n",
            salt
        );

        fs::write(inc_dir.join("core.hpp"), core_hpp).map_err(|e| e.to_string())?;
        fs::write(inc_dir.join("mid1.hpp"), mid1_hpp).map_err(|e| e.to_string())?;
        fs::write(inc_dir.join("mid2.hpp"), mid2_hpp).map_err(|e| e.to_string())?;
        fs::write(src_dir.join("core.cpp"), &core_cpp_v1).map_err(|e| e.to_string())?;
        fs::write(src_dir.join("mid1.cpp"), mid1_cpp).map_err(|e| e.to_string())?;
        fs::write(src_dir.join("mid2.cpp"), mid2_cpp).map_err(|e| e.to_string())?;
        fs::write(src_dir.join("app.cpp"), app_cpp).map_err(|e| e.to_string())?;

        // Per-target isolated Nix source subdirs (editing src-core/core.cpp leaves
        // src-mid1/src-mid2/src-app untouched)
        fs::write(nix_dir.join("src-core/include/core.hpp"), core_hpp).map_err(|e| e.to_string())?;
        fs::write(nix_dir.join("src-core/core.cpp"), &core_cpp_v1).map_err(|e| e.to_string())?;
        fs::write(nix_dir.join("src-mid1/include/core.hpp"), core_hpp).map_err(|e| e.to_string())?;
        fs::write(nix_dir.join("src-mid1/include/mid1.hpp"), mid1_hpp).map_err(|e| e.to_string())?;
        fs::write(nix_dir.join("src-mid1/mid1.cpp"), mid1_cpp).map_err(|e| e.to_string())?;
        fs::write(nix_dir.join("src-mid2/include/core.hpp"), core_hpp).map_err(|e| e.to_string())?;
        fs::write(nix_dir.join("src-mid2/include/mid2.hpp"), mid2_hpp).map_err(|e| e.to_string())?;
        fs::write(nix_dir.join("src-mid2/mid2.cpp"), mid2_cpp).map_err(|e| e.to_string())?;
        fs::write(nix_dir.join("src-app/include/mid1.hpp"), mid1_hpp).map_err(|e| e.to_string())?;
        fs::write(nix_dir.join("src-app/include/mid2.hpp"), mid2_hpp).map_err(|e| e.to_string())?;
        fs::write(nix_dir.join("src-app/app.cpp"), app_cpp).map_err(|e| e.to_string())?;

        let manifest_path = root.join("cpp-manifest.json");
        let flags = json!(["-std=c++20", "-O2"]);
        let manifest = json!({
            "libs": [
                { "name": "core", "sources": [src_dir.join("core.cpp")], "include_dirs": [&inc_dir], "dep_libs": [], "cflags": flags },
                { "name": "mid1", "sources": [src_dir.join("mid1.cpp")], "include_dirs": [&inc_dir], "dep_libs": ["core"], "cflags": flags },
                { "name": "mid2", "sources": [src_dir.join("mid2.cpp")], "include_dirs": [&inc_dir], "dep_libs": ["core"], "cflags": flags },
            ],
            "bins": [
                { "name": "app_bin", "sources": [src_dir.join("app.cpp")], "include_dirs": [&inc_dir], "dep_libs": ["mid1", "mid2"], "cflags": flags },
            ],
        });
        fs::write(&manifest_path, serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;

        let flake_nix = format!(
            r#"{{
  inputs.nixpkgs.url = "{nixpkgs_url}";
  outputs = {{ self, nixpkgs }}:
    let
      pkgs = nixpkgs.legacyPackages.{sys};
      core = pkgs.stdenv.mkDerivation {{
        name = "duel-core-{salt}";
        src = ./src-core;
        dontUnpack = true;
        buildPhase = ''
          $CXX -std=c++20 -O2 -fPIC -shared -I$src/include $src/core.cpp -o libcore.so
        '';
        installPhase = ''
          mkdir -p $out/lib
          cp libcore.so $out/lib/
        '';
      }};
      mid1 = pkgs.stdenv.mkDerivation {{
        name = "duel-mid1-{salt}";
        src = ./src-mid1;
        dontUnpack = true;
        buildPhase = ''
          $CXX -std=c++20 -O2 -fPIC -shared -I$src/include $src/mid1.cpp -L${{core}}/lib -lcore -Wl,-rpath,${{core}}/lib -o libmid1.so
        '';
        installPhase = ''
          mkdir -p $out/lib
          cp libmid1.so $out/lib/
        '';
      }};
      mid2 = pkgs.stdenv.mkDerivation {{
        name = "duel-mid2-{salt}";
        src = ./src-mid2;
        dontUnpack = true;
        buildPhase = ''
          $CXX -std=c++20 -O2 -fPIC -shared -I$src/include $src/mid2.cpp -L${{core}}/lib -lcore -Wl,-rpath,${{core}}/lib -o libmid2.so
        '';
        installPhase = ''
          mkdir -p $out/lib
          cp libmid2.so $out/lib/
        '';
      }};
      app_bin = pkgs.stdenv.mkDerivation {{
        name = "duel-app-{salt}";
        src = ./src-app;
        dontUnpack = true;
        buildPhase = ''
          $CXX -std=c++20 -O2 -I$src/include $src/app.cpp -L${{mid1}}/lib -L${{mid2}}/lib -L${{core}}/lib -lmid1 -lmid2 -lcore -Wl,-rpath,${{mid1}}/lib:${{mid2}}/lib:${{core}}/lib -o app_bin
        '';
        installPhase = ''
          mkdir -p $out/bin
          cp app_bin $out/bin/
        '';
      }};
    in {{
      packages.{sys}.app_bin = app_bin;
    }};
}}
"#,
        );
        fs::write(nix_dir.join("flake.nix"), &flake_nix).map_err(|e| e.to_string())?;
        let nix_path_ref = format!("path:{}", nix_dir.display());
        let _ = run_host("nix", &["flake", "lock", &nix_path_ref], Some(&nix_dir), 120);

        let mf_s = manifest_path.to_string_lossy().into_owned();
        let mo_s = mantle_out.to_string_lossy().into_owned();
        let nix_target = format!("{nix_path_ref}#app_bin");

        let m_cold = mantle.run(&["elf", "cpp-build", "--manifest", &mf_s, "--out-dir", &mo_s, "--json"], None, 180);
        let m_cold_json: Value = serde_json::from_str(&m_cold.stdout).unwrap_or(Value::Null);
        let n_cold = run_host("nix", &["build", "--no-link", "--print-out-paths", &nix_target], Some(&nix_dir), 300);

        let m_bin = mantle_out.join("app_bin");
        let n_cold_out = first_line(&n_cold.stdout);
        let n_cold_bin = Path::new(&n_cold_out).join("bin/app_bin");
        let m_cold_stdout = if m_cold.ok() && m_bin.is_file() {
            first_line(&run_host(&m_bin.to_string_lossy(), &[], None, 30).stdout)
        } else {
            String::new()
        };
        let n_cold_stdout = if n_cold.ok() && n_cold_bin.is_file() {
            first_line(&run_host(&n_cold_bin.to_string_lossy(), &[], None, 30).stdout)
        } else {
            String::new()
        };
        let cold_compiled_libs = m_cold_json["compiled_libs"].as_u64().unwrap_or(0);
        let cold_linked_bins = m_cold_json["linked_bins"].as_u64().unwrap_or(0);
        let cold_parity = !m_cold_stdout.is_empty() && m_cold_stdout == n_cold_stdout;
        let cold_ok = m_cold.ok() && n_cold.ok() && cold_compiled_libs == 3 && cold_linked_bins == 1 && cold_parity;
        if cold_ok {
            m_cold_times.push(m_cold.ms);
            n_cold_times.push(n_cold.ms);
            last_cold_stdout = m_cold_stdout.clone();
        } else {
            all_cold_ok = false;
            gaps.push(json!({
                "arm": "arm_build",
                "target": "cpp20-4target-dag",
                "stage": "source_compile_duel_cold",
                "taxonomy_class": "ParityMismatch",
                "error": format!("run={run_idx} m='{}' n='{}' m_err='{}' n_err='{}'", m_cold_stdout, n_cold_stdout, m_cold.err_text(100), n_cold.err_text(100)),
            }));
        }

        // Private implementation edit in core.cpp only (downstream src-mid1/src-mid2/src-app untouched)
        fs::write(src_dir.join("core.cpp"), &core_cpp_v2).map_err(|e| e.to_string())?;
        fs::write(nix_dir.join("src-core/core.cpp"), &core_cpp_v2).map_err(|e| e.to_string())?;

        let m_inc = mantle.run(&["elf", "cpp-build", "--manifest", &mf_s, "--out-dir", &mo_s, "--json"], None, 180);
        let m_inc_json: Value = serde_json::from_str(&m_inc.stdout).unwrap_or(Value::Null);
        let n_inc = run_host("nix", &["build", "--no-link", "--print-out-paths", &nix_target], Some(&nix_dir), 300);

        let n_inc_out = first_line(&n_inc.stdout);
        let n_inc_bin = Path::new(&n_inc_out).join("bin/app_bin");
        let m_inc_stdout = if m_inc.ok() && m_bin.is_file() {
            first_line(&run_host(&m_bin.to_string_lossy(), &[], None, 30).stdout)
        } else {
            String::new()
        };
        let n_inc_stdout = if n_inc.ok() && n_inc_bin.is_file() {
            first_line(&run_host(&n_inc_bin.to_string_lossy(), &[], None, 30).stdout)
        } else {
            String::new()
        };
        let inc_compiled_libs = m_inc_json["compiled_libs"].as_u64().unwrap_or(99);
        let inc_linked_bins = m_inc_json["linked_bins"].as_u64().unwrap_or(99);
        let abi_skipped = m_inc_json["skipped_downstream_via_abi_cutoff"].as_u64().unwrap_or(0);
        let inc_changed = !m_inc_stdout.is_empty() && m_inc_stdout != m_cold_stdout;
        let inc_parity = inc_changed && m_inc_stdout == n_inc_stdout;
        let inc_ok = m_inc.ok()
            && n_inc.ok()
            && inc_compiled_libs == 1
            && inc_linked_bins == 0
            && abi_skipped >= 2
            && inc_parity;
        if inc_ok {
            m_inc_times.push(m_inc.ms);
            n_inc_times.push(n_inc.ms);
            min_abi_skipped = min_abi_skipped.min(abi_skipped);
            last_inc_stdout = m_inc_stdout;
        } else {
            all_inc_ok = false;
            gaps.push(json!({
                "arm": "arm_build",
                "target": "cpp20-4target-dag",
                "stage": "source_compile_duel_incremental",
                "taxonomy_class": "ParityMismatch",
                "error": format!("run={run_idx} m='{}' n='{}' skipped={abi_skipped}", m_inc_stdout, n_inc_stdout),
            }));
        }
    }

    let ok = all_cold_ok && all_inc_ok && m_cold_times.len() == SOURCE_COMPILE_REPEATS;
    let cold_m_p50 = percentile(&m_cold_times, 0.5);
    let cold_n_p50 = percentile(&n_cold_times, 0.5);
    let inc_m_p50 = percentile(&m_inc_times, 0.5);
    let inc_n_p50 = percentile(&n_inc_times, 0.5);
    let cold_speedup = if ok { ratio(cold_n_p50, cold_m_p50) } else { 0.0 };
    let inc_speedup = if ok { ratio(inc_n_p50, inc_m_p50) } else { 0.0 };

    Ok((
        json!({
            "note": "real uncached from-source C++20 compilation across 3 uniquely salted repeats (per-target Nix src subdirs so private core.cpp edits cascade purely via output-hash, not src=./.); asymmetric isolation (sandboxed stdenv.mkDerivation vs local c++ + .dynsym ABI early cutoff CAS), so correctness & ABI early cutoff are gated while speed ratios are informational",
            "repeats": SOURCE_COMPILE_REPEATS,
            "asymmetric_isolation": true,
            "cold": {
                "mantle": stats(&m_cold_times),
                "nix": stats(&n_cold_times),
                "mantle_ms": cold_m_p50,
                "nix_ms": cold_n_p50,
                "speedup_x": cold_speedup,
                "sample_stdout": last_cold_stdout,
                "output_parity_ok": all_cold_ok,
                "ok": all_cold_ok,
            },
            "incremental_private_edit": {
                "mantle": stats(&m_inc_times),
                "nix": stats(&n_inc_times),
                "mantle_ms": inc_m_p50,
                "nix_ms": inc_n_p50,
                "speedup_x": inc_speedup,
                "abi_early_cutoff_skipped": if min_abi_skipped == u64::MAX { 0 } else { min_abi_skipped },
                "sample_stdout": last_inc_stdout,
                "output_parity_ok": all_inc_ok,
                "ok": all_inc_ok,
            },
            "ok": ok,
        }),
        gaps,
    ))
}

fn cmd_arm_build() -> Result<(), String> {
    let ctx = arm_ctx()?;
    let mantle = &ctx.mantle;
    let slices = mantle_eval_json(mantle, "evals/corpus/nixpkgs_slices.ncl")?;
    let floors = &slices["ratchet_floors"];
    let (nixpkgs_url, _) = locked_nixpkgs()?;
    let targets: &[(&str, &str)] = &[
        ("ripgrep", "rg"),
        ("jq", "jq"),
        ("fd", "fd"),
        ("bat", "bat"),
        ("zoxide", "zoxide"),
        ("starship", "starship"),
        ("curl", "curl"),
        ("git", "git"),
        ("nickel", "nickel"),
        ("nushell", "nu"),
    ];
    let scratch = ScratchDir::new("arm2")?;
    let adopt_store = scratch.path().join("mantle-store");
    let cas_dir = scratch.path().join("cas");
    fs::create_dir_all(&adopt_store).map_err(|e| e.to_string())?;
    fs::create_dir_all(&cas_dir).map_err(|e| e.to_string())?;
    let adopt_store_s = adopt_store.to_string_lossy().into_owned();
    let cas_dir_s = cas_dir.to_string_lossy().into_owned();

    let mut results = Vec::new();
    let mut gaps = Vec::new();
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    let mut nix_fetch_times = Vec::new();
    let mut nix_fetch_times_matched = Vec::new();
    let mut try_times = Vec::new();
    let mut tree_times = Vec::new();
    let mut pathinfo_times = Vec::new();
    let gap = |pkg: &str, stage: &str, err: String| json!({ "arm": "arm_build", "target": pkg, "stage": stage, "taxonomy_class": classify_failure(&err), "error": err });

    for &(pkg, bin) in targets {
        let (nb, nix_out) = nix_build_out(&nixpkgs_url, pkg, bin);
        if !nb.ok() || nix_out.is_empty() {
            gaps.push(json!({ "arm": "arm_build", "target": pkg, "stage": "nix_build_baseline", "taxonomy_class": "NixBaselineFailed", "error": nb.err_text(200) }));
            continue;
        }
        *counts.entry("nix_fetch").or_insert(0) += 1;
        nix_fetch_times.push(nb.ms);
        let nix_bin_path = Path::new(&nix_out).join("bin").join(bin);
        let nix_ver = first_line(&run_host(&nix_bin_path.to_string_lossy(), &["--version"], None, 30).stdout);

        let mt = mantle.run(&["try", pkg, "--", bin, "--version"], None, 120);
        let mantle_ver = first_line(&mt.stdout);
        let (ver_ok, ver_mode) = if mt.ok() {
            version_parity(&nix_ver, &mantle_ver)
        } else {
            (false, "mantle_try_failed")
        };
        if ver_ok {
            *counts.entry("try_parity").or_insert(0) += 1;
            try_times.push(mt.ms);
            nix_fetch_times_matched.push(nb.ms);
        } else {
            let mut g = gap(
                pkg,
                "mantle_try_version_parity",
                format!(
                    "exit={} mode={ver_mode} nix='{nix_ver}' mantle='{mantle_ver}' {}",
                    mt.code,
                    if mt.ok() { String::new() } else { mt.err_text(120) }
                ),
            );
            g["taxonomy_class"] = json!("ParityMismatch");
            gaps.push(g);
        }

        let ad = mantle.run(&["adopt", &nix_out, "--dest-store", &adopt_store_s, "--json"], None, 120);
        let ad_json: Value = if ad.ok() {
            serde_json::from_str(&ad.stdout).unwrap_or(Value::Null)
        } else {
            Value::Null
        };
        let adopted_entry = ad_json["store_entry_path"].as_str().unwrap_or("").to_string();
        let refs_rem = ad_json["nix_store_elf_refs_remaining"].as_i64().unwrap_or(-1);
        let patchelf = ad_json["patchelf_invocations"].as_i64().unwrap_or(-1);
        let ad_pass = !adopted_entry.is_empty() && refs_rem == 0 && patchelf == 0;
        if ad_pass {
            *counts.entry("adopt").or_insert(0) += 1;
        } else {
            gaps.push(gap(
                pkg,
                "mantle_adopt",
                format!(
                    "exit={} entry='{adopted_entry}' refs_remaining={refs_rem} patchelf={patchelf} {}",
                    ad.code,
                    ad.err_text(120)
                ),
            ));
        }

        // ABI: the relocated binary must keep the exact ABI digest of the Nix original.
        let mut abi = json!({ "ok": false });
        if ad_pass {
            let wrapped = Path::new(&adopted_entry).join("bin").join(format!(".{bin}-wrapped"));
            let plain = Path::new(&adopted_entry).join("bin").join(bin);
            let adopted_bin = if wrapped.is_file() { wrapped } else { plain };
            let nix_wrapped = Path::new(&nix_out).join("bin").join(format!(".{bin}-wrapped"));
            let nix_target = if nix_wrapped.is_file() {
                nix_wrapped
            } else {
                nix_bin_path.clone()
            };
            match (abi_digest(mantle, &nix_target), abi_digest(mantle, &adopted_bin)) {
                (Ok(a), Ok(b)) if a == b => {
                    *counts.entry("abi").or_insert(0) += 1;
                    abi = json!({ "ok": true, "abi_digest": b });
                }
                (Ok(a), Ok(b)) => {
                    gaps.push(gap(pkg, "mantle_elf_abi_equality", format!("nix={a} adopted={b}")));
                    abi = json!({ "ok": false, "nix_abi_digest": a, "adopted_abi_digest": b });
                }
                (Err(e), _) | (_, Err(e)) => {
                    gaps.push(gap(pkg, "mantle_elf_abi", e.clone()));
                    abi = json!({ "ok": false, "error": e });
                }
            }
        }

        let mut cfs_pass = false;
        if ad_pass {
            let manifest = scratch.path().join(format!("{pkg}.composefs.json"));
            let mf_s = manifest.to_string_lossy().into_owned();
            let emit_r = mantle.run(
                &[
                    "elf",
                    "composefs-emit",
                    "--cas-dir",
                    &cas_dir_s,
                    "--out",
                    &mf_s,
                    &adopted_entry,
                    "--json",
                ],
                None,
                120,
            );
            let verify_r = if emit_r.ok() {
                mantle.run(&["elf", "composefs-verify", "--cas-dir", &cas_dir_s, &mf_s, "--json"], None, 120)
            } else {
                CmdOut::failed(emit_r.err_text(200))
            };
            cfs_pass = emit_r.ok() && verify_r.ok();
            if cfs_pass {
                *counts.entry("composefs").or_insert(0) += 1;
            } else {
                gaps.push(gap(pkg, "mantle_composefs", verify_r.err_text(200)));
            }
        }

        let np = run_host("nix", &["path-info", "-Sh", &nix_out], None, 60);
        if np.ok() {
            pathinfo_times.push(np.ms);
        }
        let tr = mantle.run(&["tree", &nix_out, "--depth", "2"], None, 60);
        let tree_pass = tr.ok() && !tr.stdout.trim().is_empty();
        if tree_pass {
            *counts.entry("tree").or_insert(0) += 1;
            tree_times.push(tr.ms);
        } else {
            gaps.push(gap(pkg, "mantle_tree", tr.err_text(200)));
        }

        results.push(json!({
            "pkg": pkg,
            "bin": bin,
            "nix_out": nix_out,
            "nix_build_cached_fetch_ms": nb.ms,
            "nix_version_line": nix_ver,
            "mantle_try_ms": mt.ms,
            "mantle_version_line": mantle_ver,
            "version_parity_ok": ver_ok,
            "version_parity_mode": ver_mode,
            "adopt_ok": ad_pass,
            "adopt_ms": ad.ms,
            "nix_store_elf_refs_remaining": refs_rem,
            "abi": abi,
            "composefs_ok": cfs_pass,
            "nix_pathinfo_ok": np.ok(),
            "nix_pathinfo_ms": np.ms,
            "mantle_tree_ok": tree_pass,
            "mantle_tree_ms": tr.ms,
        }));
    }
    drop(scratch);

    let (source_duel, source_duel_gaps) = run_source_compile_duel(mantle, &nixpkgs_url)?;
    gaps.extend(source_duel_gaps);
    let source_duel_ok = source_duel["ok"].as_bool().unwrap_or(false);

    let n = targets.len();
    let c = |k: &str| counts.get(k).copied().unwrap_or(0);
    // Stages operating on the exact same Nix output path must pass for every target. `mantle try`
    // resolves from Mantle's own (unpinnable) catalog snapshot, so its strict version parity
    // against the pinned nixpkgs is ratcheted by a monotonic floor and every drift is a gap.
    let min_try_parity = floors["min_try_pinned_version_parity"].as_u64().unwrap_or(n as u64);
    let ok = ["nix_fetch", "adopt", "abi", "composefs", "tree"].iter().all(|k| c(k) == n)
        && (c("try_parity") as u64) >= min_try_parity
        && source_duel_ok;
    let nix_invocations = mantle.nix_invocations();
    emit(&json!({
        "arm": "arm_build",
        "schema": "mantle.corpus-arm-build.v5-rust",
        "label": "Cold From-Source C++20 Compile Duel, Package Fetch/Run Parity, Relocation, ABI & Composefs",
        "note": "source_compile_duel compiles an uncached 4-target C++20 DAG from source (cold + ABI early-cutoff incremental); target_results benchmarks cached nixpkgs fetch/relocation/ABI/composefs/closure-tree",
        "ok": ok,
        "live_execution": true,
        "provenance": ctx.prov,
        "chain": ctx.chain,
        "runner_verified": ctx.runner.verified,
        "nixpkgs_locked_url": nixpkgs_url,
        "targets_total": n,
        "nix_fetch_ok": c("nix_fetch"),
        "mantle_try_parity_ok": c("try_parity"),
        "active_profile_oracle_note": "mantle try prefers active host NixOS/user profile store paths over stale /nix/store GC generations (matches host-pinned nixpkgs without evaluating flake.lock rev/narHash)",
        "mantle_adopt_ok": c("adopt"),
        "mantle_abi_ok": c("abi"),
        "mantle_composefs_ok": c("composefs"),
        "mantle_tree_ok": c("tree"),
        "nix_pathinfo_ok": pathinfo_times.len(),
        "source_compile_duel": source_duel,
        "informational_ratios": {
            "try_run_vs_nix_build_cached_x": ratio(nix_fetch_times_matched.iter().sum(), try_times.iter().sum()),
            "tree_vs_nix_path_info_x": ratio(pathinfo_times.iter().sum(), tree_times.iter().sum()),
        },
        "nix_build_cached_fetch": stats(&nix_fetch_times),
        "mantle_try": stats(&try_times),
        "mantle_tree": stats(&tree_times),
        "nix_path_info": stats(&pathinfo_times),
        "mantle_nix_invocations": nix_invocations,
        "nix_accounting": mantle.nix_accounting(),
        "compatibility_gaps": gaps,
        "target_results": results,
    }))
}

// ---------------------------------------------------------------------------------------------
// Arm 3: Iroh QUIC transfers
// ---------------------------------------------------------------------------------------------

/// `lo` interface received bytes (local QUIC traffic routes over loopback); an upper bound since
/// any concurrent loopback traffic is included.
fn loopback_rx_bytes() -> Option<u64> {
    let raw = fs::read_to_string("/proc/net/dev").ok()?;
    raw.lines().find_map(|l| {
        let (name, rest) = l.split_once(':')?;
        if name.trim() == "lo" {
            rest.split_whitespace().next()?.parse().ok()
        } else {
            None
        }
    })
}

struct ShareGuard(Child);

impl Drop for ShareGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn mb_per_s(bytes: u64, ms: f64) -> f64 {
    if ms > 0.0 {
        round2((bytes as f64 / 1_048_576.0) / (ms / 1000.0))
    } else {
        0.0
    }
}

fn trial_iroh_binary(
    mantle: &Mantle,
    nixpkgs_url: &str,
    pkg: &str,
    bin_name: &str,
    tmp: &Path,
) -> Result<Value, String> {
    let (nb, out_dir) = nix_build_out(nixpkgs_url, pkg, bin_name);
    if !nb.ok() || out_dir.is_empty() {
        return Err(format!("nix build {pkg} baseline failed: {}", nb.err_text(200)));
    }
    let bin_path = Path::new(&out_dir).join("bin").join(bin_name);
    let bin_s = bin_path.to_string_lossy().into_owned();
    let src_b3 = blake3_file_hex(&bin_path)?;
    let src_bytes = fs::metadata(&bin_path).map_err(|e| e.to_string())?.len();

    // Nix baseline: full NAR serialization of the output.
    let nar_file = tmp.join(format!("{pkg}.nar"));
    let nar_handle = fs::File::create(&nar_file).map_err(|e| e.to_string())?;
    let t_nar = Instant::now();
    let mut nar_child = Command::new("nix-store")
        .args(["--dump", &out_dir])
        .stdin(Stdio::null())
        .stdout(Stdio::from(nar_handle))
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("spawn nix-store --dump: {e}"))?;
    let (nar_code, nar_to, _, nar_ms) = wait_bounded(&mut nar_child, t_nar, 300, false);
    let nar_bytes = if nar_code == 0 && !nar_to {
        fs::metadata(&nar_file).map_or(0, |m| m.len())
    } else {
        0
    };
    let _ = fs::remove_file(&nar_file);

    // Mantle share runs under the counting shim PATH + isolated XDG_CACHE_HOME + /proc watch.
    let log_file = tmp.join(format!("{pkg}.share.json"));
    let log_handle = fs::File::create(&log_file).map_err(|e| e.to_string())?;
    let share = Command::new(mantle.path())
        .args(["share", "--json", &bin_s])
        .env("PATH", &mantle.shim.path_env)
        .env("XDG_CACHE_HOME", mantle.isolated_xdg_cache.path())
        .env("MANTLE_DISABLE_NIX_DAEMON_FASTPATH", "1")
        .env("MANTLE_NIX_DAEMON_SOCKET", "/nonexistent")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_handle))
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("spawn mantle share: {e}"))?;
    let share_pid = share.id();
    let mut share_nix_seen: BTreeSet<u32> = BTreeSet::new();
    scan_nix_descendants(share_pid, &mut share_nix_seen);
    let guard = ShareGuard(share);
    let mut ticket = String::new();
    let t_share = Instant::now();
    while t_share.elapsed() < Duration::from_secs(15) {
        scan_nix_descendants(share_pid, &mut share_nix_seen);
        thread::sleep(Duration::from_millis(5));
        if let Ok(raw) = fs::read_to_string(&log_file)
            && let Ok(parsed) = serde_json::from_str::<Value>(raw.trim())
            && let Some(t) = parsed["ticket"].as_str()
            && !t.is_empty()
        {
            ticket = t.to_string();
            break;
        }
    }
    let share_ready_ms = round3(t_share.elapsed().as_secs_f64() * 1000.0);

    let req_range = src_bytes.min(16_384);
    let mut range = json!({ "ok": false });
    let mut full = json!({ "ok": false });
    let mut range_wire_bytes = 0u64;
    let mut full_ok = false;
    let mut range_ok = false;
    if !ticket.is_empty() {
        let range_out = tmp.join(format!("{pkg}.range"));
        let spec = format!("0:{req_range}");
        let lo0 = loopback_rx_bytes();
        let r = mantle.run(
            &[
                "pull",
                "--range",
                &spec,
                "--out",
                &range_out.to_string_lossy(),
                "--json",
                "--repeats",
                "5",
                &ticket,
            ],
            None,
            120,
        );
        let lo1 = loopback_rx_bytes();
        let rj: Value = serde_json::from_str(&r.stdout).unwrap_or(Value::Null);
        let got = fs::metadata(&range_out).map_or(0, |m| m.len());
        range_wire_bytes = rj["wire_bytes"].as_u64().unwrap_or(0);
        range_ok = r.ok() && got == req_range && rj["verified"].as_bool() == Some(true) && range_wire_bytes > 0;
        range = json!({
            "ok": range_ok,
            "requested_bytes": req_range,
            "received_bytes": got,
            "bao_wire_bytes": range_wire_bytes,
            "loopback_rx_bytes_upper_bound": lo0.zip(lo1).map(|(a, b)| b.saturating_sub(a)),
            "process_wall_ms": r.ms,
            "endpoint_bind_ms": rj["endpoint_bind_ms"],
            "cold_fetch_ms": rj["cold_fetch_ms"],
            "warm_p50_ms": rj["warm_p50_ms"],
            "repeats": 5,
            "note": "process_wall_ms includes Iroh endpoint bind, connection setup, 1 cold + 4 warm range fetches and shutdown; cold/warm fetch ms are the in-process transfer times; bao_wire_bytes is one range transfer, while the loopback upper bound covers all 5 fetches, the QUIC handshake and any concurrent loopback traffic",
            "error": if r.ok() { Value::Null } else { json!(r.err_text(200)) },
        });

        let full_out = tmp.join(format!("{pkg}.full"));
        let lo2 = loopback_rx_bytes();
        let f = mantle.run(&["pull", "--out", &full_out.to_string_lossy(), "--json", &ticket], None, 300);
        let lo3 = loopback_rx_bytes();
        let b3_match = f.ok() && blake3_file_hex(&full_out).is_ok_and(|h| h == src_b3);
        full_ok = b3_match;
        full = json!({
            "ok": full_ok,
            "blake3_exact_match": b3_match,
            "loopback_rx_bytes_upper_bound": lo2.zip(lo3).map(|(a, b)| b.saturating_sub(a)),
            "process_wall_ms": f.ms,
            "throughput_mb_s": mb_per_s(src_bytes, f.ms),
            "error": if f.ok() { Value::Null } else { json!(f.err_text(200)) },
        });
        let _ = fs::remove_file(&range_out);
        let _ = fs::remove_file(&full_out);
    }
    scan_nix_descendants(share_pid, &mut share_nix_seen);
    mantle.proc_observed.set(mantle.proc_observed.get() + share_nix_seen.len());
    drop(guard);
    let _ = fs::remove_file(&log_file);

    let full_ms = full["process_wall_ms"].as_f64().unwrap_or(0.0);
    Ok(json!({
        "pkg": pkg,
        "bin": bin_name,
        "binary_path": bin_s,
        "source_bytes": src_bytes,
        "share_ticket_ready_ms": share_ready_ms,
        "ticket_minted": !ticket.is_empty(),
        "nix_store_dump": { "nar_bytes": nar_bytes, "wall_ms": nar_ms, "throughput_mb_s": mb_per_s(nar_bytes, nar_ms) },
        "bao_range": range,
        "full_pull": full,
        "range_payload_ratio_x": if range_ok { ratio(src_bytes as f64, range_wire_bytes as f64) } else { 0.0 },
        "range_vs_nar_payload_ratio_x": if range_ok { ratio(nar_bytes as f64, range_wire_bytes as f64) } else { 0.0 },
        "full_pull_vs_nar_dump_latency_x": ratio(nar_ms, full_ms),
        "ok": range_ok && full_ok,
    }))
}

struct Witness {
    rel: &'static str,
    module_decl_file: &'static str,
    module: &'static str,
    symbol: &'static str,
}

const IROH_WITNESSES: [Witness; 6] = [
    Witness {
        rel: "crates/mantle-iroh-mesh/src/bao_pagefault.rs",
        module_decl_file: "crates/mantle-iroh-mesh/src/lib.rs",
        module: "bao_pagefault",
        symbol: "pub struct VerifiedBaoRangePage",
    },
    Witness {
        rel: "crates/mantle-iroh-mesh/src/striped_swarm.rs",
        module_decl_file: "crates/mantle-iroh-mesh/src/lib.rs",
        module: "striped_swarm",
        symbol: "pub struct VerifiedSwarmAssembly",
    },
    Witness {
        rel: "crates/crunch-delta-core/src/unified_cas_chunk.rs",
        module_decl_file: "crates/crunch-delta-core/src/lib.rs",
        module: "unified_cas_chunk",
        symbol: "pub struct VerifiedUnifiedChunkGraph",
    },
    Witness {
        rel: "crates/mantle-iroh-mesh/src/fleet_memo_crdt.rs",
        module_decl_file: "crates/mantle-iroh-mesh/src/lib.rs",
        module: "fleet_memo_crdt",
        symbol: "pub struct VerifiedFleetMemoHit",
    },
    Witness {
        rel: "crates/mantle-iroh-mesh/src/streaming_remote_build.rs",
        module_decl_file: "crates/mantle-iroh-mesh/src/lib.rs",
        module: "streaming_remote_build",
        symbol: "pub struct VerifiedStreamingBuildSession",
    },
    Witness {
        rel: "crates/mantle-iroh-mesh/src/self_populating_store.rs",
        module_decl_file: "crates/mantle-iroh-mesh/src/lib.rs",
        module: "self_populating_store",
        symbol: "pub struct VerifiedIrohBlobPermit",
    },
];

fn verify_witnesses() -> (usize, usize, Vec<Value>) {
    let mut sealed = 0usize;
    let mut tested = 0usize;
    let mut rows = Vec::new();
    for w in &IROH_WITNESSES {
        let src = fs::read_to_string(w.rel).unwrap_or_default();
        let decl = fs::read_to_string(w.module_decl_file).unwrap_or_default();
        let forbid = src.contains("#![forbid(unsafe_code)]");
        let symbol = src.contains(w.symbol);
        let wired = decl.lines().any(|l| l.trim() == format!("pub mod {};", w.module));
        let tests = src.matches("#[test]").count() + src.matches("#[tokio::test").count();
        let linear_sealed = if let Some(pos) = src.find(w.symbol) {
            let prefix = &src[..pos];
            let attrs: String = prefix
                .lines()
                .rev()
                .take_while(|l| {
                    let t = l.trim();
                    t.is_empty() || t.starts_with("#[") || t.starts_with("///")
                })
                .filter(|l| l.trim().starts_with("#["))
                .collect::<Vec<_>>()
                .join("\n");
            !["Clone", "Copy", "Default", "Deserialize"].iter().any(|b| attrs.contains(b))
        } else {
            false
        };
        let ok = forbid && symbol && wired && linear_sealed && tests > 0;
        if ok {
            sealed += 1;
        }
        if tests > 0 {
            tested += 1;
        }
        rows.push(json!({ "file": w.rel, "forbid_unsafe": forbid, "sealed_symbol": w.symbol, "symbol_present": symbol, "module_wired": wired, "unit_tests": tests, "ok": ok }));
    }
    (sealed, tested, rows)
}

fn geo_mean(vals: &[f64]) -> f64 {
    if vals.is_empty() || vals.iter().any(|v| *v <= 0.0) {
        return 0.0;
    }
    round2((vals.iter().map(|v| v.ln()).sum::<f64>() / vals.len() as f64).exp())
}

fn cmd_arm_iroh() -> Result<(), String> {
    let ctx = arm_ctx()?;
    let mantle = &ctx.mantle;
    let (nixpkgs_url, _) = locked_nixpkgs()?;
    let tmp = ScratchDir::new("arm3")?;
    let mut tiers = Vec::new();
    let mut gaps = Vec::new();
    for (pkg, bin) in [("jq", "jq"), ("ripgrep", "rg"), ("nushell", "nu")] {
        match trial_iroh_binary(mantle, &nixpkgs_url, pkg, bin, tmp.path()) {
            Ok(t) => {
                if !t["ok"].as_bool().unwrap_or(false) {
                    gaps.push(json!({ "arm": "arm_iroh", "target": pkg, "stage": "iroh_transfer", "taxonomy_class": "ParityMismatch", "error": format!("range={} full={}", t["bao_range"]["error"], t["full_pull"]["error"]) }));
                }
                tiers.push(t);
            }
            Err(err) => {
                gaps.push(json!({ "arm": "arm_iroh", "target": pkg, "stage": "iroh_tier_setup", "taxonomy_class": classify_failure(&err), "error": err }));
                tiers.push(json!({ "pkg": pkg, "ok": false, "error": err }));
            }
        }
    }
    drop(tmp);
    let payload: Vec<f64> = tiers.iter().map(|t| t["range_payload_ratio_x"].as_f64().unwrap_or(0.0)).collect();
    let min_payload = payload.iter().copied().fold(f64::INFINITY, f64::min);
    let min_payload = if min_payload.is_finite() { min_payload } else { 0.0 };
    let all_ok = tiers.len() == 3 && tiers.iter().all(|t| t["ok"].as_bool().unwrap_or(false));
    let (sealed, tested, witness_rows) = verify_witnesses();
    let ok = all_ok && sealed == IROH_WITNESSES.len();
    let nix_invocations = mantle.nix_invocations();
    emit(&json!({
        "arm": "arm_iroh",
        "schema": "mantle.corpus-arm-iroh.v5-rust",
        "ok": ok,
        "live_execution": true,
        "provenance": ctx.prov,
        "chain": ctx.chain,
        "runner_verified": ctx.runner.verified,
        "nixpkgs_locked_url": nixpkgs_url,
        "tiers_count": tiers.len(),
        "tiers": tiers,
        "range_payload_ratio_min_tier_x": min_payload,
        "range_payload_ratio_geomean_x": geo_mean(&payload),
        "note": "payload ratio = source binary bytes / Bao range wire bytes for a 16 KiB range (a partial fetch, not a full transfer); per-tier latency and throughput are reported alongside, over loopback",
        "iroh_witnesses_sealed": sealed,
        "iroh_witnesses_with_unit_tests": tested,
        "iroh_witnesses_total": IROH_WITNESSES.len(),
        "iroh_witnesses": witness_rows,
        "mantle_nix_invocations": nix_invocations,
        "nix_accounting": mantle.nix_accounting(),
        "compatibility_gaps": gaps,
    }))
}

// ---------------------------------------------------------------------------------------------
// verdict / publish / triage
// ---------------------------------------------------------------------------------------------

fn parse_arm_value(v: &Value) -> Value {
    if v.is_object() {
        return v.clone();
    }
    if let Some(s) = v.as_str()
        && let Some(start) = s.find('{')
        && let Ok(parsed) = serde_json::from_str::<Value>(s[start..].trim())
    {
        return parsed;
    }
    json!({})
}

fn extract_arm(merged: &Value, key: &str) -> Value {
    if let Some(arr) = merged.as_array() {
        for item in arr {
            if item["label"].as_str() == Some(key) {
                return parse_arm_value(&item["value"]);
            }
        }
        return json!({});
    }
    merged.as_object().and_then(|o| o.get(key)).map_or_else(|| json!({}), parse_arm_value)
}

fn floor_f(floors: &Value, key: &str) -> Result<f64, String> {
    floors[key].as_f64().ok_or_else(|| format!("fail-closed: ratchet floor {key} missing"))
}

fn cmd_verdict() -> Result<(), String> {
    let raw = read_stdin_string();
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("empty merged input".to_string());
    }
    let merged: Value = serde_json::from_str(trimmed).map_err(|e| format!("parse merged input: {e}"))?;
    let arms = [
        ("arm_top100", extract_arm(&merged, "arm_top100")),
        ("arm_nixpkgs", extract_arm(&merged, "arm_nixpkgs")),
        ("arm_build", extract_arm(&merged, "arm_build")),
        ("arm_iroh", extract_arm(&merged, "arm_iroh")),
    ];
    let runner = verify_runner()?;
    let mantle = Mantle::new(&runner)?;
    let prov = provenance(&mantle.bin, &runner)?;
    let slices = mantle_eval_json(&mantle, "evals/corpus/nixpkgs_slices.ncl")?;
    let floors = slices["ratchet_floors"].clone();

    let mut violations: Vec<String> = Vec::new();
    let mut total_nix: u64 = mantle.nix_invocations() as u64;
    for (name, arm) in &arms {
        if !arm["ok"].as_bool().unwrap_or(false) {
            violations.push(format!("{name}_failed"));
        }
        if !arm["live_execution"].as_bool().unwrap_or(false) {
            violations.push(format!("{name}_not_live"));
        }
        if !arm["runner_verified"].as_bool().unwrap_or(false) {
            violations.push(format!("{name}_runner_unverified"));
        }
        if !arm["chain"]["upstream_binding_verified"].as_bool().unwrap_or(false) {
            violations.push(format!("{name}_upstream_binding_unverified"));
        }
        for key in [
            "corpus_blake3",
            "pins_blake3",
            "mantle_bin_blake3",
            "runner_bin_blake3",
            "commit_sha",
        ] {
            if arm["provenance"][key] != prov[key] || prov[key].as_str().unwrap_or("").is_empty() {
                violations.push(format!("{name}_{key}_mismatch"));
            }
        }
        match arm["mantle_nix_invocations"].as_u64() {
            Some(n) => total_nix += n,
            None => violations.push(format!("{name}_nix_invocations_unmeasured")),
        }
    }
    let [(_, arm0), (_, arm1), (_, arm2), (_, arm3)] = &arms;
    if prov["worktree_dirty_tracked"].as_bool().unwrap_or(true) {
        violations.push("worktree_dirty_tracked".to_string());
    }
    if !prov["runner_verified"].as_bool().unwrap_or(false) {
        violations.push("runner_not_in_mantle_store".to_string());
    }
    if !prov["mantle_bin_verified"].as_bool().unwrap_or(false) {
        violations.push("mantle_bin_not_in_mantle_store".to_string());
    }

    // Strictly like-for-like / functional / precision-verified gated metrics ONLY (warm catalog,
    // Iroh payload ratio, and asymmetric-isolation C++20 speed ratios are informational).
    let checks: [(&str, f64, &str); 10] = [
        ("top100_count", arm0["top100_count"].as_f64().unwrap_or(0.0), "min_top100_manifest_count"),
        ("pilot_count", arm0["pilot_count"].as_f64().unwrap_or(0.0), "min_pilot_count"),
        ("trial_cloned", arm0["trial_cloned"].as_f64().unwrap_or(0.0), "min_trial_cloned"),
        (
            "search_exact_hits",
            arm1["mantle_search_hit_count"].as_f64().unwrap_or(0.0),
            "min_search_exact_hits",
        ),
        (
            "try_pinned_version_parity",
            arm2["mantle_try_parity_ok"].as_f64().unwrap_or(0.0),
            "min_try_pinned_version_parity",
        ),
        (
            "real_devshell_migrations",
            arm0["trial_real_devshell_migrations"].as_f64().unwrap_or(0.0),
            "min_real_devshell_migrations",
        ),
        (
            "migrated_devshell_compared",
            arm0["migrated_devshell_parity_diff"]["nix_compared_ok"].as_f64().unwrap_or(0.0),
            "min_migrated_devshell_compared",
        ),
        (
            "migrated_devshell_precision",
            arm0["migrated_devshell_parity_diff"]["mean_declared_tool_precision"].as_f64().unwrap_or(0.0),
            "min_migrated_devshell_precision",
        ),
        (
            "devshell_activation_speedup_x",
            arm0["devshell_speedup_x"].as_f64().unwrap_or(0.0),
            "min_devshell_activation_speedup_x",
        ),
        (
            "catalog_eval_cold_speedup_x",
            arm1["catalog_eval_cold_speedup_x"].as_f64().unwrap_or(0.0),
            "min_catalog_eval_cold_speedup_x",
        ),
    ];
    let min_src_repeats = floor_f(&floors, "min_source_compile_repeats")? as u64;
    let src_repeats = arm2["source_compile_duel"]["repeats"].as_u64().unwrap_or(0);
    if !arm2["source_compile_duel"]["ok"].as_bool().unwrap_or(false) || src_repeats < min_src_repeats {
        violations.push("source_compile_duel_failed_or_insufficient_repeats".to_string());
    }
    let min_iroh_ratio = floor_f(&floors, "min_iroh_range_payload_ratio_x")?;
    let iroh_min_ratio = arm3["tiers"]
        .as_array()
        .and_then(|tiers| tiers.iter().filter_map(|t| t["range_payload_ratio_x"].as_f64()).reduce(f64::min))
        .unwrap_or(0.0);
    if iroh_min_ratio < min_iroh_ratio {
        violations.push("iroh_range_payload_ratio_below_floor".to_string());
    }
    let mut floor_rows = Vec::new();
    for (metric, observed, floor_key) in checks {
        let floor = floor_f(&floors, floor_key)?;
        let pass = observed >= floor;
        if !pass {
            violations.push(format!("{metric}_below_floor"));
        }
        floor_rows.push(
            json!({ "metric": metric, "observed": observed, "floor": floor, "floor_key": floor_key, "pass": pass }),
        );
    }
    let max_nix = floor_f(&floors, "max_nix_invocations_in_mantle_path")? as u64;
    if total_nix > max_nix {
        violations.push("nix_invocations_nonzero".to_string());
    }

    let passed = violations.is_empty();
    let route = if passed { "PASS" } else { "REGRESS" };
    let mut gaps: Vec<Value> = Vec::new();
    for (_, arm) in &arms {
        if let Some(arr) = arm["compatibility_gaps"].as_array() {
            gaps.extend(arr.iter().cloned());
        }
    }
    let mut by_class: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_arm: BTreeMap<String, usize> = BTreeMap::new();
    for g in &gaps {
        *by_class.entry(g["taxonomy_class"].as_str().unwrap_or("ParityMismatch").to_string()).or_insert(0) += 1;
        *by_arm.entry(g["arm"].as_str().unwrap_or("unknown").to_string()).or_insert(0) += 1;
    }
    let gaps_by_class: Vec<Value> = by_class.iter().map(|(k, v)| json!({ "taxonomy_class": k, "count": v })).collect();

    fs::create_dir_all("evals/results").map_err(|e| e.to_string())?;
    let report = json!({
        "schema": "mantle.corpus-report.v1",
        "report_version": 2,
        "workflow": "mantle-corpus-eval",
        "runner": "mantle-corpus-eval (pure Rust + Nickel, zero Nushell, zero coreutils timeout)",
        "live_execution": true,
        "zero_nushell": true,
        "commit_sha": prov["commit_sha"],
        "worktree_dirty_tracked": prov["worktree_dirty_tracked"],
        "mantle_bin_path": prov["mantle_bin_path"],
        "mantle_bin_blake3": prov["mantle_bin_blake3"],
        "runner_bin_path": prov["runner_bin_path"],
        "runner_bin_blake3": prov["runner_bin_blake3"],
        "nix_version": prov["nix_version"],
        "nix_index_blake3": prov["nix_index_blake3"],
        "pins_blake3": prov["pins_blake3"],
        "corpus_blake3": prov["corpus_blake3"],
        "corpus_files": prov["corpus_files"],
        "hostname": prov["hostname"],
        "timestamp_utc": prov["timestamp_utc"],
        "passed": passed,
        "route": route,
        "violations": violations,
        "mantle_nix_invocations": total_nix,
        "nix_accounting_method": "counting nix shim first on PATH + /proc descendant watch, summed over preflight-independent arms and verdict",
        "floors": floors,
        "floor_checks": floor_rows,
        "arms": { "arm_top100": arm0, "arm_nixpkgs": arm1, "arm_build": arm2, "arm_iroh": arm3 },
        "compatibility_gaps_count": gaps.len(),
        "compatibility_gaps_by_class": gaps_by_class,
        "compatibility_gaps_by_arm": by_arm,
    });
    fs::write(
        "evals/results/corpus-report.v1.json",
        serde_json::to_string_pretty(&report).map_err(|e| e.to_string())? + "\n",
    )
    .map_err(|e| e.to_string())?;
    let gaps_doc = json!({
        "schema": "mantle.corpus-compatibility-gaps.v1",
        "live_execution": true,
        "zero_nushell": true,
        "commit_sha": prov["commit_sha"],
        "corpus_blake3": prov["corpus_blake3"],
        "count": gaps.len(),
        "by_class": gaps_by_class,
        "by_arm": by_arm,
        "gaps": gaps,
    });
    fs::write(
        "evals/results/compatibility-gaps.json",
        serde_json::to_string_pretty(&gaps_doc).map_err(|e| e.to_string())? + "\n",
    )
    .map_err(|e| e.to_string())?;
    fs::write("evals/results/CORPUS_SCOREBOARD.md", render_scoreboard(&report)).map_err(|e| e.to_string())?;

    println!("CORPUS_ROUTE={route}");
    println!("{}", serde_json::to_string(&json!({ "route": route, "passed": passed, "violations": report["violations"], "mantle_nix_invocations": total_nix, "commit_sha": prov["commit_sha"], "corpus_blake3": prov["corpus_blake3"] })).map_err(|e| e.to_string())?);
    Ok(())
}

fn pf(b: bool) -> &'static str {
    if b { "PASS" } else { "FAIL" }
}

fn render_scoreboard(r: &Value) -> String {
    let a0 = &r["arms"]["arm_top100"];
    let a1 = &r["arms"]["arm_nixpkgs"];
    let a2 = &r["arms"]["arm_build"];
    let a3 = &r["arms"]["arm_iroh"];
    let d = &a0["devshell_duel"];
    let md_diff = &a0["migrated_devshell_parity_diff"];
    let c = &a1["catalog_eval_duel"];
    let l = &a1["indexed_lookup_informational"];
    let sc = &a2["source_compile_duel"];
    let f = &r["floors"];
    let fnum = |v: &Value| v.as_f64().unwrap_or(0.0);
    let unum = |v: &Value| v.as_u64().unwrap_or(0);
    let mut md = String::new();
    md.push_str("# Mantle vs. Nix — Live Corpus Scoreboard (`workflows/mantle-corpus-eval.ncl`)\n\n");
    md.push_str(&format!(
        "**Verdict:** `{}` | **Commit:** `{}` | **Mantle:** `{}` (blake3 `{}`) | **Nix:** `{}` | **Host:** `{}` | **UTC:** `{}`\n\n",
        r["route"].as_str().unwrap_or(""),
        r["commit_sha"].as_str().unwrap_or(""),
        r["mantle_bin_path"].as_str().unwrap_or(""),
        r["mantle_bin_blake3"].as_str().unwrap_or("").chars().take(16).collect::<String>(),
        r["nix_version"].as_str().unwrap_or(""),
        r["hostname"].as_str().unwrap_or(""),
        r["timestamp_utc"].as_str().unwrap_or(""),
    ));
    md.push_str(&format!(
        "**Measured Mantle Nix invocations:** `{}` (counting shim + /proc watch) | **Violations:** `{}` | **Gaps:** `{}` | **Corpus BLAKE3:** `{}`\n\n",
        r["mantle_nix_invocations"],
        r["violations"].as_array().map_or(0, Vec::len),
        r["compatibility_gaps_count"],
        r["corpus_blake3"].as_str().unwrap_or("").chars().take(16).collect::<String>(),
    ));
    md.push_str("Gated rows compare like-for-like work. Rows marked *informational* compare different work and are not gated.\n\n");
    md.push_str("| Arm | Trial | Observed | Floor | Status |\n|---|---|---:|---:|---|\n");
    md.push_str(&format!(
        "| Arm 0 Repos | {} trialled (20 pilot + {} seeded stratified non-pilot): cloned {} · flake {} · onboard {} · migrate exit-0 {} · **real devShell migrations (store paths > 0) {}** | {} real | {} | {} |\n",
        unum(&a0["live_trial_count"]),
        unum(&a0["sample"]["non_pilot_sampled"]),
        unum(&a0["trial_cloned"]),
        unum(&a0["trial_has_flake"]),
        unum(&a0["trial_onboard_ok"]),
        unum(&a0["trial_migrate_exit_ok"]),
        unum(&a0["trial_real_devshell_migrations"]),
        unum(&a0["trial_real_devshell_migrations"]),
        fnum(&f["min_real_devshell_migrations"]),
        pf(a0["ok"].as_bool().unwrap_or(false)),
    ));
    md.push_str(&format!(
        "| Arm 0 DevShell activation | `mantle shell --print-env json` p50 {} ms (σ {}) vs `nix print-dev-env --json` p50 {} ms (σ {}), same pinned fixture, {} warmup + {} runs, tool parity {} (jaccard {}, exact store paths {}/3 via active-profile preference) | {}x | {}x | {} |\n",
        fnum(&d["mantle"]["p50_ms"]),
        fnum(&d["mantle"]["stddev_ms"]),
        fnum(&d["nix"]["p50_ms"]),
        fnum(&d["nix"]["stddev_ms"]),
        unum(&d["warmup_runs"]),
        unum(&d["measured_runs"]),
        pf(d["parity_ok"].as_bool().unwrap_or(false)),
        fnum(&d["tool_jaccard"]),
        unum(&d["exact_store_path_matches"]),
        fnum(&a0["devshell_speedup_x"]),
        fnum(&f["min_devshell_activation_speedup_x"]),
        pf(d["ok"].as_bool().unwrap_or(false) && fnum(&a0["devshell_speedup_x"]) >= fnum(&f["min_devshell_activation_speedup_x"])),
    ));
    md.push_str(&format!(
        "| Arm 0 Migrated DevShell diff | live `mantle shell --print-env json` vs `nix print-dev-env --json` across {} migrated external repos ({} Nix-compared, min {}): mean declared-tool precision {} (exact bin/pkg match) · mean store-pkg recall {} · mean raw PATH bin Jaccard {} | {} prec | {} | {} |\n",
        unum(&md_diff["repos_sampled"]),
        unum(&md_diff["nix_compared_ok"]),
        unum(&f["min_migrated_devshell_compared"]),
        fnum(&md_diff["mean_declared_tool_precision"]),
        fnum(&md_diff["mean_store_pkg_recall"]),
        fnum(&md_diff["mean_path_bin_jaccard"]),
        fnum(&md_diff["mean_declared_tool_precision"]),
        fnum(&f["min_migrated_devshell_precision"]),
        pf(fnum(&md_diff["mean_declared_tool_precision"]) >= fnum(&f["min_migrated_devshell_precision"])
            && unum(&md_diff["nix_compared_ok"]) >= unum(&f["min_migrated_devshell_compared"])),
    ));
    md.push_str(&format!(
        "| Arm 1 Catalog eval (cold) | `mantle eval --no-cache` p50 {} ms vs `nix eval --json --expr` p50 {} ms, identical data, output parity {} | {}x | {}x | {} |\n",
        fnum(&c["mantle_eval_cold_no_cache"]["p50_ms"]),
        fnum(&c["nix_eval_expr"]["p50_ms"]),
        pf(c["output_parity"].as_bool().unwrap_or(false)),
        fnum(&a1["catalog_eval_cold_speedup_x"]),
        fnum(&f["min_catalog_eval_cold_speedup_x"]),
        pf(fnum(&a1["catalog_eval_cold_speedup_x"]) >= fnum(&f["min_catalog_eval_cold_speedup_x"])),
    ));
    md.push_str(&format!(
        "| Arm 1 Catalog eval (warm) *(informational)* | `mantle eval` (eval cache) p50 {} ms vs uncached `nix eval --json --expr` p50 {} ms (asymmetric cache) | {}x | — | — |\n",
        fnum(&c["mantle_eval_warm_cached"]["p50_ms"]),
        fnum(&c["nix_eval_expr"]["p50_ms"]),
        fnum(&a1["catalog_eval_warm_speedup_x"]),
    ));
    md.push_str(&format!(
        "| Arm 1 Search exactness | `mantle search` exact attr {} + binary-only {} of {} (misses in gaps) | {} | {} | {} |\n",
        unum(&l["mantle_search_exact_attr_hits"]),
        unum(&l["mantle_search_binary_only_hits"]),
        unum(&a1["eval_top100_count"]),
        unum(&a1["mantle_search_hit_count"]),
        fnum(&f["min_search_exact_hits"]),
        pf(fnum(&a1["mantle_search_hit_count"]) >= fnum(&f["min_search_exact_hits"])),
    ));
    md.push_str(&format!(
        "| Arm 1 Indexed lookup *(informational)* | `mantle search` total {} ms vs `nix eval drvPath` total {} ms (different work) | {}x | — | — |\n",
        fnum(&l["mantle_search_total_ms"]),
        fnum(&l["nix_eval_drvpath_total_ms"]),
        fnum(&l["lookup_ratio_x"]),
    ));
    md.push_str(&format!(
        "| Arm 2 Cold + Incremental C++20 Compile *(speed ratio informational; asymmetric isolation, parity & ABI cutoff gated)* | {} salted repeats, per-target Nix `src` subdirs: cold `mantle elf cpp-build` p50 {} ms (σ {}) vs sandboxed `nix build` p50 {} ms (σ {}, **{}x**, stdout parity {}) · private-edit incremental p50 {} ms ({} downstream skipped via `.dynsym` ABI early cutoff) vs `nix build` p50 {} ms (**{}x**, stdout parity {}) | {}x / {}x (info) | {} runs + parity | {} |\n",
        unum(&sc["repeats"]),
        fnum(&sc["cold"]["mantle_ms"]),
        fnum(&sc["cold"]["mantle"]["stddev_ms"]),
        fnum(&sc["cold"]["nix_ms"]),
        fnum(&sc["cold"]["nix"]["stddev_ms"]),
        fnum(&sc["cold"]["speedup_x"]),
        pf(sc["cold"]["output_parity_ok"].as_bool().unwrap_or(false)),
        fnum(&sc["incremental_private_edit"]["mantle_ms"]),
        unum(&sc["incremental_private_edit"]["abi_early_cutoff_skipped"]),
        fnum(&sc["incremental_private_edit"]["nix_ms"]),
        fnum(&sc["incremental_private_edit"]["speedup_x"]),
        pf(sc["incremental_private_edit"]["output_parity_ok"].as_bool().unwrap_or(false)),
        fnum(&sc["cold"]["speedup_x"]),
        fnum(&sc["incremental_private_edit"]["speedup_x"]),
        unum(&f["min_source_compile_repeats"]),
        pf(sc["ok"].as_bool().unwrap_or(false) && unum(&sc["repeats"]) >= unum(&f["min_source_compile_repeats"])),
    ));
    md.push_str(&format!(
        "| Arm 2 Closure inspection *(informational)* | `mantle tree --depth 2` p50 {} ms (max {} ms) vs `nix path-info -Sh` p50 {} ms (max {} ms) across {} packages | {}x | — | {} |\n",
        fnum(&a2["mantle_tree"]["p50_ms"]),
        fnum(&a2["mantle_tree"]["max_ms"]),
        fnum(&a2["nix_path_info"]["p50_ms"]),
        fnum(&a2["nix_path_info"]["max_ms"]),
        unum(&a2["mantle_tree_ok"]),
        fnum(&a2["informational_ratios"]["tree_vs_nix_path_info_x"]),
        pf(unum(&a2["mantle_tree_ok"]) == unum(&a2["targets_total"])),
    ));
    md.push_str(&format!(
        "| Arm 2 Package Fetch/Run Parity, Relocation, ABI & Composefs | same Nix output path: nix fetch {} · adopt {} · ABI digest equal {} · composefs {} · `mantle tree` {} (of {}, all required) · strict `mantle try` version parity vs host-pinned nixpkgs **{}/{}** *(prefers active host profile over stale `/nix/store` generations; not `flake.lock` rev eval)* | {}/{} parity | {} | {} |\n",
        unum(&a2["nix_fetch_ok"]),
        unum(&a2["mantle_adopt_ok"]),
        unum(&a2["mantle_abi_ok"]),
        unum(&a2["mantle_composefs_ok"]),
        unum(&a2["mantle_tree_ok"]),
        unum(&a2["targets_total"]),
        unum(&a2["mantle_try_parity_ok"]),
        unum(&a2["targets_total"]),
        unum(&a2["mantle_try_parity_ok"]),
        unum(&a2["targets_total"]),
        fnum(&f["min_try_pinned_version_parity"]),
        pf(a2["ok"].as_bool().unwrap_or(false)),
    ));
    if let Some(tiers) = a3["tiers"].as_array() {
        for t in tiers {
            md.push_str(&format!(
                "| Arm 3 Iroh `{}` | {} B binary · 16 KiB Bao range {} wire B (wall {} ms, in-proc cold {} ms) · full pull {} ms ({} MB/s, BLAKE3 {}) vs `nix-store --dump` {} ms ({} MB/s) | {}x payload | — | {} |\n",
                t["pkg"].as_str().unwrap_or(""),
                unum(&t["source_bytes"]),
                unum(&t["bao_range"]["bao_wire_bytes"]),
                fnum(&t["bao_range"]["process_wall_ms"]),
                fnum(&t["bao_range"]["cold_fetch_ms"]),
                fnum(&t["full_pull"]["process_wall_ms"]),
                fnum(&t["full_pull"]["throughput_mb_s"]),
                pf(t["full_pull"]["blake3_exact_match"].as_bool().unwrap_or(false)),
                fnum(&t["nix_store_dump"]["wall_ms"]),
                fnum(&t["nix_store_dump"]["throughput_mb_s"]),
                fnum(&t["range_payload_ratio_x"]),
                pf(t["ok"].as_bool().unwrap_or(false)),
            ));
        }
    }
    md.push_str(&format!(
        "| Arm 3 Iroh (gate) | 3/3 BLAKE3-verified full + Bao range pulls · witnesses sealed & unit-tested {}/{} (payload ratio geomean {}x, informational) | {}/{} sealed | 6/6 | {} |\n",
        unum(&a3["iroh_witnesses_sealed"]),
        unum(&a3["iroh_witnesses_total"]),
        fnum(&a3["range_payload_ratio_geomean_x"]),
        unum(&a3["iroh_witnesses_sealed"]),
        unum(&a3["iroh_witnesses_total"]),
        pf(a3["ok"].as_bool().unwrap_or(false)),
    ));
    md
}

fn cmd_publish() -> Result<(), String> {
    let _stdin = read_stdin_string();
    let report_path = Path::new("evals/results/corpus-report.v1.json");
    let raw = fs::read_to_string(report_path).map_err(|e| format!("fail-closed: reading report: {e}"))?;
    let report: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
    if !report["passed"].as_bool().unwrap_or(false) || report["route"].as_str() != Some("PASS") {
        return Err("fail-closed: publish node invoked on non-passing corpus report".to_string());
    }
    let (corpus_blake3, _) = corpus_binding()?;
    if report["corpus_blake3"].as_str() != Some(corpus_blake3.as_str()) {
        return Err("fail-closed: corpus inputs changed since the verdict".to_string());
    }
    let digest = blake3_file_hex(report_path)?;
    println!("CORPUS_VERDICT=PASS");
    println!(
        "{}",
        serde_json::to_string(&json!({
            "verdict": "PASS",
            "report_blake3": digest,
            "scoreboard": "evals/results/CORPUS_SCOREBOARD.md",
            "commit_sha": report["commit_sha"],
            "mantle_nix_invocations": report["mantle_nix_invocations"],
        }))
        .map_err(|e| e.to_string())?
    );
    Ok(())
}

fn cmd_triage() -> ExitCode {
    let _stdin = read_stdin_string();
    eprintln!("CORPUS_VERDICT=FAIL");
    if let Ok(raw) = fs::read_to_string("evals/results/corpus-report.v1.json")
        && let Ok(report) = serde_json::from_str::<Value>(&raw)
    {
        eprintln!("violations={}", report["violations"]);
        eprintln!("gaps={}", report["compatibility_gaps_count"]);
    }
    println!("CORPUS_VERDICT=FAIL");
    ExitCode::FAILURE
}

fn main() -> ExitCode {
    if let Some(code) = shim_mode() {
        return code;
    }
    let args: Vec<String> = env::args().collect();
    let sub = args.get(1).map_or("", String::as_str);
    let res = match sub {
        "preflight" => cmd_preflight(),
        "pin-top100" => cmd_pin_top100(args.iter().any(|a| a == "--pilot-only")),
        "arm-top100" => cmd_arm_top100(),
        "arm-nixpkgs" => cmd_arm_nixpkgs(),
        "arm-build" => cmd_arm_build(),
        "arm-iroh" => cmd_arm_iroh(),
        "verdict" => {
            // The condition router must always see a route, even on internal errors.
            let r = cmd_verdict();
            cleanup_io_dir();
            if let Err(msg) = r {
                println!("CORPUS_ROUTE=REGRESS");
                println!("{}", json!({ "route": "REGRESS", "error": msg }));
                eprintln!("{msg}");
            }
            return ExitCode::SUCCESS;
        }
        "publish" => cmd_publish(),
        "triage" => return cmd_triage(),
        _ => Err("usage: mantle-corpus-eval <preflight|pin-top100|arm-top100|arm-nixpkgs|arm-build|arm-iroh|verdict|publish|triage>".to_string()),
    };
    cleanup_io_dir();
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(msg) => {
            eprintln!("{msg}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_parity_is_strict() {
        assert_eq!(version_parity("jq-1.8.2", "jq-1.8.2"), (true, "exact_line"));
        assert_eq!(version_parity("ripgrep 14.1.1", "ripgrep 14.1.1 (rev abc)"), (true, "version_token"));
        assert!(!version_parity("fd 10.2.0", "fd 9.0.0").0);
        assert!(!version_parity("git version 2.47.0", "usage: fd").0);
        assert!(!version_parity("0.101.0", "1").0);
        assert!(!version_parity("", "x 1.0").0);
    }

    #[test]
    fn json_to_nix_round_trips_shapes() {
        let v = json!({ "a": [1, 2.5, "x\"${y}"], "b": { "c": true, "d": null }, "e": 5.0 });
        let nix = json_to_nix(&v);
        assert!(nix.contains("\"a\" = [ (1) (2.5) (\"x\\\"\\${y}\") ];"));
        assert!(nix.contains("\"e\" = 5.0;"));
        assert!(json_equiv(&json!({ "e": 5 }), &json!({ "e": 5.0 })));
        assert!(!json_equiv(&json!([1, 2]), &json!([2, 1])));
    }

    #[test]
    fn stratified_sample_is_deterministic_and_balanced() {
        let repos: Vec<Value> = (0..30)
            .map(|i| json!({ "rank": i, "owner": "o", "repo": format!("r{i}"), "category": SAMPLE_CATEGORIES[i % 3] }))
            .collect();
        let refs: Vec<&Value> = repos.iter().collect();
        let a = stratified_sample(&refs, 9, SAMPLE_SEED);
        let b = stratified_sample(&refs, 9, SAMPLE_SEED);
        assert_eq!(
            a.iter().map(|r| repo_slug(r)).collect::<Vec<_>>(),
            b.iter().map(|r| repo_slug(r)).collect::<Vec<_>>()
        );
        for cat in SAMPLE_CATEGORIES {
            assert_eq!(a.iter().filter(|r| r["category"] == cat).count(), 3);
        }
        assert_ne!(a.iter().map(|r| r["rank"].as_u64().unwrap_or(0)).collect::<Vec<_>>(), vec![
            0, 1, 2, 3, 4, 5, 6, 7, 8
        ]);
    }

    #[test]
    fn classify_failure_uses_error_text_only() {
        assert_eq!(classify_failure("static flake migration resolved 0 store paths for 3 tools"), "MissingNativeTool");
        assert_eq!(classify_failure("timeout after 60000 ms"), "BuildTimeout");
        assert_eq!(classify_failure("weird failure"), "ParityMismatch");
    }

    #[test]
    fn timestamp_is_rfc3339_utc() {
        let ts = timestamp_utc();
        assert_eq!(ts.len(), 20);
        assert!(ts.ends_with('Z'));
        assert_eq!(&ts[4..5], "-");
    }

    #[test]
    fn nix_only_store_bins_are_stripped() {
        assert!(is_nix_only_store_bin(Path::new("/nix/store/abcdabcdabcdabcdabcdabcdabcdabcd-nix-2.36.0/bin")));
        assert!(!is_nix_only_store_bin(Path::new("/run/current-system/sw/bin")));
        assert!(!is_nix_only_store_bin(Path::new("/nix/store/abcdabcdabcdabcdabcdabcdabcdabcd-nixpkgs-fmt-1.0/bin")));
    }

    #[test]
    fn collect_store_path_bins_falls_back_to_user_store_and_accepts_direct_paths() {
        let scratch = ScratchDir::new("bins-fallback").unwrap();
        let user_store = scratch.path().join("user-store");
        let fallback_entry = "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz-synthetic-go-1.24";
        let direct_entry = "yyyyyyyyyyyyyyyyyyyyyyyyyyyyyyyy-synthetic-gpg-2.4";
        fs::create_dir_all(user_store.join(fallback_entry).join("bin")).unwrap();
        fs::create_dir_all(user_store.join(direct_entry).join("bin")).unwrap();
        fs::write(user_store.join(fallback_entry).join("bin/go"), b"").unwrap();
        fs::write(user_store.join(fallback_entry).join("bin/gofmt"), b"").unwrap();
        fs::write(user_store.join(direct_entry).join("bin/gpg"), b"").unwrap();

        let path_var = format!(
            "/nix/store/{fallback_entry}/bin:{}/bin:/nix/store/../../../etc/bin:/usr/bin",
            user_store.join(direct_entry).display()
        );
        let bins = collect_store_path_bins_with_user_store(&path_var, &user_store);
        assert!(bins.contains("go"), "{bins:?}");
        assert!(bins.contains("gofmt"), "{bins:?}");
        assert!(bins.contains("gpg"), "{bins:?}");
        assert_eq!(bins.len(), 3, "{bins:?}");
    }
}
