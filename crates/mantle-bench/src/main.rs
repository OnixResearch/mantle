//! Pure-Rust interleaved A/B/A/B multi-metric benchmark harness for Mantle.
//!
//! Uses `Instant::now()` + `libc::wait4` to capture exact per-invocation wall-clock time,
//! kernel Peak RSS (`ru_maxrss`), User+Sys CPU time, and page faults with <10 us harness
//! overhead, alternating A/B and B/A across trials to eliminate thermal/background drift.

mod determinism_report;
mod vs_nix_report;

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::process::ExitCode;
use std::process::Stdio;
use std::time::Instant;

use serde::Deserialize;
use serde::Serialize;

const MAX_SPEC_BYTES: u64 = 16 * 1024 * 1024;
const MAX_RUNS_PER_CASE: usize = 500;

#[derive(Debug, Clone, Deserialize)]
struct BenchSpec {
    suite_name: String,
    #[serde(default)]
    metadata: BTreeMap<String, String>,
    cases: Vec<BenchCaseSpec>,
}

#[derive(Debug, Clone, Deserialize)]
struct BenchCaseSpec {
    id: String,
    category: String,
    workload: String,
    runs: usize,
    #[serde(default = "default_warmup")]
    warmup: usize,
    #[serde(default)]
    baseline_label: String,
    #[serde(default)]
    baseline: Option<CommandSpec>,
    #[serde(default)]
    mantle_cold: Option<CommandSpec>,
    #[serde(default)]
    mantle_daemon: Option<CommandSpec>,
    #[serde(default)]
    notes: String,
}

fn default_warmup() -> usize {
    2
}

