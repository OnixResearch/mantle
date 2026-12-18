//! Content-addressed, auto-sharded, cached test runner.
//!
//! Each test case is keyed by a [`TestActionKey`] (test binary digest, filter,
//! shard coordinates, sandbox profile hash, extra environment digest). Passing
//! results are stored in a [`CasTestCache`]; a warm re-run of an unchanged key
//! executes nothing. Failing or flaky tests are retried up to
//! `max_flake_retries` and always leave a deterministic [`FlakeReplayBundle`].

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::errors::RunError;

/// Domain tag for [`TestActionKey`] digests.
pub const TEST_ACTION_KEY_DOMAIN: &str = "mantle.cas-test-key.v1";
/// Schema tag of [`FlakeReplayBundle`].
pub const FLAKE_REPLAY_SCHEMA: &str = "mantle.flake-replay.v1";

const TAIL_BYTES: usize = 4096;
static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn internal(msg: impl Into<String>) -> RunError {
    RunError::Internal(msg.into())
}

fn feed(hasher: &mut blake3::Hasher, bytes: &[u8]) {
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

/// Content identity of one test action.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TestActionKey {
    pub test_binary_blake3: String,
    pub test_filter: String,
    pub shard_index: u32,
    pub shard_total: u32,
    pub sandbox_profile_hash: String,
    pub extra_env_blake3: String,
}

impl TestActionKey {
    /// Canonical, domain-separated, length-prefixed digest (`blake3:<64-hex>`).
    pub fn compute_key_digest(&self) -> String {
        let mut hasher = blake3::Hasher::new();
        feed(&mut hasher, TEST_ACTION_KEY_DOMAIN.as_bytes());
        feed(&mut hasher, self.test_binary_blake3.as_bytes());
        feed(&mut hasher, self.test_filter.as_bytes());
        feed(&mut hasher, &self.shard_index.to_le_bytes());
        feed(&mut hasher, &self.shard_total.to_le_bytes());
        feed(&mut hasher, self.sandbox_profile_hash.as_bytes());
        feed(&mut hasher, self.extra_env_blake3.as_bytes());
        format!("blake3:{}", hasher.finalize().to_hex())
    }
}

/// Digest (`blake3:<hex>`) of a sorted environment map.
pub fn compute_env_digest(env: &BTreeMap<String, String>) -> String {
    let mut hasher = blake3::Hasher::new();
    feed(&mut hasher, b"mantle.cas-test-env.v1");
    hasher.update(&(env.len() as u64).to_le_bytes());
    for (k, v) in env {
        feed(&mut hasher, k.as_bytes());
        feed(&mut hasher, v.as_bytes());
    }
    format!("blake3:{}", hasher.finalize().to_hex())
}

/// Outcome of one test case, as stored in the cache and report.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct CachedTestResult {
    pub key_digest: String,
    pub test_name: String,
    pub passed: bool,
    pub exit_code: i32,
    pub duration_ms: u64,
    pub stdout_tail: String,
    pub stderr_tail: String,
    pub retries_used: u32,
}

/// Everything needed to replay a flaky or failing test deterministically.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FlakeReplayBundle {
    /// Always [`FLAKE_REPLAY_SCHEMA`].
    pub schema: String,
    pub test_name: String,
    pub key_digest: String,
    pub seed: u64,
    pub sandbox_profile_hash: String,
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    pub failure_stdout: String,
    pub failure_stderr: String,
}

/// Content-addressed on-disk cache of passing test results.
#[derive(Clone, Debug)]
pub struct CasTestCache {
    pub cache_dir: PathBuf,
}

fn digest_file_stem(key_digest: &str) -> Result<String, RunError> {
    let hex = key_digest
        .strip_prefix("blake3:")
        .filter(|h| h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .ok_or_else(|| internal(format!("invalid key digest `{key_digest}`")))?;
    Ok(format!("blake3-{hex}"))
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), RunError> {
    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("tmp-{}-{n}", std::process::id()));
    fs::write(&tmp, bytes).map_err(|e| internal(format!("write {}: {e}", tmp.display())))?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        internal(format!("rename {}: {e}", path.display()))
    })
}

