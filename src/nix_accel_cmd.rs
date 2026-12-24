//! Imperative shells for Mantle's 3 Nix-gap accelerators, governed by the
//! single-source Verus `--no-cheating` formally verified state machines in
//! `crunch_rust_cache_core::nix_accel`:
//! 1. Content-addressed Nix-eval cache (`eval_nix_cached`, local + Aspen LAN QUIC + `fast-daemon`).
//! 2. Transparent `cache.nixos.org` -> Aspen LAN QUIC pull-through
//!    (`pull_through_nix_cache_to_aspen`).
//! 3. Automatic cold-flake `direnv` / devShell locking (`ensure_cold_flake_devshell_autolock`).

use std::fs;
use std::io::Read as _;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use crunch_rust_cache_core::cas_http::CasObjectId;
use crunch_rust_cache_core::cas_http::MAX_CAS_OBJECT_BYTES;
use crunch_rust_cache_core::nix_accel::DevShellAutoLockAction;
use crunch_rust_cache_core::nix_accel::DevShellLockFingerprint;
use crunch_rust_cache_core::nix_accel::EvalCacheAction;
use crunch_rust_cache_core::nix_accel::EvalCacheIndex;
use crunch_rust_cache_core::nix_accel::EvalCacheKey;
use crunch_rust_cache_core::nix_accel::EvalInsertOutcome;
use crunch_rust_cache_core::nix_accel::MAX_EVAL_CACHE_ENTRIES;
use crunch_rust_cache_core::nix_accel::PullThroughAction;
use crunch_rust_cache_core::nix_accel::PullThroughFacts;
use crunch_rust_cache_core::nix_accel::decide_devshell_autolock;
use crunch_rust_cache_core::nix_accel::decide_eval_cache_action;
use crunch_rust_cache_core::nix_accel::decide_pull_through_action;
use crunch_rust_cache_core::sealed_store_hash::NixStoreHash32;
use nix_compat::narinfo::NarInfo;
use serde::Deserialize;
use serde::Serialize;

use crate::errors::RunError;
use crate::flake_devshell_bridge::FlakeDevShellLock;
use crate::flake_devshell_bridge::devshell_lock_path;
use crate::flake_devshell_bridge::import_from_nix_print_dev_env_json;
use crate::flake_devshell_bridge::load_devshell_lock;
use crate::flake_devshell_bridge::write_devshell_lock;
use crate::nix_onramp_cmd::find_upstream_binary_excluding_shims;
use crate::rust_cache_cas_cmd::RankedCasSession;

pub(crate) const DEFAULT_UPSTREAM_NIX_CACHE: &str = "https://cache.nixos.org";
const DEFAULT_NIXOS_TRUSTED_KEY: &str = "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=";
const MAX_EVAL_SCAN_NIX_FILES: usize = 2048;
const EVAL_INPUT_HASH_CHUNK_BYTES: usize = 64 * 1024;
const MAX_NARINFO_BYTES: u64 = 64 * 1024;
const HTTP_TIMEOUT_SECS: u64 = 20;

fn split_hash_u128(hash: &blake3::Hash) -> (u128, u128) {
    let bytes = hash.as_bytes();
    let mut hi = [0_u8; 16];
    let mut lo = [0_u8; 16];
    hi.copy_from_slice(&bytes[..16]);
    lo.copy_from_slice(&bytes[16..]);
    (u128::from_be_bytes(hi), u128::from_be_bytes(lo))
}

fn xdg_cache_root() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_CACHE_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("mantle");
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home).join(".cache").join("mantle");
    }
    PathBuf::from("/tmp/mantle-cache")
}

fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> Result<(), RunError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| RunError::Internal(format!("creating cache dir {}: {err}", parent.display())))?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    {
        let mut f = fs::File::create(&tmp)
            .map_err(|err| RunError::Internal(format!("creating temp file {}: {err}", tmp.display())))?;
        f.write_all(bytes)
            .map_err(|err| RunError::Internal(format!("writing temp file {}: {err}", tmp.display())))?;
        f.sync_all()
            .map_err(|err| RunError::Internal(format!("syncing temp file {}: {err}", tmp.display())))?;
    }
    fs::rename(&tmp, path).map_err(|err| {
        let _ = fs::remove_file(&tmp);
        RunError::Internal(format!("renaming {} -> {}: {err}", tmp.display(), path.display()))
    })
}

// ---------------------------------------------------------------------------
// Gap 1: Content-Addressed Nix-Eval Cache (Local + Aspen LAN QUIC + Daemon)
// ---------------------------------------------------------------------------

/// In-memory LRU Nix-eval cache synchronized 1:1 with the Verus-verified [`EvalCacheIndex`].
pub(crate) struct InMemoryEvalCache {
    index: Option<EvalCacheIndex>,
    payloads: Vec<Vec<u8>>,
}

impl InMemoryEvalCache {
    pub(crate) fn new() -> Self {
        Self {
            index: Some(EvalCacheIndex::new(MAX_EVAL_CACHE_ENTRIES)),
            payloads: Vec::new(),
        }
    }

    pub(crate) fn get(&mut self, key: EvalCacheKey) -> Option<Vec<u8>> {
        let index = self.index.take().expect("eval cache index present");
        let (next_index, hit) = index.lookup_and_touch(key);
        self.index = Some(next_index);
        hit.map(|idx| self.payloads[idx].clone())
    }

