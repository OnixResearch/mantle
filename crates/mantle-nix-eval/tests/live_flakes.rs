//! End-to-end flake evaluations with zero Nix binary invocations.
//!
//! - A synthetic flake (mkShell-like derivation, flake-parts-style `perSystem` plumbing, `self`
//!   path imports, `toFile`) is always evaluated and checked against goldens recorded with `nix
//!   eval`.
//! - Real corpus flakes under `~/.cache/mantle-corpus-repos` are evaluated when present (skipped
//!   otherwise) and their `devShells.x86_64-linux.default` `.drvPath` is compared with goldens
//!   recorded once with `nix eval` against the same checkout.

use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use mantle_nix_eval::EvalOptions;
use mantle_nix_eval::eval_flake_attr;
use mantle_nix_eval::eval_flake_devshell_drvs;
use mantle_nix_eval::eval_shell_nix_drvs;
use mantle_nix_eval::input_store::NetworkPolicy;

const SYNTHETIC_FLAKE: &str = r#"{
  description = "synthetic mkShell + flake-parts-style flake";
  outputs = { self }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      perSystem = system: {
        devShells.default = derivation {
          name = "nix-shell";
          inherit system;
          builder = "/bin/sh";
          args = [ "-c" "echo ${./hook.sh} > $out" ];
          shellHook = builtins.readFile ./hook.sh;
          setup = builtins.toFile "setup" "export SRC=${self}";
          filtered = builtins.path { path = ./.; name = "filtered"; filter = p: t: baseNameOf p != "flake.lock"; };
          nativeBuildInputs = [ ];
        };
      };
      genAttrs = names: f: builtins.listToAttrs (map (n: { name = n; value = f n; }) names);
      transposed = genAttrs systems perSystem;
    in {
      devShells = builtins.mapAttrs (_: v: v.devShells) transposed;
      lib.answer = 42;
    };
}
"#;

const SYNTHETIC_GOLDEN_DRV: &str = "/nix/store/ygnbmapzvj4fz28pnqyl8ddnrnlwv9ln-nix-shell.drv";

fn scratch_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mantle-nix-eval-it-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

fn offline_options(cache: &Path) -> EvalOptions {
    EvalOptions {
        cache_root: cache.to_path_buf(),
        network: NetworkPolicy::Offline,
        ..EvalOptions::default()
    }
}

fn git(repo: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .env("GIT_AUTHOR_DATE", "1700000000 +0000")
        .env("GIT_COMMITTER_DATE", "1700000000 +0000")
        .status()
        .expect("git");
    assert!(status.success(), "git {args:?}");
}

fn write_synthetic_flake(dir: &Path) {
    fs::write(dir.join("flake.nix"), SYNTHETIC_FLAKE).expect("flake.nix");
    fs::write(dir.join("hook.sh"), "echo hello from hook\n").expect("hook.sh");
    fs::write(dir.join("untracked.txt"), "not part of self\n").expect("untracked");
}

#[test]
fn synthetic_flake_devshell_evaluates_without_nix() {
    let root = scratch_dir("synthetic");
    let project = root.join("project");
    fs::create_dir_all(&project).expect("project");
    write_synthetic_flake(&project);
    git(&project, &["init", "-q"]);
    git(&project, &["add", "flake.nix", "hook.sh"]);
    git(&project, &["commit", "-q", "-m", "init"]);

    let evaluated =
        eval_flake_devshell_drvs(&project, None, "x86_64-linux", &offline_options(&root.join("cache"))).expect("eval");
    assert!(evaluated.root_drv_path.starts_with("/nix/store/"), "{}", evaluated.root_drv_path);
    assert!(evaluated.root_drv_path.ends_with("-nix-shell.drv"));
    assert_eq!(evaluated.drv_aterms.len(), 1);
    assert!(evaluated.flake_lock_bytes.is_none());
    // self tree, hook.sh import, toFile, filtered import.
    assert_eq!(evaluated.virtual_sources.len(), 4, "{:?}", evaluated.virtual_sources.keys());

    // Recorded with `nix eval --raw .#devShells.x86_64-linux.default.drvPath`
    // on the identical committed tree.
    assert_eq!(evaluated.root_drv_path, SYNTHETIC_GOLDEN_DRV);

    let store = root.join("user-store");
    let written = evaluated.materialize_sources_into(&store).expect("materialize");
    assert_eq!(written.len(), 4);
    let dump = root.join("dump");
    evaluated.write_drv_dump(&dump).expect("dump");
    let basename = evaluated.root_drv_path.rsplit('/').next().expect("basename");
    assert!(dump.join(basename).is_file());

    let attr = eval_flake_attr(&project, &["lib", "answer"], "x86_64-linux", &offline_options(&root.join("cache")))
        .expect("attr");
    assert_eq!(attr.value_json, "42");
    let _ = fs::remove_dir_all(&root);
}