impl CasTestCache {
    pub fn new(cache_dir: impl Into<PathBuf>) -> Self {
        Self {
            cache_dir: cache_dir.into(),
        }
    }

    fn entry_path(&self, key_digest: &str) -> Result<PathBuf, RunError> {
        Ok(self.cache_dir.join(format!("{}.json", digest_file_stem(key_digest)?)))
    }

    /// Looks up `key_digest`. Missing, unreadable, corrupt, or mismatching
    /// entries are misses; only an invalid digest is an error.
    pub fn get(&self, key_digest: &str) -> Result<Option<CachedTestResult>, RunError> {
        let path = self.entry_path(key_digest)?;
        let Ok(bytes) = fs::read(&path) else {
            return Ok(None);
        };
        Ok(serde_json::from_slice::<CachedTestResult>(&bytes).ok().filter(|r| r.key_digest == key_digest))
    }

    /// Atomically stores `result` under its own `key_digest`.
    pub fn put(&self, result: &CachedTestResult) -> Result<(), RunError> {
        let path = self.entry_path(&result.key_digest)?;
        fs::create_dir_all(&self.cache_dir)
            .map_err(|e| internal(format!("create {}: {e}", self.cache_dir.display())))?;
        let json = serde_json::to_vec_pretty(result).map_err(|e| internal(format!("encode result: {e}")))?;
        write_atomic(&path, &json)
    }
}

/// One shard of test cases.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TestShard {
    pub shard_index: u32,
    pub shard_total: u32,
    pub cases: Vec<String>,
}

/// Deterministically distributes `cases` over `num_shards` shards.
///
/// Cases are sorted and dealt round-robin, so shard sizes differ by at most
/// one and the result is independent of input order. Always returns
/// `max(num_shards, 1)` shards (trailing shards may be empty).
pub fn shard_test_cases(cases: &[String], num_shards: usize) -> Vec<TestShard> {
    let total = num_shards.max(1);
    let total_u32 = u32::try_from(total).unwrap_or(u32::MAX);
    let mut sorted: Vec<&String> = cases.iter().collect();
    sorted.sort();
    let mut shards: Vec<TestShard> = (0..total)
        .map(|i| TestShard {
            shard_index: u32::try_from(i).unwrap_or(u32::MAX),
            shard_total: total_u32,
            cases: Vec::new(),
        })
        .collect();
    for (i, case) in sorted.into_iter().enumerate() {
        shards[i % total].cases.push(case.clone());
    }
    shards
}

/// A runnable test case.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CasTestCommand {
    /// Unique test name; also the `test_filter` of its key.
    pub test_name: String,
    pub argv: Vec<String>,
    pub cwd: PathBuf,
    /// `blake3:<hex>` of the test binary (or script) under test.
    pub test_binary_blake3: String,
    pub env: BTreeMap<String, String>,
}

/// Runner configuration.
#[derive(Clone, Debug)]
pub struct CasTestRunConfig {
    pub cache_dir: PathBuf,
    pub shards: usize,
    pub max_flake_retries: u32,
    pub sandbox_profile_hash: String,
    pub replay_bundle_dir: PathBuf,
}

/// Aggregate run report.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct CasTestRunReport {
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub cache_hits: usize,
    pub executed: usize,
    pub flaky_recovered: usize,
    pub replay_bundles: Vec<PathBuf>,
    pub elapsed_ms: u64,
    /// Results in the order of the input commands.
    pub results: Vec<CachedTestResult>,
}

fn tail(bytes: &[u8]) -> String {
    let start = bytes.len().saturating_sub(TAIL_BYTES);
    String::from_utf8_lossy(&bytes[start..]).into_owned()
}