    pub(crate) fn put(&mut self, key: EvalCacheKey, stdout: Vec<u8>) {
        let digest = blake3::hash(&stdout);
        let (d_hi, d_lo) = split_hash_u128(&digest);
        let index = self.index.take().expect("eval cache index present");
        let (next_index, outcome) = index.insert_or_replace(key, d_hi, d_lo);
        self.index = Some(next_index);
        match outcome {
            EvalInsertOutcome::Inserted { slot_idx } => {
                debug_assert_eq!(slot_idx, self.payloads.len());
                self.payloads.push(stdout);
            }
            EvalInsertOutcome::Replaced { slot_idx } | EvalInsertOutcome::EvictedLruAndInserted { slot_idx } => {
                self.payloads[slot_idx] = stdout;
            }
        }
        debug_assert_eq!(self.payloads.len(), self.index.as_ref().map_or(0, EvalCacheIndex::len));
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct DiskEvalCacheEnvelope {
    schema: String,
    key_hex: String,
    stdout_blake3: String,
    stdout_text: String,
    #[serde(default)]
    aspen_object_id: Option<String>,
}

#[derive(Debug)]
pub(crate) struct NixEvalCacheResult {
    pub(crate) exit_code: i32,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
}

fn hash_bounded_file(hasher: &mut blake3::Hasher, tag: &str, path: &Path) {
    hasher.update(tag.as_bytes());
    hasher.update(&[0]);
    if let Ok(mut file) = fs::File::open(path) {
        let mut file_hasher = blake3::Hasher::new();
        let mut chunk = [0_u8; EVAL_INPUT_HASH_CHUNK_BYTES];
        let mut total_bytes: u64 = 0;
        loop {
            match file.read(&mut chunk) {
                Ok(0) => {
                    hasher.update(&total_bytes.to_le_bytes());
                    hasher.update(file_hasher.finalize().as_bytes());
                    return;
                }
                Ok(n) => {
                    total_bytes = total_bytes.saturating_add(n as u64);
                    file_hasher.update(&chunk[..n]);
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }
    hasher.update(&[0xFF]);
}

fn collect_nix_files_sorted(root: &Path, out: &mut Vec<PathBuf>, depth: usize) {
    if depth > 6 || out.len() >= MAX_EVAL_SCAN_NIX_FILES {
        return;
    }
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries.filter_map(Result::ok).map(|e| e.path()).collect();
    children.sort();
    for path in children {
        if out.len() >= MAX_EVAL_SCAN_NIX_FILES {
            break;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if matches!(name, ".git" | "target" | ".direnv" | ".mantle" | "result" | "node_modules") {
            continue;
        }
        if path.is_dir() {
            collect_nix_files_sorted(&path, out, depth + 1);
        } else if name.ends_with(".nix") || name == "flake.lock" {
            out.push(path);
        }
    }
}

fn compute_nix_eval_cache_key(cwd: &Path, args: &[String]) -> (EvalCacheKey, String) {
    let mut inputs_hasher = blake3::Hasher::new();
    inputs_hasher.update(b"mantle.nix-eval-inputs.v1\0");

    let mut hashed_any_dir = false;
    let mut i = 0usize;
    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--file" || arg == "-f" {
            if let Some(file_arg) = args.get(i + 1) {
                let p = if Path::new(file_arg).is_absolute() {
                    PathBuf::from(file_arg)
                } else {
                    cwd.join(file_arg)
                };
                hash_bounded_file(&mut inputs_hasher, file_arg, &p);
                hashed_any_dir = true;
            }
            i += 2;
            continue;
        }
        if arg == "--expr" || arg == "--apply" || arg == "--extra-experimental-features" || arg == "--store" {
            i += 2;
            continue;
        }
        if arg == "--option" {
            i += 3;
            continue;
        }
        if !arg.starts_with('-') {
            let flake_part = arg.split('#').next().unwrap_or(arg);
            let stripped = flake_part.strip_prefix("path:").unwrap_or(flake_part);
            if stripped.starts_with("/nix/store/") {
                // Immutable content-addressed store path: path string itself uniquely identifies contents.
                inputs_hasher.update(b"store:");
                inputs_hasher.update(stripped.as_bytes());
                inputs_hasher.update(&[0]);
                hashed_any_dir = true;
            } else if stripped == "." || stripped.starts_with("./") || stripped.starts_with('/') {
                let dir = if Path::new(stripped).is_absolute() {
                    PathBuf::from(stripped)
                } else {
                    cwd.join(stripped)
                };
                if dir.is_dir() {
                    let mut files = Vec::new();
                    collect_nix_files_sorted(&dir, &mut files, 0);
                    for file in files {
                        let rel = file.strip_prefix(&dir).unwrap_or(&file).to_string_lossy().into_owned();
                        hash_bounded_file(&mut inputs_hasher, &rel, &file);
                    }
                    hashed_any_dir = true;
                }
            } else {
                inputs_hasher.update(b"ref:");
                inputs_hasher.update(flake_part.as_bytes());
                inputs_hasher.update(&[0]);
            }
        }
        i += 1;
    }

    if !hashed_any_dir && (cwd.join("flake.nix").is_file() || cwd.join("flake.lock").is_file()) {
        hash_bounded_file(&mut inputs_hasher, "flake.nix", &cwd.join("flake.nix"));
        hash_bounded_file(&mut inputs_hasher, "flake.lock", &cwd.join("flake.lock"));
    }

    let inputs_hash = inputs_hasher.finalize();

    let mut expr_hasher = blake3::Hasher::new();
    expr_hasher.update(b"mantle.nix-eval-args.v1\0");
    expr_hasher.update(crate::shell_cmd::current_host_system().as_bytes());
    expr_hasher.update(&[0]);
    for arg in args {
        expr_hasher.update(arg.as_bytes());
        expr_hasher.update(&[0]);
    }
    let expr_hash = expr_hasher.finalize();

    let (i_hi, i_lo) = split_hash_u128(&inputs_hash);
    let (e_hi, e_lo) = split_hash_u128(&expr_hash);
    let key = EvalCacheKey::new(i_hi, i_lo, e_hi, e_lo);

    let mut combined = blake3::Hasher::new();
    combined.update(inputs_hash.as_bytes());
    combined.update(expr_hash.as_bytes());
    let key_hex = combined.finalize().to_hex().to_string();
    (key, key_hex)
}

/// Content-addressed Nix-eval accelerator governed by Verus-verified `EvalCacheIndex`
/// and `decide_eval_cache_action`.
pub(crate) fn eval_nix_cached(
    cwd: &Path,
    args: &[String],
    mem_cache: Option<&Mutex<InMemoryEvalCache>>,
    cas_session: Option<&RankedCasSession>,
) -> Result<NixEvalCacheResult, RunError> {
    let is_impure = args.iter().any(|a| a == "--impure");
    let (key, key_hex) = compute_nix_eval_cache_key(cwd, args);

    // Fast path 1a: in-memory daemon LRU hit (<0.1 ms).
    if !is_impure
        && let Some(mc) = mem_cache
        && let Ok(mut guard) = mc.lock()
        && let Some(bytes) = guard.get(key)
    {
        return Ok(NixEvalCacheResult {
            exit_code: 0,
            stdout: bytes,
            stderr: Vec::new(),
        });
    }

    let cache_dir = xdg_cache_root().join("nix-eval-cache");
    let cache_path = cache_dir.join(format!("{key_hex}.json"));

    let mut local_hit = false;
    let mut local_digest_ok = false;
    let mut local_stdout: Option<Vec<u8>> = None;
    let mut aspen_ptr: Option<String> = None;

    if !is_impure && let Ok(raw) = fs::read(&cache_path) {
        if let Ok(env) = serde_json::from_slice::<DiskEvalCacheEnvelope>(&raw) {
            aspen_ptr = env.aspen_object_id.clone();
            let bytes = env.stdout_text.into_bytes();
            let actual = blake3::hash(&bytes).to_hex().to_string();
            local_hit = true;
            local_digest_ok = actual == env.stdout_blake3;
            if local_digest_ok {
                local_stdout = Some(bytes);
            }
        }
    }

    let mut aspen_hit = false;
    let mut aspen_digest_ok = false;
    let mut aspen_stdout: Option<Vec<u8>> = None;
    if !is_impure
        && !(local_hit && local_digest_ok)
        && let (Some(session), Some(obj_hex)) = (cas_session, aspen_ptr.as_deref())
        && let Ok(obj_id) = CasObjectId::parse(obj_hex)
        && let Ok((_peer, bytes)) = session.fetch_object(&obj_id)
    {
        aspen_hit = true;
        aspen_digest_ok = blake3::hash(&bytes).to_hex().as_str() == obj_id.as_str();
        if aspen_digest_ok {
            aspen_stdout = Some(bytes);
        }
    }

    let action = if is_impure {
        EvalCacheAction::EvaluateAndPublish
    } else {
        decide_eval_cache_action(local_hit, local_digest_ok, aspen_hit, aspen_digest_ok)
    };

    match action {
        EvalCacheAction::ServeLocal => {
            let stdout = local_stdout.unwrap_or_default();
            if let Some(mc) = mem_cache
                && let Ok(mut guard) = mc.lock()
            {
                guard.put(key, stdout.clone());
            }
            Ok(NixEvalCacheResult {
                exit_code: 0,
                stdout,
                stderr: Vec::new(),
            })
        }
        EvalCacheAction::ServeFromAspenAndSaveLocal => {
            let stdout = aspen_stdout.unwrap_or_default();
            if let Ok(text) = String::from_utf8(stdout.clone()) {
                let digest = blake3::hash(&stdout).to_hex().to_string();
                let env = DiskEvalCacheEnvelope {
                    schema: "mantle.nix-eval-cache.v1".to_string(),
                    key_hex,
                    stdout_blake3: digest,
                    stdout_text: text,
                    aspen_object_id: aspen_ptr,
                };
                if let Ok(encoded) = serde_json::to_vec(&env) {
                    let _ = atomic_write_bytes(&cache_path, &encoded);
                }
            }
            if let Some(mc) = mem_cache
                && let Ok(mut guard) = mc.lock()
            {
                guard.put(key, stdout.clone());
            }
            Ok(NixEvalCacheResult {
                exit_code: 0,
                stdout,
                stderr: Vec::new(),
            })
        }
        EvalCacheAction::EvaluateAndPublish => {
            let nix_bin = find_upstream_binary_excluding_shims("nix")
                .ok_or_else(|| RunError::Internal("upstream `nix` binary not found in PATH".to_string()))?;
            let output = Command::new(&nix_bin)
                .arg("--extra-experimental-features")
                .arg("nix-command flakes")
                .arg("eval")
                .args(args)
                .current_dir(cwd)
                .output()
                .map_err(|err| RunError::Internal(format!("spawning {} eval: {err}", nix_bin.display())))?;
            let exit_code = output.status.code().unwrap_or(1);
            if exit_code == 0 && !is_impure {
                let digest = blake3::hash(&output.stdout).to_hex().to_string();
                let mut published_obj: Option<String> = None;
                if let Some(session) = cas_session
                    && output.stdout.len() <= MAX_CAS_OBJECT_BYTES
                    && let Ok(obj_id) = CasObjectId::parse(&digest)
                    && session.push_object(&obj_id, &output.stdout).is_ok()
                {
                    published_obj = Some(digest.clone());
                }
                if let Ok(text) = String::from_utf8(output.stdout.clone()) {
                    let env = DiskEvalCacheEnvelope {
                        schema: "mantle.nix-eval-cache.v1".to_string(),
                        key_hex,
                        stdout_blake3: digest,
                        stdout_text: text,
                        aspen_object_id: published_obj,
                    };
                    if let Ok(encoded) = serde_json::to_vec(&env) {
                        let _ = atomic_write_bytes(&cache_path, &encoded);
                    }
                }
                if let Some(mc) = mem_cache
                    && let Ok(mut guard) = mc.lock()
                {
                    guard.put(key, output.stdout.clone());
                }
            }
            Ok(NixEvalCacheResult {
                exit_code,
                stdout: output.stdout,
                stderr: output.stderr,
            })
        }
    }
}

// ---------------------------------------------------------------------------
// Gap 2: Transparent `cache.nixos.org` -> Aspen LAN QUIC Pull-Through
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, Deserialize)]
struct PullThroughIndexRecord {
    schema: String,
    store_hash: String,
    store_path: String,
    nar_sha256_hex: String,
    blake3_object_id: String,
    nar_bytes: usize,
    #[serde(default)]
    pub(crate) narinfo_raw: Option<String>,
    #[serde(default)]
    pub(crate) sig_line: Option<String>,
}

#[derive(Debug, Serialize)]
pub(crate) struct PullThroughSummary {
    pub(crate) status: &'static str,
    pub(crate) tier: &'static str,
    pub(crate) store_hash: String,
    pub(crate) store_path: String,
    pub(crate) blake3_object_id: Option<String>,
    pub(crate) nar_sha256_hex: Option<String>,
    #[serde(skip_serializing)]
    pub(crate) narinfo_raw: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) sig_line: Option<String>,
    pub(crate) peer: Option<String>,
    pub(crate) bytes: usize,
    pub(crate) elapsed_ms: f64,
}

mod verified_nar {
    use crunch_rust_cache_core::cas_http::MAX_CAS_OBJECT_BYTES;
    use crunch_rust_cache_core::sealed_store_hash::NixStoreHash32;
    use nix_compat::narinfo::NarInfo;
    use nix_compat::narinfo::VerifyingKey;
    use sha2::Digest as _;
    use sha2::Sha256;

