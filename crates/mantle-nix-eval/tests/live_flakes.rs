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