struct Attempt {
    passed: bool,
    exit_code: i32,
    duration_ms: u64,
    stdout: String,
    stderr: String,
}

fn run_once(cmd: &CasTestCommand) -> Attempt {
    let started = Instant::now();
    let elapsed = |s: Instant| u64::try_from(s.elapsed().as_millis()).unwrap_or(u64::MAX);
    let Some((program, args)) = cmd.argv.split_first() else {
        return Attempt {
            passed: false,
            exit_code: -1,
            duration_ms: 0,
            stdout: String::new(),
            stderr: "empty argv".to_string(),
        };
    };
    match Command::new(program).args(args).current_dir(&cmd.cwd).envs(&cmd.env).output() {
        Ok(out) => Attempt {
            passed: out.status.success(),
            exit_code: out.status.code().unwrap_or(-1),
            duration_ms: elapsed(started),
            stdout: tail(&out.stdout),
            stderr: tail(&out.stderr),
        },
        Err(e) => Attempt {
            passed: false,
            exit_code: -1,
            duration_ms: elapsed(started),
            stdout: String::new(),
            stderr: format!("failed to spawn `{program}`: {e}"),
        },
    }
}

enum Outcome {
    CacheHit(CachedTestResult),
    Executed {
        result: CachedTestResult,
        /// Failure output of the attempt to record in a replay bundle, if any.
        failure: Option<(String, String)>,
    },
}

fn seed_from_digest(key_digest: &str) -> u64 {
    let hash = blake3::hash(key_digest.as_bytes());
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&hash.as_bytes()[..8]);
    u64::from_le_bytes(bytes)
}

fn run_case(
    cmd: &CasTestCommand,
    key: &TestActionKey,
    cache: &CasTestCache,
    max_retries: u32,
) -> Result<Outcome, RunError> {
    let digest = key.compute_key_digest();
    if let Some(hit) = cache.get(&digest)?
        && hit.passed
    {
        return Ok(Outcome::CacheHit(hit));
    }

    let mut first_failure: Option<(String, String)> = None;
    let mut retries = 0u32;
    loop {
        let attempt = run_once(cmd);
        if attempt.passed {
            let result = CachedTestResult {
                key_digest: digest,
                test_name: cmd.test_name.clone(),
                passed: true,
                exit_code: attempt.exit_code,
                duration_ms: attempt.duration_ms,
                stdout_tail: attempt.stdout,
                stderr_tail: attempt.stderr,
                retries_used: retries,
            };
            // Flaky passes are not cached: they must be re-proven next run.
            if retries == 0 {
                cache.put(&result)?;
            }
            return Ok(Outcome::Executed {
                result,
                failure: first_failure,
            });
        }
        let failure = (attempt.stdout.clone(), attempt.stderr.clone());
        if retries >= max_retries {
            let result = CachedTestResult {
                key_digest: digest,
                test_name: cmd.test_name.clone(),
                passed: false,
                exit_code: attempt.exit_code,
                duration_ms: attempt.duration_ms,
                stdout_tail: attempt.stdout,
                stderr_tail: attempt.stderr,
                retries_used: retries,
            };
            // Report the last failure for hard failures.
            return Ok(Outcome::Executed {
                result,
                failure: Some(failure),
            });
        }
        first_failure.get_or_insert(failure);
        retries += 1;
    }
}

fn sanitize_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(64)
        .collect();
    if cleaned.is_empty() {
        "test".to_string()
    } else {
        cleaned
    }
}