    use super::DEFAULT_NIXOS_TRUSTED_KEY;
    use crate::errors::RunError;

    /// Sealed, non-cloneable witness proving `nar_bytes` match a signed,
    /// size-bounded, SHA-256-verified `.narinfo` bound to `store_hash`.
    pub(super) struct VerifiedNarPayload {
        store_hash: NixStoreHash32,
        store_path: String,
        nar_sha256_hex: String,
        nar_bytes: Vec<u8>,
        narinfo_raw: String,
        sig_line: Option<String>,
    }

    impl VerifiedNarPayload {
        pub(super) fn verify_against_narinfo(
            store_hash: NixStoreHash32,
            narinfo_raw: &str,
            nar_bytes: Vec<u8>,
        ) -> Result<Self, RunError> {
            if nar_bytes.len() > MAX_CAS_OBJECT_BYTES {
                return Err(RunError::Build("NAR payload exceeds MAX_CAS_OBJECT_BYTES".to_string()));
            }
            let narinfo = NarInfo::parse(narinfo_raw)
                .map_err(|err| RunError::Build(format!("invalid narinfo for {store_hash}: {err}")))?;
            let trusted_vk = VerifyingKey::parse(DEFAULT_NIXOS_TRUSTED_KEY)
                .map_err(|err| RunError::Internal(format!("invalid cache.nixos.org key: {err}")))?;
            let fp = narinfo.fingerprint();
            let verified_sig = narinfo
                .signatures
                .iter()
                .find(|sig| trusted_vk.verify(&fp, sig))
                .ok_or_else(|| RunError::Build(format!("untrusted narinfo signature for {store_hash}")))?;

            let actual_sha256: [u8; 32] = Sha256::digest(&nar_bytes).into();
            if narinfo.nar_hash != actual_sha256 {
                return Err(RunError::Build(format!("NAR SHA-256 mismatch for {store_hash}")));
            }
            if usize::try_from(narinfo.nar_size).ok() != Some(nar_bytes.len()) {
                return Err(RunError::Build(format!("NAR size mismatch for {store_hash}")));
            }
            let store_path = format!("/nix/store/{}", narinfo.store_path);
            let expected_prefix = format!("/nix/store/{store_hash}-");
            if !store_path.starts_with(&expected_prefix) {
                return Err(RunError::Build(format!(
                    "narinfo store path '{store_path}' does not match store hash '{store_hash}'"
                )));
            }

            let nar_sha256_hex = data_encoding::HEXLOWER.encode(&actual_sha256);
            Ok(Self {
                store_hash,
                store_path,
                nar_sha256_hex,
                nar_bytes,
                narinfo_raw: narinfo_raw.to_string(),
                sig_line: Some(format!("Sig: {verified_sig}")),
            })
        }