/// `(corpus repo, golden devShells.x86_64-linux.default.drvPath)` recorded
/// with `nix eval --raw git+file://<repo>#devShells.x86_64-linux.default.drvPath`.
const CORPUS_GOLDENS: &[(&str, &str)] = &[
    ("hercules-ci__flake-parts", "/nix/store/3b7h9b42x12mdf7z1vyaddaznrdz2brb-nix-shell.drv"),
    ("nix-community__disko", "/nix/store/k61wddp5dlhaiaydc0ngy2128kdq2cig-nix-shell.drv"),
    ("nix-community__nurl", "/nix/store/9507014pb3spnh3pv1ldrbjzkxvw9522-nix-shell.drv"),
    ("nix-community__home-manager", "/nix/store/dadf6kf1yw11ha2v7x19ycs0w4067jc7-devShell.drv"),
];

fn corpus_root() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    let root = PathBuf::from(home).join(".cache").join("mantle-corpus-repos");
    root.is_dir().then_some(root)
}

#[test]
fn corpus_flake_devshells_match_nix() {
    let Some(root) = corpus_root() else {
        eprintln!("skipping: no ~/.cache/mantle-corpus-repos");
        return;
    };
    let cache = scratch_dir("corpus");
    let options = EvalOptions {
        cache_root: cache.clone(),
        ..EvalOptions::default()
    };
    let mut checked = 0;
    for (repo, golden) in CORPUS_GOLDENS {
        let project = root.join(repo);
        if !project.join("flake.nix").is_file() {
            eprintln!("skipping {repo}: not checked out");
            continue;
        }
        let started = std::time::Instant::now();
        let evaluated = eval_flake_devshell_drvs(&project, None, "x86_64-linux", &options)
            .unwrap_or_else(|error| panic!("{repo}: {error}"));
        eprintln!(
            "{repo}: {} in {:?} ({} drvs, {} glue sources, {} inputs)",
            evaluated.root_drv_path,
            started.elapsed(),
            evaluated.drv_aterms.len(),
            evaluated.virtual_sources.len(),
            evaluated.input_store_paths.len()
        );
        assert_eq!(evaluated.root_drv_path, *golden, "{repo}");
        checked += 1;
    }
    eprintln!("checked {checked} corpus flakes");
    let _ = fs::remove_dir_all(&cache);
}

#[test]
fn corpus_lanzaboote_shell_nix_evaluates_without_nix() {
    let Some(root) = corpus_root() else {
        eprintln!("skipping: no ~/.cache/mantle-corpus-repos");
        return;
    };
    let project = root.join("nix-community__lanzaboote");
    if !project.join("shell.nix").is_file() {
        eprintln!("skipping nix-community__lanzaboote: not checked out");
        return;
    }
    let options = EvalOptions::default();
    let started = std::time::Instant::now();
    let evaluated = eval_shell_nix_drvs(&project, "x86_64-linux", &options)
        .unwrap_or_else(|error| panic!("nix-community__lanzaboote shell.nix: {error}"));
    eprintln!(
        "nix-community__lanzaboote shell.nix: {} in {:?} ({} drvs, {} glue sources, {} inputs)",
        evaluated.root_drv_path,
        started.elapsed(),
        evaluated.drv_aterms.len(),
        evaluated.virtual_sources.len(),
        evaluated.input_store_paths.len()
    );
    assert!(evaluated.root_drv_path.starts_with("/nix/store/"), "{}", evaluated.root_drv_path);
    assert!(evaluated.root_drv_path.ends_with(".drv"), "{}", evaluated.root_drv_path);
    assert!(!evaluated.drv_aterms.is_empty());
}

#[test]
fn corpus_microvm_git_input_evaluates_without_nix() {
    let Some(root) = corpus_root() else {
        eprintln!("skipping: no ~/.cache/mantle-corpus-repos");
        return;
    };
    let project = root.join("astro__microvm.nix");
    if !project.join("flake.nix").is_file() {
        eprintln!("skipping astro__microvm.nix: not checked out");
        return;
    }
    let options = EvalOptions::default();
    let started = std::time::Instant::now();
    // Force the locked `git` flake input (`https://spectrum-os.org/git/spectrum`) via `inputs.spectrum`.
    let out_attr = eval_flake_attr(&project, &["inputs", "spectrum", "outPath"], "x86_64-linux", &options)
        .unwrap_or_else(|error| panic!("astro__microvm.nix git input outPath: {error}"));
    let hash_attr = eval_flake_attr(&project, &["inputs", "spectrum", "narHash"], "x86_64-linux", &options)
        .unwrap_or_else(|error| panic!("astro__microvm.nix git input narHash: {error}"));
    let rev_attr = eval_flake_attr(&project, &["inputs", "spectrum", "rev"], "x86_64-linux", &options)
        .unwrap_or_else(|error| panic!("astro__microvm.nix git input rev: {error}"));
    eprintln!(
        "astro__microvm.nix (inputs.spectrum): outPath={} narHash={} rev={} in {:?}",
        out_attr.value_json,
        hash_attr.value_json,
        rev_attr.value_json,
        started.elapsed()
    );
    let out_path: String = serde_json::from_str(&out_attr.value_json).expect("spectrum outPath json");
    let nar_hash: String = serde_json::from_str(&hash_attr.value_json).expect("spectrum narHash json");
    let rev: String = serde_json::from_str(&rev_attr.value_json).expect("spectrum rev json");
    assert_eq!(out_path, "/nix/store/vw2dxq2qc1j1q0ak33i7znl73x65488n-source");
    assert_eq!(nar_hash, "sha256-+Ba/kIn5BjvV7PN8bWOo7RoqgTY/Yv2M7qeMf3wS2Ag=");
    assert_eq!(rev, "77d2389874bb092b8dbf05ecc5b1030372e80e98");
}