fn write_replay_bundle(
    dir: &Path,
    cmd: &CasTestCommand,
    result: &CachedTestResult,
    sandbox_profile_hash: &str,
    failure: (String, String),
) -> Result<PathBuf, RunError> {
    fs::create_dir_all(dir).map_err(|e| internal(format!("create {}: {e}", dir.display())))?;
    let bundle = FlakeReplayBundle {
        schema: FLAKE_REPLAY_SCHEMA.to_string(),
        test_name: cmd.test_name.clone(),
        key_digest: result.key_digest.clone(),
        seed: seed_from_digest(&result.key_digest),
        sandbox_profile_hash: sandbox_profile_hash.to_string(),
        argv: cmd.argv.clone(),
        cwd: cmd.cwd.clone(),
        failure_stdout: failure.0,
        failure_stderr: failure.1,
    };
    let hex = result.key_digest.strip_prefix("blake3:").unwrap_or(&result.key_digest);
    let short = &hex[..hex.len().min(16)];
    let path = dir.join(format!("{}-{short}.json", sanitize_name(&cmd.test_name)));
    let json = serde_json::to_vec_pretty(&bundle).map_err(|e| internal(format!("encode bundle: {e}")))?;
    write_atomic(&path, &json)?;
    Ok(path)
}

/// Shards `commands`, runs each shard (shards run concurrently, cases within a
/// shard sequentially), consulting the CAS cache first.
pub fn run_cas_sharded_test_commands(
    commands: &[CasTestCommand],
    config: &CasTestRunConfig,
) -> Result<CasTestRunReport, RunError> {
    let started = Instant::now();
    let mut seen = std::collections::BTreeSet::new();
    for cmd in commands {
        if !seen.insert(cmd.test_name.as_str()) {
            return Err(internal(format!("duplicate test name `{}`", cmd.test_name)));
        }
    }
    let by_name: BTreeMap<&str, usize> = commands.iter().enumerate().map(|(i, c)| (c.test_name.as_str(), i)).collect();
    let names: Vec<String> = commands.iter().map(|c| c.test_name.clone()).collect();
    let shards = shard_test_cases(&names, config.shards);
    let cache = CasTestCache::new(&config.cache_dir);

    type ShardOut = Result<Vec<(usize, Outcome)>, RunError>;
    let shard_outputs: Vec<ShardOut> = std::thread::scope(|scope| {
        let handles: Vec<_> = shards
            .iter()
            .filter(|s| !s.cases.is_empty())
            .map(|shard| {
                let cache = &cache;
                let by_name = &by_name;
                scope.spawn(move || -> ShardOut {
                    let mut out = Vec::with_capacity(shard.cases.len());
                    for case in &shard.cases {
                        let Some(&idx) = by_name.get(case.as_str()) else {
                            return Err(internal(format!("unknown shard case `{case}`")));
                        };
                        let cmd = &commands[idx];
                        let key = TestActionKey {
                            test_binary_blake3: cmd.test_binary_blake3.clone(),
                            test_filter: cmd.test_name.clone(),
                            shard_index: shard.shard_index,
                            shard_total: shard.shard_total,
                            sandbox_profile_hash: config.sandbox_profile_hash.clone(),
                            extra_env_blake3: compute_env_digest(&cmd.env),
                        };
                        out.push((idx, run_case(cmd, &key, cache, config.max_flake_retries)?));
                    }
                    Ok(out)
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap_or_else(|_| Err(internal("test shard thread panicked"))))
            .collect()
    });

    let mut slots: Vec<Option<Outcome>> = (0..commands.len()).map(|_| None).collect();
    for shard_out in shard_outputs {
        for (idx, outcome) in shard_out? {
            slots[idx] = Some(outcome);
        }
    }

    let mut report = CasTestRunReport {
        total: commands.len(),
        passed: 0,
        failed: 0,
        cache_hits: 0,
        executed: 0,
        flaky_recovered: 0,
        replay_bundles: Vec::new(),
        elapsed_ms: 0,
        results: Vec::with_capacity(commands.len()),
    };
    for (idx, slot) in slots.into_iter().enumerate() {
        let outcome = slot.ok_or_else(|| internal("test case missing from shard output"))?;
        match outcome {
            Outcome::CacheHit(result) => {
                report.cache_hits += 1;
                report.passed += 1;
                report.results.push(result);
            }
            Outcome::Executed { result, failure } => {
                report.executed += 1;
                if result.passed {
                    report.passed += 1;
                    if result.retries_used > 0 {
                        report.flaky_recovered += 1;
                    }
                } else {
                    report.failed += 1;
                }
                if let Some(failure) = failure {
                    let path = write_replay_bundle(
                        &config.replay_bundle_dir,
                        &commands[idx],
                        &result,
                        &config.sandbox_profile_hash,
                        failure,
                    )?;
                    report.replay_bundles.push(path);
                }
                report.results.push(result);
            }
        }
    }
    report.elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn script(dir: &Path, name: &str, body: &str) -> CasTestCommand {
        CasTestCommand {
            test_name: name.to_string(),
            argv: vec!["sh".to_string(), "-c".to_string(), body.to_string()],
            cwd: dir.to_path_buf(),
            test_binary_blake3: format!("blake3:{}", blake3::hash(body.as_bytes()).to_hex()),
            env: BTreeMap::new(),
        }
    }

    fn config(root: &Path, shards: usize, retries: u32, sandbox: &str) -> CasTestRunConfig {
        CasTestRunConfig {
            cache_dir: root.join("cache"),
            shards,
            max_flake_retries: retries,
            sandbox_profile_hash: sandbox.to_string(),
            replay_bundle_dir: root.join("replay"),
        }
    }

    fn sample_key() -> TestActionKey {
        TestActionKey {
            test_binary_blake3: "blake3:aa".to_string(),
            test_filter: "t".to_string(),
            shard_index: 1,
            shard_total: 4,
            sandbox_profile_hash: "blake3:bb".to_string(),
            extra_env_blake3: "blake3:cc".to_string(),
        }
    }

    #[test]
    fn key_digest_is_canonical_and_sensitive() {
        let key = sample_key();
        let d = key.compute_key_digest();
        assert_eq!(d, sample_key().compute_key_digest());
        assert!(d.starts_with("blake3:") && d.len() == 7 + 64);
        let mut variants = Vec::new();
        let mut k = sample_key();
        k.test_binary_blake3 = "x".into();
        variants.push(k);
        let mut k = sample_key();
        k.test_filter = "u".into();
        variants.push(k);
        let mut k = sample_key();
        k.shard_index = 2;
        variants.push(k);
        let mut k = sample_key();
        k.shard_total = 5;
        variants.push(k);
        let mut k = sample_key();
        k.sandbox_profile_hash = "x".into();
        variants.push(k);
        let mut k = sample_key();
        k.extra_env_blake3 = "x".into();
        variants.push(k);
        for v in variants {
            assert_ne!(v.compute_key_digest(), d);
        }
        // Length prefixing prevents field-boundary ambiguity.
        let mut a = sample_key();
        a.test_binary_blake3 = "ab".into();
        a.test_filter = "c".into();
        let mut b = sample_key();
        b.test_binary_blake3 = "a".into();
        b.test_filter = "bc".into();
        assert_ne!(a.compute_key_digest(), b.compute_key_digest());
    }

    #[test]
    fn cache_roundtrip_and_validation() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = CasTestCache::new(tmp.path().join("c"));
        let digest = sample_key().compute_key_digest();
        assert_eq!(cache.get(&digest).unwrap(), None);
        let result = CachedTestResult {
            key_digest: digest.clone(),
            test_name: "t".into(),
            passed: true,
            exit_code: 0,
            duration_ms: 3,
            stdout_tail: "o".into(),
            stderr_tail: "e".into(),
            retries_used: 0,
        };
        cache.put(&result).unwrap();
        assert_eq!(cache.get(&digest).unwrap(), Some(result.clone()));
        assert!(cache.get("not-a-digest").is_err());
        assert!(cache.get("blake3:../../etc/passwd").is_err());
        // Corrupt entry is a miss.
        fs::write(cache.entry_path(&digest).unwrap(), b"{garbage").unwrap();
        assert_eq!(cache.get(&digest).unwrap(), None);
        // No stray temp files remain.
        let leftovers = fs::read_dir(&cache.cache_dir)
            .unwrap()
            .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().contains("tmp-"))
            .count();
        assert_eq!(leftovers, 0);
    }

    #[test]
    fn sharding_is_deterministic_and_balanced() {
        let cases: Vec<String> = ["e", "b", "d", "a", "c", "f", "g"].iter().map(|s| s.to_string()).collect();
        let mut reversed = cases.clone();
        reversed.reverse();
        let shards = shard_test_cases(&cases, 3);
        assert_eq!(shards, shard_test_cases(&reversed, 3));
        assert_eq!(shards.len(), 3);
        let sizes: Vec<usize> = shards.iter().map(|s| s.cases.len()).collect();
        assert_eq!(sizes, vec![3, 2, 2]);
        assert!(shards.iter().all(|s| s.shard_total == 3));
        assert_eq!(shards[0].cases, vec!["a", "d", "g"]);
        let mut all: Vec<String> = shards.iter().flat_map(|s| s.cases.clone()).collect();
        all.sort();
        assert_eq!(all, vec!["a", "b", "c", "d", "e", "f", "g"]);
        assert_eq!(shard_test_cases(&cases, 0).len(), 1);
        let many = shard_test_cases(&cases[..2], 5);
        assert_eq!(many.len(), 5);
        assert!(many[4].cases.is_empty());
    }

    #[test]
    fn cold_run_executes_warm_run_hits_cache_and_sandbox_change_invalidates() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let commands: Vec<CasTestCommand> =
            (0..5).map(|i| script(root, &format!("t{i}"), &format!("echo ok-{i}"))).collect();

        let cold = run_cas_sharded_test_commands(&commands, &config(root, 2, 0, "blake3:sb1")).unwrap();
        assert_eq!((cold.total, cold.passed, cold.failed), (5, 5, 0));
        assert_eq!((cold.executed, cold.cache_hits), (5, 0));
        assert!(cold.replay_bundles.is_empty());
        assert_eq!(cold.results[3].test_name, "t3");
        assert!(cold.results[3].stdout_tail.contains("ok-3"));

        let warm = run_cas_sharded_test_commands(&commands, &config(root, 2, 0, "blake3:sb1")).unwrap();
        assert_eq!((warm.executed, warm.cache_hits, warm.passed), (0, 5, 5));
        assert_eq!(warm.results, cold.results);

        let changed = run_cas_sharded_test_commands(&commands, &config(root, 2, 0, "blake3:sb2")).unwrap();
        assert_eq!((changed.executed, changed.cache_hits), (5, 0));

        // A different shard count changes shard coordinates, hence keys.
        let reshard = run_cas_sharded_test_commands(&commands, &config(root, 3, 0, "blake3:sb1")).unwrap();
        assert_eq!(reshard.executed, 5);

        // Environment participates in the key.
        let mut env_cmds = commands.clone();
        env_cmds[0].env.insert("K".into(), "V".into());
        let env_run = run_cas_sharded_test_commands(&env_cmds, &config(root, 2, 0, "blake3:sb1")).unwrap();
        assert_eq!(env_run.executed, 1);
        assert_eq!(env_run.cache_hits, 4);
    }

    #[test]
    fn failing_test_is_not_cached_and_emits_replay_bundle() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let commands = vec![
            script(root, "good", "exit 0"),
            script(root, "bad", "echo boom-out; echo boom-err >&2; exit 7"),
        ];
        let cfg = config(root, 1, 2, "blake3:sb");
        let run = run_cas_sharded_test_commands(&commands, &cfg).unwrap();
        assert_eq!((run.passed, run.failed, run.flaky_recovered), (1, 1, 0));
        let bad = &run.results[1];
        assert!(!bad.passed);
        assert_eq!((bad.exit_code, bad.retries_used), (7, 2));
        assert_eq!(run.replay_bundles.len(), 1);
        let bundle: FlakeReplayBundle = serde_json::from_slice(&fs::read(&run.replay_bundles[0]).unwrap()).unwrap();
        assert_eq!(bundle.schema, "mantle.flake-replay.v1");
        assert_eq!(bundle.test_name, "bad");
        assert_eq!(bundle.key_digest, bad.key_digest);
        assert!(bundle.failure_stdout.contains("boom-out"));
        assert!(bundle.failure_stderr.contains("boom-err"));
        assert_eq!(bundle.sandbox_profile_hash, "blake3:sb");

        // Second run: good is cached, bad re-executes; bundle is byte-identical.
        let before = fs::read(&run.replay_bundles[0]).unwrap();
        let again = run_cas_sharded_test_commands(&commands, &cfg).unwrap();
        assert_eq!((again.cache_hits, again.executed, again.failed), (1, 1, 1));
        assert_eq!(fs::read(&again.replay_bundles[0]).unwrap(), before);
    }

    #[test]
    fn flaky_script_recovers_and_emits_valid_replay_bundle() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let marker = root.join("marker");
        let body = format!(
            "if [ -e '{m}' ]; then echo pass; exit 0; else touch '{m}'; echo first-fail-out; echo first-fail-err >&2; exit 1; fi",
            m = marker.display()
        );
        let commands = vec![script(root, "flaky::case", &body)];
        let cfg = config(root, 1, 3, "blake3:sb");
        let run = run_cas_sharded_test_commands(&commands, &cfg).unwrap();
        assert_eq!(run.flaky_recovered, 1);
        assert_eq!((run.passed, run.failed, run.executed), (1, 0, 1));
        assert_eq!(run.results[0].retries_used, 1);
        assert_eq!(run.replay_bundles.len(), 1);
        let bundle: FlakeReplayBundle = serde_json::from_slice(&fs::read(&run.replay_bundles[0]).unwrap()).unwrap();
        assert_eq!(bundle.schema, FLAKE_REPLAY_SCHEMA);
        assert_eq!(bundle.test_name, "flaky::case");
        assert_eq!(bundle.argv, commands[0].argv);
        assert_eq!(bundle.cwd, root);
        assert_eq!(bundle.seed, seed_from_digest(&bundle.key_digest));
        assert!(bundle.failure_stdout.contains("first-fail-out"));
        assert!(bundle.failure_stderr.contains("first-fail-err"));
        assert!(run.replay_bundles[0].file_name().unwrap().to_string_lossy().starts_with("flaky__case-"));

        // A flaky pass is not cached, so the next run re-executes (and now passes first try).
        let next = run_cas_sharded_test_commands(&commands, &cfg).unwrap();
        assert_eq!((next.executed, next.cache_hits, next.flaky_recovered), (1, 0, 0));
        // Clean pass is cached after that.
        let last = run_cas_sharded_test_commands(&commands, &cfg).unwrap();
        assert_eq!((last.executed, last.cache_hits), (0, 1));
    }

    #[test]
    fn rejects_duplicate_names_and_handles_bad_commands() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let dup = vec![script(root, "a", "true"), script(root, "a", "true")];
        assert!(run_cas_sharded_test_commands(&dup, &config(root, 1, 0, "s")).is_err());

        let mut missing = script(root, "m", "true");
        missing.argv = vec!["/nonexistent/binary-xyz".to_string()];
        let mut empty = script(root, "e", "true");
        empty.argv.clear();
        let run = run_cas_sharded_test_commands(&[missing, empty], &config(root, 2, 0, "s")).unwrap();
        assert_eq!((run.failed, run.passed), (2, 0));
        assert_eq!(run.replay_bundles.len(), 2);

        let none = run_cas_sharded_test_commands(&[], &config(root, 4, 0, "s")).unwrap();
        assert_eq!(none.total, 0);
    }
}