        pub(super) fn store_hash(&self) -> &NixStoreHash32 {
            &self.store_hash
        }

        pub(super) fn store_path(&self) -> &str {
            &self.store_path
        }

        pub(super) fn nar_sha256_hex(&self) -> &str {
            &self.nar_sha256_hex
        }

        pub(super) fn nar_bytes(&self) -> &[u8] {
            &self.nar_bytes
        }

        pub(super) fn narinfo_raw(&self) -> &str {
            &self.narinfo_raw
        }

        pub(super) fn sig_line(&self) -> Option<&str> {
            self.sig_line.as_deref()
        }
    }
}

fn extract_nix_store_hash(raw: &str) -> Result<NixStoreHash32, RunError> {
    NixStoreHash32::parse_from_store_ref(raw).ok_or_else(|| {
        RunError::Build(format!(
            "invalid Nix store hash '{raw}': expected 32-char nixbase32 digest or /nix/store/<32-char>-<name>"
        ))
    })
}

fn find_local_nix_store_path(store_hash: &NixStoreHash32) -> Option<PathBuf> {
    let prefix = format!("{store_hash}-");
    let entries = fs::read_dir("/nix/store").ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with(&prefix) {
            return Some(entry.path());
        }
    }
    None
}

fn build_pull_through_http_agent() -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_secs(HTTP_TIMEOUT_SECS)))
        .timeout_connect(Some(Duration::from_secs(10)))
        .http_status_as_error(false)
        .max_redirects(2)
        .build()
        .new_agent()
}

fn fetch_bounded_bytes(agent: &ureq::Agent, url: &str, max_bytes: u64) -> Result<Option<Vec<u8>>, RunError> {
    let response = agent
        .get(url)
        .header("user-agent", "mantle-pull-through/0.1")
        .call()
        .map_err(|err| RunError::Build(format!("HTTP GET {url}: {err}")))?;
    let status = response.status().as_u16();
    if status == 404 || status == 403 {
        return Ok(None);
    }
    if status != 200 {
        return Err(RunError::Build(format!("HTTP GET {url} returned status {status}")));
    }
    let mut body = Vec::new();
    response
        .into_body()
        .with_config()
        .limit(max_bytes.saturating_add(1))
        .reader()
        .read_to_end(&mut body)
        .map_err(|err| RunError::Build(format!("reading HTTP body from {url}: {err}")))?;
    if u64::try_from(body.len()).unwrap_or(u64::MAX) > max_bytes {
        return Err(RunError::Build(format!("HTTP body from {url} exceeded {max_bytes} byte limit")));
    }
    Ok(Some(body))
}

fn decompress_nar(compression: Option<&str>, compressed: &[u8]) -> Result<Vec<u8>, RunError> {
    let max = u64::try_from(MAX_CAS_OBJECT_BYTES).unwrap_or(u64::MAX);
    let mut out = Vec::new();
    match compression.unwrap_or("none") {
        "none" | "" => {
            if compressed.len() > MAX_CAS_OBJECT_BYTES {
                return Err(RunError::Build("uncompressed NAR exceeds CAS bound".to_string()));
            }
            out.extend_from_slice(compressed);
        }
        "xz" => {
            let mut dec = xz2::read::XzDecoder::new(compressed).take(max.saturating_add(1));
            dec.read_to_end(&mut out).map_err(|err| RunError::Build(format!("decompressing xz NAR: {err}")))?;
        }
        "zstd" => {
            let mut dec = zstd::stream::read::Decoder::new(compressed)
                .map_err(|err| RunError::Build(format!("init zstd NAR decoder: {err}")))?
                .take(max.saturating_add(1));
            dec.read_to_end(&mut out).map_err(|err| RunError::Build(format!("decompressing zstd NAR: {err}")))?;
        }
        other => {
            return Err(RunError::Build(format!("unsupported upstream NAR compression '{other}'")));
        }
    }
    if out.len() > MAX_CAS_OBJECT_BYTES {
        return Err(RunError::Build("decompressed NAR exceeds MAX_CAS_OBJECT_BYTES".to_string()));
    }
    Ok(out)
}