#[derive(Debug, Clone, Deserialize)]
struct CommandSpec {
    program: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    /// Optional paths to delete before each timed invocation (e.g. fresh wire output).
    #[serde(default)]
    remove_before: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    wall_ms: f64,
    cpu_ms: f64,
    peak_rss_mib: f64,
    minor_faults: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MetricSummary {
    runs: usize,
    min_ms: f64,
    p50_ms: f64,
    p95_ms: f64,
    p99_ms: f64,
    mean_ms: f64,
    stddev_ms: f64,
    ci95_ms: f64,
    cpu_p50_ms: f64,
    peak_rss_mib: f64,
    minor_faults_p50: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BenchCaseResult {
    id: String,
    category: String,
    workload: String,
    baseline_label: String,
    baseline: Option<MetricSummary>,
    mantle_cold: Option<MetricSummary>,
    mantle_daemon: Option<MetricSummary>,
    cold_speedup_p50: Option<f64>,
    daemon_speedup_p50: Option<f64>,
    cold_rss_ratio: Option<f64>,
    daemon_rss_ratio: Option<f64>,
    cold_cpu_ratio: Option<f64>,
    daemon_cpu_ratio: Option<f64>,
    notes: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BenchReport {
    suite_name: String,
    metadata: BTreeMap<String, String>,
    cases: Vec<BenchCaseResult>,
}

#[cfg(unix)]
fn run_once(spec: &CommandSpec) -> Result<Sample, String> {
    for p in &spec.remove_before {
        let path = PathBuf::from(p);
        if path.is_dir() {
            let _ = fs::remove_dir_all(&path);
        } else if path.exists() {
            let _ = fs::remove_file(&path);
        }
    }

    let mut cmd = Command::new(&spec.program);
    cmd.args(&spec.args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    if let Some(cwd) = &spec.cwd {
        cmd.current_dir(cwd);
    }
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }

    let t0 = Instant::now();
    let child = cmd.spawn().map_err(|err| format!("spawn '{}' {:?}: {err}", spec.program, spec.args))?;
    let pid = child.id() as libc::pid_t;
    let mut status: libc::c_int = 0;
    let mut rusage: libc::rusage = unsafe { std::mem::zeroed() };
    let waited = loop {
        let rc = unsafe { libc::wait4(pid, &mut status, 0, &mut rusage) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("wait4({pid}): {err}"));
        }
        break rc;
    };
    let wall_ms = t0.elapsed().as_secs_f64() * 1000.0;
    debug_assert_eq!(waited, pid);
    std::mem::forget(child);

    if !libc::WIFEXITED(status) || libc::WEXITSTATUS(status) != 0 {
        return Err(format!(
            "command '{}' {:?} failed with status {}",
            spec.program,
            spec.args,
            if libc::WIFEXITED(status) {
                libc::WEXITSTATUS(status)
            } else {
                -1
            }
        ));
    }

    let user_ms = (rusage.ru_utime.tv_sec as f64) * 1000.0 + (rusage.ru_utime.tv_usec as f64) / 1000.0;
    let sys_ms = (rusage.ru_stime.tv_sec as f64) * 1000.0 + (rusage.ru_stime.tv_usec as f64) / 1000.0;
    #[cfg(target_os = "macos")]
    let peak_rss_mib = (rusage.ru_maxrss as f64) / (1024.0 * 1024.0);
    #[cfg(not(target_os = "macos"))]
    let peak_rss_mib = (rusage.ru_maxrss as f64) / 1024.0;

    Ok(Sample {
        wall_ms,
        cpu_ms: user_ms + sys_ms,
        peak_rss_mib,
        minor_faults: u64::try_from(rusage.ru_minflt).unwrap_or(0),
    })
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn round1(v: f64) -> f64 {
    (v * 10.0).round() / 10.0
}

fn percentile(sorted: &[f64], pct: f64) -> f64 {
    assert!(!sorted.is_empty(), "percentile requires non-empty samples");
    let idx = (((sorted.len() as f64) * pct).ceil() as usize).saturating_sub(1).min(sorted.len() - 1);
    sorted[idx]
}

fn summarize(samples: &[Sample]) -> MetricSummary {
    assert!(!samples.is_empty(), "summarize requires non-empty samples");
    let mut walls: Vec<f64> = samples.iter().map(|s| s.wall_ms).collect();
    let mut cpus: Vec<f64> = samples.iter().map(|s| s.cpu_ms).collect();
    let mut rsses: Vec<f64> = samples.iter().map(|s| s.peak_rss_mib).collect();
    let mut flts: Vec<u64> = samples.iter().map(|s| s.minor_faults).collect();
    walls.sort_by(f64::total_cmp);
    cpus.sort_by(f64::total_cmp);
    rsses.sort_by(f64::total_cmp);
    flts.sort_unstable();

    let n = walls.len() as f64;
    let mean = walls.iter().sum::<f64>() / n;
    let variance = if walls.len() > 1 {
        walls.iter().map(|x| (x - mean) * (x - mean)).sum::<f64>() / (n - 1.0)
    } else {
        0.0
    };
    let stddev = variance.sqrt();
    let ci95 = 1.96 * stddev / n.sqrt();

    MetricSummary {
        runs: samples.len(),
        min_ms: round2(walls[0]),
        p50_ms: round2(percentile(&walls, 0.50)),
        p95_ms: round2(percentile(&walls, 0.95)),
        p99_ms: round2(percentile(&walls, 0.99)),
        mean_ms: round2(mean),
        stddev_ms: round2(stddev),
        ci95_ms: round2(ci95),
        cpu_p50_ms: round2(percentile(&cpus, 0.50)),
        peak_rss_mib: round2(percentile(&rsses, 0.50)),
        minor_faults_p50: flts[flts.len() / 2],
    }
}

fn ratio(a: Option<&MetricSummary>, b: Option<&MetricSummary>, extract: impl Fn(&MetricSummary) -> f64) -> Option<f64> {
    let av = extract(a?);
    let bv = extract(b?);
    if bv > 0.0 { Some(round1(av / bv)) } else { None }
}

fn run_case(case: &BenchCaseSpec) -> Result<BenchCaseResult, String> {
    let runs = case.runs.clamp(1, MAX_RUNS_PER_CASE);
    let warmup = case.warmup.min(10);

    // Interleaved warmup across all configured variants.
    for _ in 0..warmup {
        if let Some(s) = &case.baseline {
            let _ = run_once(s)?;
        }
        if let Some(s) = &case.mantle_cold {
            let _ = run_once(s)?;
        }
        if let Some(s) = &case.mantle_daemon {
            let _ = run_once(s)?;
        }
    }

    let mut base_samples = Vec::with_capacity(runs);
    let mut cold_samples = Vec::with_capacity(runs);
    let mut daemon_samples = Vec::with_capacity(runs);

    // Interleaved A/B/C and C/B/A trials to neutralize thermal & background drift.
    for i in 0..runs {
        if i % 2 == 0 {
            if let Some(s) = &case.baseline {
                base_samples.push(run_once(s)?);
            }
            if let Some(s) = &case.mantle_cold {
                cold_samples.push(run_once(s)?);
            }
            if let Some(s) = &case.mantle_daemon {
                daemon_samples.push(run_once(s)?);
            }
        } else {
            if let Some(s) = &case.mantle_daemon {
                daemon_samples.push(run_once(s)?);
            }
            if let Some(s) = &case.mantle_cold {
                cold_samples.push(run_once(s)?);
            }
            if let Some(s) = &case.baseline {
                base_samples.push(run_once(s)?);
            }
        }
    }

    let baseline = (!base_samples.is_empty()).then(|| summarize(&base_samples));
    let mantle_cold = (!cold_samples.is_empty()).then(|| summarize(&cold_samples));
    let mantle_daemon = (!daemon_samples.is_empty()).then(|| summarize(&daemon_samples));

    Ok(BenchCaseResult {
        id: case.id.clone(),
        category: case.category.clone(),
        workload: case.workload.clone(),
        baseline_label: case.baseline_label.clone(),
        cold_speedup_p50: ratio(baseline.as_ref(), mantle_cold.as_ref(), |m| m.p50_ms),
        daemon_speedup_p50: ratio(baseline.as_ref(), mantle_daemon.as_ref(), |m| m.p50_ms),
        cold_rss_ratio: ratio(baseline.as_ref(), mantle_cold.as_ref(), |m| m.peak_rss_mib),
        daemon_rss_ratio: ratio(baseline.as_ref(), mantle_daemon.as_ref(), |m| m.peak_rss_mib),
        cold_cpu_ratio: ratio(baseline.as_ref(), mantle_cold.as_ref(), |m| m.cpu_p50_ms),
        daemon_cpu_ratio: ratio(baseline.as_ref(), mantle_daemon.as_ref(), |m| m.cpu_p50_ms),
        baseline,
        mantle_cold,
        mantle_daemon,
        notes: case.notes.clone(),
    })
}

fn check_regressions(current: &BenchReport, prev_path: &PathBuf, max_regression_pct: f64) -> Result<(), String> {
    let raw = fs::read(prev_path).map_err(|e| format!("reading baseline '{}': {e}", prev_path.display()))?;
    let prev: BenchReport =
        serde_json::from_slice(&raw).map_err(|e| format!("parsing baseline '{}': {e}", prev_path.display()))?;
    let prev_map: BTreeMap<&str, &BenchCaseResult> = prev.cases.iter().map(|c| (c.id.as_str(), c)).collect();
    let mut failures = Vec::new();
    for cur in &current.cases {
        let Some(old) = prev_map.get(cur.id.as_str()) else {
            continue;
        };
        for (label, old_m, cur_m) in [
            ("cold", old.mantle_cold.as_ref(), cur.mantle_cold.as_ref()),
            ("daemon", old.mantle_daemon.as_ref(), cur.mantle_daemon.as_ref()),
        ] {
            if let (Some(o), Some(c)) = (old_m, cur_m)
                && o.p50_ms > 0.0
            {
                let pct = ((c.p50_ms - o.p50_ms) / o.p50_ms) * 100.0;
                if pct > max_regression_pct {
                    failures.push(format!(
                        "{} ({label}): regressed +{pct:.1}% ({:.2}ms -> {:.2}ms, max allowed +{max_regression_pct:.1}%)",
                        cur.id, o.p50_ms, c.p50_ms
                    ));
                }
            }
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(format!("benchmark regression gate failed:\n  {}", failures.join("\n  ")))
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("prove-report") {
        return vs_nix_report::run_prove_report_cli(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("determinism-report") {
        return determinism_report::run_determinism_report_cli(&args[1..]);
    }
    let mut spec_path: Option<PathBuf> = None;
    let mut out_path: Option<PathBuf> = None;
    let mut check_baseline: Option<PathBuf> = None;
    let mut max_regression_pct: f64 = 15.0;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--spec" if i + 1 < args.len() => {
                spec_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--out" if i + 1 < args.len() => {
                out_path = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--check-baseline" if i + 1 < args.len() => {
                check_baseline = Some(PathBuf::from(&args[i + 1]));
                i += 2;
            }
            "--max-regression-pct" if i + 1 < args.len() => {
                max_regression_pct = args[i + 1].parse::<f64>().unwrap_or(15.0);
                i += 2;
            }
            _ => {
                i += 1;
            }
        }
    }

    let Some(spec_path) = spec_path else {
        eprintln!(
            "usage:\n  mantle-bench --spec <spec.json> [--out <report.json>] [--check-baseline <prev.json> --max-regression-pct <N>]\n  mantle-bench prove-report --input-dir <dir> [--out-json <bundle.json>] [--out-md <SCOREBOARD.md>]\n  mantle-bench determinism-report --input-dir <dir> [--out-json <bundle.json>] [--out-md <DETERMINISM_SCOREBOARD.md>]"
        );
        return ExitCode::from(2);
    };

    let meta = match fs::metadata(&spec_path) {
        Ok(m) => m,
        Err(err) => {
            eprintln!("error: stat '{}': {err}", spec_path.display());
            return ExitCode::from(1);
        }
    };
    if meta.len() > MAX_SPEC_BYTES {
        eprintln!("error: spec '{}' exceeds {MAX_SPEC_BYTES} bytes", spec_path.display());
        return ExitCode::from(1);
    }
    let raw = match fs::read(&spec_path) {
        Ok(b) => b,
        Err(err) => {
            eprintln!("error: read '{}': {err}", spec_path.display());
            return ExitCode::from(1);
        }
    };
    let spec: BenchSpec = match serde_json::from_slice(&raw) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("error: parse '{}': {err}", spec_path.display());
            return ExitCode::from(1);
        }
    };

    let mut results = Vec::with_capacity(spec.cases.len());
    for case in &spec.cases {
        eprintln!("[{}] {} ({} interleaved runs)...", case.id, case.workload, case.runs);
        match run_case(case) {
            Ok(res) => {
                let base_str = res
                    .baseline
                    .as_ref()
                    .map_or_else(|| "-".to_string(), |m| format!("{:.2}ms ({:.1}MiB)", m.p50_ms, m.peak_rss_mib));
                let cold_str = res
                    .mantle_cold
                    .as_ref()
                    .map_or_else(|| "-".to_string(), |m| format!("{:.2}ms ({:.1}MiB)", m.p50_ms, m.peak_rss_mib));
                let daemon_str = res
                    .mantle_daemon
                    .as_ref()
                    .map_or_else(|| "-".to_string(), |m| format!("{:.2}ms ({:.1}MiB)", m.p50_ms, m.peak_rss_mib));
                eprintln!(
                    "  base={base_str}  cold={cold_str} ({}x)  daemon={daemon_str} ({}x)",
                    res.cold_speedup_p50.map_or_else(|| "-".to_string(), |x| format!("{x:.1}")),
                    res.daemon_speedup_p50.map_or_else(|| "-".to_string(), |x| format!("{x:.1}")),
                );
                results.push(res);
            }
            Err(err) => {
                eprintln!("error in case {}: {err}", case.id);
                return ExitCode::from(1);
            }
        }
    }

    let report = BenchReport {
        suite_name: spec.suite_name,
        metadata: spec.metadata,
        cases: results,
    };

    let json = match serde_json::to_string_pretty(&report) {
        Ok(j) => j,
        Err(err) => {
            eprintln!("error: serialize report: {err}");
            return ExitCode::from(1);
        }
    };

    if let Some(out) = &out_path {
        if let Err(err) = fs::write(out, format!("{json}\n")) {
            eprintln!("error: write '{}': {err}", out.display());
            return ExitCode::from(1);
        }
    } else {
        println!("{json}");
    }

    if let Some(prev) = &check_baseline
        && let Err(err) = check_regressions(&report, prev, max_regression_pct)
    {
        eprintln!("{err}");
        return ExitCode::from(1);
    }

    ExitCode::SUCCESS
}