#[test]
fn corpus_dream2nix_devshell_evaluates_without_nix() {
    let Some(root) = corpus_root() else {
        eprintln!("skipping: no ~/.cache/mantle-corpus-repos");
        return;
    };
    let project = root.join("nix-community__dream2nix");
    if !project.join("flake.nix").is_file() {
        eprintln!("skipping nix-community__dream2nix: not checked out");
        return;
    }
    let options = EvalOptions::default();
    let started = std::time::Instant::now();
    let evaluated = eval_flake_devshell_drvs(&project, None, "x86_64-linux", &options)
        .unwrap_or_else(|error| panic!("nix-community__dream2nix: {error}"));
    eprintln!(
        "nix-community__dream2nix: {} in {:?} ({} drvs, {} glue sources, {} inputs)",
        evaluated.root_drv_path,
        started.elapsed(),
        evaluated.drv_aterms.len(),
        evaluated.virtual_sources.len(),
        evaluated.input_store_paths.len()
    );
    assert!(evaluated.root_drv_path.starts_with("/nix/store/"), "{}", evaluated.root_drv_path);
    assert!(evaluated.root_drv_path.ends_with(".drv"), "{}", evaluated.root_drv_path);
    assert!(!evaluated.drv_aterms.is_empty());
}

#[test]
fn corpus_fenix_non_derivation_package_fails_cleanly() {
    let Some(root) = corpus_root() else {
        eprintln!("skipping: no ~/.cache/mantle-corpus-repos");
        return;
    };
    let project = root.join("nix-community__fenix");
    if !project.join("flake.nix").is_file() {
        eprintln!("skipping nix-community__fenix: not checked out");
        return;
    }
    let options = EvalOptions::default();
    let started = std::time::Instant::now();
    let err = eval_flake_devshell_drvs(&project, None, "x86_64-linux", &options)
        .expect_err("fenix exposes a non-derivation packages.default attrset");
    let msg = err.to_string();
    eprintln!("nix-community__fenix clean miss in {:?}: {}", started.elapsed(), msg.lines().next().unwrap_or(""));
    assert!(msg.contains("flake does not provide devShells.x86_64-linux.default"), "{msg}");
    assert!(!msg.contains("E005"), "must not throw E005 missing drvPath: {msg}");
}

/// Evaluates `zed-industries/zed`'s 8,464-derivation crane devShell without Nix
/// (marked `#[ignore]` so debug test runs stay sub-second; run in `--release`).
#[test]
#[ignore = "heavy 8,464-drv crane flake; run with --release --ignored"]
fn corpus_zed_devshell_evaluates_without_nix() {
    let Some(root) = corpus_root() else {
        eprintln!("skipping: no ~/.cache/mantle-corpus-repos");
        return;
    };
    let project = root.join("zed-industries__zed");
    if !project.join("flake.nix").is_file() {
        eprintln!("skipping zed-industries__zed: not checked out");
        return;
    }
    let options = EvalOptions::default();
    let started = std::time::Instant::now();
    let evaluated = eval_flake_devshell_drvs(&project, None, "x86_64-linux", &options)
        .unwrap_or_else(|error| panic!("zed-industries__zed: {error}"));
    eprintln!(
        "zed-industries__zed: {} in {:?} ({} drvs, {} glue sources, {} inputs)",
        evaluated.root_drv_path,
        started.elapsed(),
        evaluated.drv_aterms.len(),
        evaluated.virtual_sources.len(),
        evaluated.input_store_paths.len()
    );
    assert!(evaluated.root_drv_path.starts_with("/nix/store/"), "{}", evaluated.root_drv_path);
    assert!(evaluated.root_drv_path.ends_with("-zed-editor-dev.drv"), "{}", evaluated.root_drv_path);
    assert!(evaluated.drv_aterms.len() > 1000);
}