/// Transparent `cache.nixos.org` -> Aspen LAN QUIC CAS pull-through governed by the
/// Verus-verified `decide_pull_through_action` security state machine.
pub(crate) fn pull_through_nix_cache_to_aspen(
    store_path_or_hash: &str,
    upstream_url: &str,
    peers: &Path,
    host: &str,
    out_nar: Option<&Path>,
    skip_local_store: bool,
    existing_session: Option<&RankedCasSession>,
) -> Result<PullThroughSummary, RunError> {
    let started = Instant::now();
    let store_hash = extract_nix_store_hash(store_path_or_hash)?;

    let local_store_path = if skip_local_store {
        None
    } else {
        find_local_nix_store_path(&store_hash)
    };
    let local_present = local_store_path.is_some();

    let owned_session: Option<RankedCasSession> = if !local_present && existing_session.is_none() {
        Some(RankedCasSession::open(peers, host, Some("rust-cache"))?)
    } else {
        None
    };
    let session_ref = existing_session.or(owned_session.as_ref());

    let idx_dir = xdg_cache_root().join("pull-through-index");
    let idx_path = idx_dir.join(format!("{store_hash}.json"));
    let mut idx_rec =
        fs::read(&idx_path).ok().and_then(|raw| serde_json::from_slice::<PullThroughIndexRecord>(&raw).ok());
    let mut peer_idx_raw: Option<Vec<u8>> = None;
    if idx_rec.as_ref().is_none_or(|r| r.narinfo_raw.is_none())
        && !local_present
        && let Some(session) = session_ref
        && let Some((_peer, raw)) =
            session.get_keyed_json(crunch_rust_cache_core::cas_http::CasKeyedNamespace::Narinfo, store_hash.as_str())
        && let Ok(remote_rec) = serde_json::from_slice::<PullThroughIndexRecord>(&raw)
    {
        peer_idx_raw = Some(raw);
        idx_rec = Some(remote_rec);
    }

    let mut aspen_hit = false;
    let mut aspen_blake3_ok = false;
    let mut aspen_verified: Option<verified_nar::VerifiedNarPayload> = None;
    let mut aspen_peer: Option<String> = None;
    let mut size_within_bound = true;

    if !local_present
        && let (Some(session), Some(rec)) = (session_ref, idx_rec.as_ref())
        && rec.store_hash == store_hash.as_str()
        && let Some(narinfo_raw) = rec.narinfo_raw.as_deref()
        && let Ok(obj_id) = CasObjectId::parse(&rec.blake3_object_id)
        && let Ok((peer, bytes)) = session.fetch_object(&obj_id)
    {
        let within_bound = bytes.len() <= MAX_CAS_OBJECT_BYTES;
        let blake3_ok = blake3::hash(&bytes).to_hex().as_str() == obj_id.as_str();
        if within_bound
            && blake3_ok
            && let Ok(verified) =
                verified_nar::VerifiedNarPayload::verify_against_narinfo(store_hash.clone(), narinfo_raw, bytes)
            && verified.nar_sha256_hex() == rec.nar_sha256_hex
            && verified.store_path() == rec.store_path
        {
            aspen_hit = true;
            aspen_blake3_ok = true;
            size_within_bound = true;
            aspen_verified = Some(verified);
            aspen_peer = Some(peer);
        }
    }

    let mut upstream_hit = false;
    let mut upstream_nar_sha256_ok = false;
    let mut upstream_sig_ok = false;
    let mut upstream_verified: Option<verified_nar::VerifiedNarPayload> = None;

    if !local_present && !(aspen_hit && aspen_blake3_ok && size_within_bound) {
        let base = upstream_url.trim_end_matches('/');
        let narinfo_url = format!("{base}/{store_hash}.narinfo");
        let agent = build_pull_through_http_agent();
        if let Some(narinfo_raw) = fetch_bounded_bytes(&agent, &narinfo_url, MAX_NARINFO_BYTES)?
            && let Ok(narinfo_text) = String::from_utf8(narinfo_raw)
            && let Ok(narinfo) = NarInfo::parse(&narinfo_text)
        {
            let nar_url = format!("{base}/{}", narinfo.url.trim_start_matches('/'));
            let max_bytes = u64::try_from(MAX_CAS_OBJECT_BYTES).unwrap_or(u64::MAX);
            if let Some(compressed) = fetch_bounded_bytes(&agent, &nar_url, max_bytes)? {
                let nar_bytes = decompress_nar(narinfo.compression, &compressed)?;
                size_within_bound = nar_bytes.len() <= MAX_CAS_OBJECT_BYTES;
                upstream_hit = true;
                if let Ok(verified) = verified_nar::VerifiedNarPayload::verify_against_narinfo(
                    store_hash.clone(),
                    &narinfo_text,
                    nar_bytes,
                ) {
                    upstream_sig_ok = true;
                    upstream_nar_sha256_ok = true;
                    upstream_verified = Some(verified);
                }
            }
        }
    }

    let facts = PullThroughFacts {
        local_present,
        aspen_hit,
        aspen_blake3_ok,
        upstream_hit,
        upstream_nar_sha256_ok,
        upstream_sig_ok,
        size_within_bound,
    };

    match decide_pull_through_action(facts) {
        PullThroughAction::ServeLocal => Ok(PullThroughSummary {
            status: "ok",
            tier: "local-store",
            store_hash: store_hash.as_str().to_string(),
            store_path: local_store_path
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| store_path_or_hash.to_string()),
            blake3_object_id: None,
            nar_sha256_hex: None,
            narinfo_raw: None,
            sig_line: None,
            peer: None,
            bytes: 0,
            elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
        }),
        PullThroughAction::ServeFromAspen => {
            let verified =
                aspen_verified.ok_or_else(|| RunError::Internal("verified aspen NAR payload missing".to_string()))?;
            let rec = idx_rec.ok_or_else(|| RunError::Internal("pull-through index missing".to_string()))?;
            if let Some(raw) = peer_idx_raw {
                let _ = atomic_write_bytes(&idx_path, &raw);
            }
            if let Some(out) = out_nar {
                atomic_write_bytes(out, verified.nar_bytes())?;
            }
            Ok(PullThroughSummary {
                status: "ok",
                tier: "aspen-lan-quic",
                store_hash: verified.store_hash().as_str().to_string(),
                store_path: verified.store_path().to_string(),
                blake3_object_id: Some(rec.blake3_object_id),
                nar_sha256_hex: Some(verified.nar_sha256_hex().to_string()),
                narinfo_raw: Some(verified.narinfo_raw().to_string()),
                sig_line: verified.sig_line().map(str::to_string),
                peer: aspen_peer,
                bytes: verified.nar_bytes().len(),
                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            })
        }
        PullThroughAction::ServeUpstreamAndPublishToAspen => {
            let verified = upstream_verified
                .ok_or_else(|| RunError::Internal("verified upstream NAR payload missing".to_string()))?;
            let blake3_hex = blake3::hash(verified.nar_bytes()).to_hex().to_string();
            let obj_id = CasObjectId::parse(&blake3_hex)
                .map_err(|err| RunError::Internal(format!("invalid blake3 object id: {err}")))?;
            let session = session_ref.ok_or_else(|| RunError::Build("no Aspen CAS session available".to_string()))?;
            let peer = session.push_object(&obj_id, verified.nar_bytes())?;
            let record = PullThroughIndexRecord {
                schema: "mantle.pull-through-index.v1".to_string(),
                store_hash: verified.store_hash().as_str().to_string(),
                store_path: verified.store_path().to_string(),
                nar_sha256_hex: verified.nar_sha256_hex().to_string(),
                blake3_object_id: blake3_hex.clone(),
                nar_bytes: verified.nar_bytes().len(),
                narinfo_raw: Some(verified.narinfo_raw().to_string()),
                sig_line: verified.sig_line().map(str::to_string),
            };
            let encoded = serde_json::to_vec(&record)
                .map_err(|err| RunError::Internal(format!("serializing pull-through index: {err}")))?;
            atomic_write_bytes(&idx_path, &encoded)?;
            let _ = session.put_keyed_json(
                crunch_rust_cache_core::cas_http::CasKeyedNamespace::Narinfo,
                verified.store_hash().as_str(),
                &encoded,
            );
            if let Some(out) = out_nar {
                atomic_write_bytes(out, verified.nar_bytes())?;
            }
            Ok(PullThroughSummary {
                status: "ok",
                tier: "upstream-pulled-and-published",
                store_hash: verified.store_hash().as_str().to_string(),
                store_path: verified.store_path().to_string(),
                blake3_object_id: Some(blake3_hex),
                nar_sha256_hex: Some(verified.nar_sha256_hex().to_string()),
                narinfo_raw: Some(verified.narinfo_raw().to_string()),
                sig_line: verified.sig_line().map(str::to_string),
                peer: Some(peer),
                bytes: verified.nar_bytes().len(),
                elapsed_ms: started.elapsed().as_secs_f64() * 1000.0,
            })
        }
        PullThroughAction::RejectFailClosed => Err(RunError::Build(format!(
            "pull-through failed closed for {store_hash} (upstream_hit={upstream_hit}, sig_ok={upstream_sig_ok}, sha256_ok={upstream_nar_sha256_ok}, within_bound={size_within_bound})"
        ))),
    }
}

