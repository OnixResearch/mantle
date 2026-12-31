#![forbid(unsafe_code)]
//! Thin Go 1.24+ `GOCACHEPROG` binary entrypoint (`GOCACHEPROG=mantle-gocache-prog`).

use std::env;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

use crunch_rustc_wrapper::gocache::DiskGoCacheBackend;
use crunch_rustc_wrapper::gocache::GoCacheSessionConfig;
use crunch_rustc_wrapper::gocache::run_gocache_prog_session;

fn resolve_cache_dir() -> PathBuf {
    for key in ["MANTLE_GOCACHE_DIR", "GOCACHEPROG_DIR"] {
        if let Some(val) = env::var_os(key)
            && !val.is_empty()
        {
            return PathBuf::from(val);
        }
    }
    if let Some(xdg) = env::var_os("XDG_CACHE_HOME")
        && !xdg.is_empty()
    {
        return PathBuf::from(xdg).join("mantle").join("gocache");
    }
    if let Some(home) = env::var_os("HOME")
        && !home.is_empty()
    {
        return PathBuf::from(home).join(".cache").join("mantle").join("gocache");
    }
    env::temp_dir().join("mantle-gocache")
}

fn main() -> ExitCode {
    let cache_dir = resolve_cache_dir();
    let backend = DiskGoCacheBackend::new(cache_dir);
    let stdin = io::stdin();
    let stdout = io::stdout();
    match run_gocache_prog_session(stdin.lock(), stdout.lock(), &backend, &GoCacheSessionConfig::default()) {
        Ok(_stats) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("mantle-gocache-prog: {err}");
            ExitCode::FAILURE
        }
    }
}
