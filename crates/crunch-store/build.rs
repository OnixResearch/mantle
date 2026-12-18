use std::env;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=proto/nix_remote.proto");
    println!("cargo:rerun-if-env-changed=PROTOC");

    let mut prost_config = tonic_prost_build::Config::new();
    if let Some(protoc_path) = resolve_protoc_path() {
        prost_config.protoc_executable(protoc_path);
    }

    tonic_prost_build::configure()
        .build_server(true)
        .build_client(true)
        // `NixRemote` defines its own `Connect` RPC, which would collide with tonic's
        // generated `NixRemoteClient::connect(dst)` helper when `build_transport` is true.
        .build_transport(false)
        .compile_with_config(prost_config, &["proto/nix_remote.proto"], &["proto"])
        .expect("failed to compile proto/nix_remote.proto with tonic-prost-build");
}

fn resolve_protoc_path() -> Option<PathBuf> {
    if let Some(explicit) = env::var_os("PROTOC")
        && !explicit.is_empty()
    {
        return Some(PathBuf::from(explicit));
    }

    if let Some(path_var) = env::var_os("PATH") {
        for dir in env::split_paths(&path_var) {
            let candidate = dir.join("protoc");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    find_nix_store_protoc(Path::new("/nix/store"))
}

fn find_nix_store_protoc(store_root: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(store_root).ok()?;
    let mut matches = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.contains("-protobuf-") {
            continue;
        }
        let candidate = entry.path().join("bin").join("protoc");
        if candidate.is_file() {
            matches.push(candidate);
        }
    }
    matches.sort();
    matches.pop()
}