// ---------------------------------------------------------------------------
// Gap 3: Automatic Cold-Flake DevShell Auto-Locking
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, Deserialize)]
struct DevShellFingerprintSidecar {
    schema: String,
    flake_nix_blake3: String,
    flake_lock_blake3: String,
    attr_system_blake3: String,
}

fn compute_devshell_fingerprint(
    project_dir: &Path,
    shell_name: &str,
    system: &str,
) -> (DevShellLockFingerprint, DevShellFingerprintSidecar) {
    let flake_nix_bytes = fs::read(project_dir.join("flake.nix")).unwrap_or_default();
    let flake_lock_bytes = fs::read(project_dir.join("flake.lock")).unwrap_or_default();
    let flake_nix_hash = blake3::hash(&flake_nix_bytes);
    let flake_lock_hash = blake3::hash(&flake_lock_bytes);

    let mut attr_hasher = blake3::Hasher::new();
    attr_hasher.update(shell_name.as_bytes());
    attr_hasher.update(&[0]);
    attr_hasher.update(system.as_bytes());
    let attr_hash = attr_hasher.finalize();

    let (fn_hi, fn_lo) = split_hash_u128(&flake_nix_hash);
    let (fl_hi, fl_lo) = split_hash_u128(&flake_lock_hash);
    let (as_hi, as_lo) = split_hash_u128(&attr_hash);

    let fp = DevShellLockFingerprint::new(fn_hi, fn_lo, fl_hi, fl_lo, as_hi, as_lo);
    let sidecar = DevShellFingerprintSidecar {
        schema: "mantle.devshell-lock-fp.v1".to_string(),
        flake_nix_blake3: flake_nix_hash.to_hex().to_string(),
        flake_lock_blake3: flake_lock_hash.to_hex().to_string(),
        attr_system_blake3: attr_hash.to_hex().to_string(),
    };
    (fp, sidecar)
}

fn parse_fp_sidecar(sidecar: &DevShellFingerprintSidecar) -> Option<DevShellLockFingerprint> {
    let fn_hash = blake3::Hash::from_hex(&sidecar.flake_nix_blake3).ok()?;
    let fl_hash = blake3::Hash::from_hex(&sidecar.flake_lock_blake3).ok()?;
    let as_hash = blake3::Hash::from_hex(&sidecar.attr_system_blake3).ok()?;
    let (fn_hi, fn_lo) = split_hash_u128(&fn_hash);
    let (fl_hi, fl_lo) = split_hash_u128(&fl_hash);
    let (as_hi, as_lo) = split_hash_u128(&as_hash);
    Some(DevShellLockFingerprint::new(fn_hi, fn_lo, fl_hi, fl_lo, as_hi, as_lo))
}

