#![forbid(unsafe_code)]
//! Thin Go 1.24+ `GOCACHEPROG` binary entrypoint (`GOCACHEPROG=mantle-gocache-prog`).

use std::collections::BTreeMap;
use std::env;
#[cfg(unix)]
use std::fs;
use std::io;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;

use crunch_rustc_wrapper::gocache::CasBackedGoCacheBackend;
use crunch_rustc_wrapper::gocache::DiskGoCacheBackend;
use crunch_rustc_wrapper::gocache::GoCacheSessionConfig;
use crunch_rustc_wrapper::gocache::MANTLE_GOCACHE_TRUSTED_KEYS_ENV;
use crunch_rustc_wrapper::gocache::resolve_gocache_cas_url_from_env;
use crunch_rustc_wrapper::gocache::resolve_gocache_signing_key_from_env;
use crunch_rustc_wrapper::gocache::resolve_gocache_trusted_keys_from_env;
use crunch_rustc_wrapper::gocache::run_gocache_prog_session;
use crunch_rustc_wrapper::gocache::verify_strictly_private_dir;
use tempfile::Builder;
use tempfile::TempDir;

enum ResolvedCacheDir {
    Persistent(PathBuf),
    Ephemeral(TempDir),
}

impl ResolvedCacheDir {
    fn path(&self) -> &Path {
        match self {
            Self::Persistent(path) => path.as_path(),
            Self::Ephemeral(dir) => dir.path(),
        }
    }
}

fn resolve_cache_dir() -> io::Result<ResolvedCacheDir> {
    for key in ["MANTLE_GOCACHE_DIR", "GOCACHEPROG_DIR"] {
        if let Some(val) = env::var_os(key)
            && !val.is_empty()
        {
            return Ok(ResolvedCacheDir::Persistent(PathBuf::from(val)));
        }
    }
    if let Some(xdg) = env::var_os("XDG_CACHE_HOME")
        && !xdg.is_empty()
    {
        return Ok(ResolvedCacheDir::Persistent(PathBuf::from(xdg).join("mantle").join("gocache")));
    }
    if let Some(home) = env::var_os("HOME")
        && !home.is_empty()
    {
        return Ok(ResolvedCacheDir::Persistent(PathBuf::from(home).join(".cache").join("mantle").join("gocache")));
    }
    if let Some(runtime_dir) = env::var_os("XDG_RUNTIME_DIR")
        && !runtime_dir.is_empty()
    {
        let runtime_path = PathBuf::from(runtime_dir);
        if verify_strictly_private_dir(&runtime_path).is_ok() {
            return Ok(ResolvedCacheDir::Persistent(runtime_path.join("mantle").join("gocache")));
        }
    }

    // Never fall back to a predictable shared `/tmp/mantle-gocache` directory.
    let dir = Builder::new().prefix("mantle-gocache-").tempdir()?;
    #[cfg(unix)]
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))?;
    Ok(ResolvedCacheDir::Ephemeral(dir))
}

fn main() -> ExitCode {
    let cache_dir = match resolve_cache_dir() {
        Ok(dir) => dir,
        Err(err) => {
            eprintln!("mantle-gocache-prog: failed to create private cache dir: {err}");
            return ExitCode::FAILURE;
        }
    };
    let local = DiskGoCacheBackend::new(cache_dir.path()).with_strict_sha256_output_id(true);
    let cas_url = resolve_gocache_cas_url_from_env();
    let trusted_keys = match resolve_gocache_trusted_keys_from_env() {
        Ok(keys) => keys,
        Err(err) => {
            eprintln!(
                "mantle-gocache-prog: invalid {MANTLE_GOCACHE_TRUSTED_KEYS_ENV} (disabling remote CAS reads fail-closed): {err}"
            );
            BTreeMap::new()
        }
    };
    let signing_key = match resolve_gocache_signing_key_from_env() {
        Ok(key) => key,
        Err(err) => {
            eprintln!("mantle-gocache-prog: invalid signing key config (skipping remote CAS puts): {err}");
            None
        }
    };
    let backend = CasBackedGoCacheBackend::new(local, cas_url.as_deref())
        .with_trusted_keys(trusted_keys)
        .with_optional_signing_key(signing_key);
    let stdin = io::stdin();
    let stdout = io::stdout();
    let result = run_gocache_prog_session(stdin.lock(), stdout.lock(), &backend, &GoCacheSessionConfig::default());
    // Explicitly keep `cache_dir` (and any ephemeral TempDir) alive until after session exit.
    drop(cache_dir);
    match result {
        Ok(_stats) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("mantle-gocache-prog: {err}");
            ExitCode::FAILURE
        }
    }
}