/// Automatically lock and refresh a cold or modified Nix flake devShell without
/// requiring a manual `mantle devshell lock` step.
///
/// Governed by Verus-verified `decide_devshell_autolock`:
/// - Reuses an existing `.mantle/devshell-lock/<name>.json` iff its 768-bit `(flake.nix,
///   flake.lock, attr, system)` fingerprint matches and referenced store paths exist.
/// - Automatically runs upstream `nix print-dev-env --json`, converts to `FlakeDevShellLock`, and
///   atomically writes `.mantle/devshell-lock/<name>.json`
///   + `.fp.json` on cold flakes or stale locks.
pub(crate) fn ensure_cold_flake_devshell_autolock(
    project_dir: &Path,
    name: Option<&str>,
    system: &str,
    is_verbose: bool,
) -> Result<Option<FlakeDevShellLock>, RunError> {
    if !project_dir.join("flake.nix").is_file() {
        return Ok(None);
    }
    let shell_name =
        name.map(|raw| raw.strip_prefix(".#").unwrap_or(raw)).filter(|s| !s.is_empty()).unwrap_or("default");

    let lock_dir = project_dir.join(".mantle").join("devshell-lock");
    let Ok(lock_path) = devshell_lock_path(&lock_dir, shell_name) else {
        return Ok(None);
    };
    let fp_path = lock_dir.join(format!("{shell_name}.fp.json"));

    let (current_fp, current_sidecar) = compute_devshell_fingerprint(project_dir, shell_name, system);
    let existing_lock = load_devshell_lock(&lock_path).ok();
    let existing_fp = fs::read(&fp_path)
        .ok()
        .and_then(|raw| serde_json::from_slice::<DevShellFingerprintSidecar>(&raw).ok())
        .and_then(|sc| parse_fp_sidecar(&sc));

    let has_existing_lock = existing_lock.is_some() && existing_fp.is_some();
    let store_paths_present =
        existing_lock.as_ref().is_some_and(|lock| lock.store_paths.iter().all(|p| Path::new(p).exists()));
    let zero_fp = DevShellLockFingerprint::new(0, 0, 0, 0, 0, 0);

    match decide_devshell_autolock(has_existing_lock, existing_fp.unwrap_or(zero_fp), current_fp, store_paths_present) {
        DevShellAutoLockAction::ReuseExistingLock => Ok(existing_lock),
        DevShellAutoLockAction::MaterializeAndWriteLockAtomically => {
            let Some(nix_bin) = find_upstream_binary_excluding_shims("nix") else {
                return Ok(None);
            };
            let flake_ref = if shell_name == "default" {
                format!("path:{}", project_dir.display())
            } else {
                format!("path:{}#{shell_name}", project_dir.display())
            };
            if is_verbose {
                eprintln!("mantle: auto-locking cold flake devShell '{shell_name}' via {}", nix_bin.display());
            }
            let output = Command::new(&nix_bin)
                .arg("--extra-experimental-features")
                .arg("nix-command flakes")
                .arg("print-dev-env")
                .arg("--json")
                .arg(&flake_ref)
                .current_dir(project_dir)
                .output()
                .map_err(|err| RunError::Internal(format!("spawning {} print-dev-env: {err}", nix_bin.display())))?;
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                return Err(RunError::Eval(format!(
                    "auto-locking cold flake devShell '{shell_name}' failed: {}",
                    stderr.trim()
                )));
            }
            let flake_lock_bytes = fs::read(project_dir.join("flake.lock")).ok();
            let lock =
                import_from_nix_print_dev_env_json(&output.stdout, shell_name, system, flake_lock_bytes.as_deref())
                    .map_err(|err| RunError::Eval(format!("converting auto-locked devShell JSON: {err}")))?;

            let _ = write_devshell_lock(&lock_dir, &lock)?;
            let fp_bytes = serde_json::to_vec(&current_sidecar)
                .map_err(|err| RunError::Internal(format!("serializing devshell fingerprint: {err}")))?;
            atomic_write_bytes(&fp_path, &fp_bytes)?;
            Ok(Some(lock))
        }
    }
}

// ---------------------------------------------------------------------------
// Pillar 4: Pooled-QUIC Fleet `RUSTC_WRAPPER` (`mantle rust-cache rustc-wrap`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RustcFleetManifest {
    schema: String,
    action_key: String,
    artifact_blake3: String,
    is_executable: bool,
    bytes: usize,
}

#[derive(Debug)]
pub(crate) struct RustcWrapResult {
    pub(crate) exit_code: i32,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: Vec<u8>,
}

fn find_rustc_output_path(cwd: &Path, args: &[String]) -> Option<PathBuf> {
    let mut i = 0usize;
    while i < args.len() {
        if args[i] == "-o"
            && let Some(out) = args.get(i + 1)
        {
            let p = Path::new(out);
            return Some(if p.is_absolute() { p.to_path_buf() } else { cwd.join(p) });
        }
        i += 1;
    }
    None
}

fn cached_rustc_version(rustc_bin: &str) -> Vec<u8> {
    use std::collections::HashMap;
    use std::sync::OnceLock;
    use std::time::UNIX_EPOCH;

    type VersionCacheKey = (PathBuf, u64, u64, u32);
    static RUSTC_VV_CACHE: OnceLock<Mutex<HashMap<VersionCacheKey, Vec<u8>>>> = OnceLock::new();

    let canon = fs::canonicalize(rustc_bin).unwrap_or_else(|_| PathBuf::from(rustc_bin));
    let key = fs::metadata(&canon).ok().map(|meta| {
        let modified = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok());
        (
            canon.clone(),
            meta.len(),
            modified.map_or(0, |d| d.as_secs()),
            modified.map_or(0, |d| d.subsec_nanos()),
        )
    });

    if let Some(ref k) = key {
        let map = RUSTC_VV_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
        if let Ok(guard) = map.lock()
            && let Some(cached) = guard.get(k)
        {
            return cached.clone();
        }
        let mut h = blake3::Hasher::new();
        h.update(k.0.as_os_str().as_encoded_bytes());
        h.update(&k.1.to_le_bytes());
        h.update(&k.2.to_le_bytes());
        h.update(&k.3.to_le_bytes());
        let disk_path = xdg_cache_root().join("rustc-fleet-cache").join(format!("vv-{}.txt", h.finalize().to_hex()));
        if let Ok(disk_bytes) = fs::read(&disk_path)
            && !disk_bytes.is_empty()
        {
            if let Ok(mut guard) = map.lock() {
                guard.insert(k.clone(), disk_bytes.clone());
            }
            return disk_bytes;
        }
        let fresh = Command::new(rustc_bin).arg("-vV").output().map(|o| o.stdout).unwrap_or_default();
        if !fresh.is_empty() {
            let _ = atomic_write_bytes(&disk_path, &fresh);
            if let Ok(mut guard) = map.lock() {
                guard.insert(k.clone(), fresh.clone());
            }
        }
        return fresh;
    }

    Command::new(rustc_bin).arg("-vV").output().map(|o| o.stdout).unwrap_or_default()
}

fn compute_rustc_action_key(cwd: &Path, rustc_bin: &str, args: &[String]) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"mantle.rustc-fleet-action.v1\0");
    hasher.update(rustc_bin.as_bytes());
    hasher.update(&[0]);
    hasher.update(&cached_rustc_version(rustc_bin));
    hasher.update(&[0]);

    let mut i = 0usize;
    while i < args.len() {
        let arg = &args[i];
        if arg == "-o" {
            i += 2;
            continue;
        }
        hasher.update(arg.as_bytes());
        hasher.update(&[0]);
        if !arg.starts_with('-') && arg.ends_with(".rs") {
            let p = if Path::new(arg).is_absolute() {
                PathBuf::from(arg)
            } else {
                cwd.join(arg)
            };
            hash_bounded_file(&mut hasher, arg, &p);
        }
        if let Some((_, extern_path)) = arg.split_once('=')
            && (extern_path.ends_with(".rlib") || extern_path.ends_with(".rmeta") || extern_path.ends_with(".so"))
        {
            let p = if Path::new(extern_path).is_absolute() {
                PathBuf::from(extern_path)
            } else {
                cwd.join(extern_path)
            };
            hash_bounded_file(&mut hasher, extern_path, &p);
        }
        i += 1;
    }
    hasher.finalize().to_hex().to_string()
}

fn write_artifact_with_mode(path: &Path, bytes: &[u8], executable: bool) -> Result<(), RunError> {
    atomic_write_bytes(path, bytes)?;
    if executable {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o755));
    }
    Ok(())
}

/// Pooled-QUIC fleet `RUSTC_WRAPPER` governed by Verus-verified `decide_rustc_fleet_action`.
pub(crate) fn run_rustc_fleet_wrap(
    cwd: &Path,
    rustc_bin: &str,
    args: &[String],
    peers: Option<&Path>,
    host: Option<&str>,
    existing_session: Option<&RankedCasSession>,
    skip_local_cache: bool,
) -> Result<RustcWrapResult, RunError> {
    let Some(out_path) = find_rustc_output_path(cwd, args) else {
        let output = Command::new(rustc_bin)
            .args(args)
            .current_dir(cwd)
            .output()
            .map_err(|err| RunError::Internal(format!("spawning {rustc_bin}: {err}")))?;
        return Ok(RustcWrapResult {
            exit_code: output.status.code().unwrap_or(1),
            stdout: output.stdout,
            stderr: output.stderr,
        });
    };

    let action_key = compute_rustc_action_key(cwd, rustc_bin, args);
    let cache_dir = xdg_cache_root().join("rustc-fleet-cache");
    let meta_path = cache_dir.join(format!("{action_key}.meta.json"));
    let bin_path = cache_dir.join(format!("{action_key}.bin"));

    let mut local_hit = false;
    let mut local_blake3_ok = false;
    let mut local_bytes: Option<Vec<u8>> = None;
    let mut local_meta =
        fs::read(&meta_path).ok().and_then(|raw| serde_json::from_slice::<RustcFleetManifest>(&raw).ok());

    if !skip_local_cache
        && let Some(ref meta) = local_meta
        && let Ok(bytes) = fs::read(&bin_path)
    {
        local_hit = true;
        local_blake3_ok = blake3::hash(&bytes).to_hex().as_str() == meta.artifact_blake3;
        if local_blake3_ok {
            local_bytes = Some(bytes);
        }
    }

    let owned_session = if !(local_hit && local_blake3_ok)
        && existing_session.is_none()
        && let (Some(p), Some(h)) = (peers, host)
    {
        RankedCasSession::open(p, h, Some("rust-cache")).ok()
    } else {
        None
    };
    let session_ref = existing_session.or(owned_session.as_ref());

    let mut aspen_hit = false;
    let mut aspen_blake3_ok = false;
    let mut aspen_bytes: Option<Vec<u8>> = None;
    let mut aspen_meta: Option<RustcFleetManifest> = None;

    if !(local_hit && local_blake3_ok)
        && let Some(session) = session_ref
    {
        let meta_candidate = local_meta.clone().or_else(|| {
            session
                .get_keyed_json(crunch_rust_cache_core::cas_http::CasKeyedNamespace::RustcCache, &action_key)
                .and_then(|(_, raw)| serde_json::from_slice::<RustcFleetManifest>(&raw).ok())
        });
        if let Some(meta) = meta_candidate
            && let Ok(obj_id) = CasObjectId::parse(&meta.artifact_blake3)
            && let Ok((_peer, bytes)) = session.fetch_object(&obj_id)
        {
            aspen_hit = true;
            aspen_blake3_ok = blake3::hash(&bytes).to_hex().as_str() == meta.artifact_blake3;
            if aspen_blake3_ok {
                aspen_bytes = Some(bytes);
                aspen_meta = Some(meta);
            }
        }
    }

    match crunch_rust_cache_core::rising_tide::decide_rustc_fleet_action(
        local_hit,
        local_blake3_ok,
        aspen_hit,
        aspen_blake3_ok,
    ) {
        crunch_rust_cache_core::rising_tide::RustcFleetAction::RestoreFromLocal => {
            let bytes = local_bytes.unwrap_or_default();
            let exec = local_meta.as_ref().is_some_and(|m| m.is_executable);
            write_artifact_with_mode(&out_path, &bytes, exec)?;
            Ok(RustcWrapResult {
                exit_code: 0,
                stdout: Vec::new(),
                stderr: Vec::new(),
            })
        }
        crunch_rust_cache_core::rising_tide::RustcFleetAction::RestoreFromAspenAndSaveLocal => {
            let bytes = aspen_bytes.unwrap_or_default();
            let meta = aspen_meta.expect("aspen manifest present on verified hit");
            if !skip_local_cache {
                let _ = atomic_write_bytes(&bin_path, &bytes);
            }
            if local_meta.is_none()
                && let Ok(encoded) = serde_json::to_vec(&meta)
            {
                let _ = atomic_write_bytes(&meta_path, &encoded);
            }
            write_artifact_with_mode(&out_path, &bytes, meta.is_executable)?;
            Ok(RustcWrapResult {
                exit_code: 0,
                stdout: Vec::new(),
                stderr: Vec::new(),
            })
        }
        crunch_rust_cache_core::rising_tide::RustcFleetAction::CompileLocallyAndPublish => {
            let output = Command::new(rustc_bin)
                .args(args)
                .current_dir(cwd)
                .output()
                .map_err(|err| RunError::Internal(format!("spawning {rustc_bin}: {err}")))?;
            let exit_code = output.status.code().unwrap_or(1);
            if exit_code == 0
                && let Ok(bytes) = fs::read(&out_path)
                && bytes.len() <= MAX_CAS_OBJECT_BYTES
            {
                use std::os::unix::fs::PermissionsExt as _;
                let is_executable = fs::metadata(&out_path).is_ok_and(|m| (m.permissions().mode() & 0o111) != 0);
                let digest = blake3::hash(&bytes).to_hex().to_string();
                let manifest = RustcFleetManifest {
                    schema: "mantle.rustc-fleet-manifest.v1".to_string(),
                    action_key: action_key.clone(),
                    artifact_blake3: digest.clone(),
                    is_executable,
                    bytes: bytes.len(),
                };
                if let Ok(encoded) = serde_json::to_vec(&manifest) {
                    let _ = atomic_write_bytes(&meta_path, &encoded);
                    if !skip_local_cache {
                        let _ = atomic_write_bytes(&bin_path, &bytes);
                    }
                    if let Some(session) = session_ref
                        && let Ok(obj_id) = CasObjectId::parse(&digest)
                        && session.push_object(&obj_id, &bytes).is_ok()
                    {
                        let _ = session.put_keyed_json(
                            crunch_rust_cache_core::cas_http::CasKeyedNamespace::RustcCache,
                            &action_key,
                            &encoded,
                        );
                    }
                }
                local_meta = Some(manifest);
            }
            let _ = local_meta;
            Ok(RustcWrapResult {
                exit_code,
                stdout: output.stdout,
                stderr: output.stderr,
            })
        }
    }
}
