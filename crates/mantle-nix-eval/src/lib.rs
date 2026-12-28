//! Pure-Rust flake and `shell.nix` evaluation for Mantle, built on the
//! vendored `snix-eval`.
//!
//! [`eval_flake_devshell_drvs`] evaluates a local flake's devShell (using
//! `nix develop`'s fallback order) and [`eval_shell_nix_drvs`] evaluates a
//! local `shell.nix` without invoking any Nix binary, returning the root `.drv`
//! path, the ATerm bytes of every derivation in its closure, and the
//! glue-created store objects the bridge must materialize before realising it.
//! Store paths and derivation hashes are computed with `nix-derivation` /
//! `nix-archive` (real SHA-256), so they match `nix eval` and cache.nixos.org
//! byte for byte.

#![forbid(unsafe_code)]

pub mod builtins;
pub mod derivation;
pub mod eval_io;
pub mod flake_eval;
pub mod flake_lock;
pub mod input_store;
pub mod virtual_tree;

pub use eval_io::EnvPolicy;
pub use eval_io::MantleEvalIO;
pub use eval_io::StoreObjectSource;
pub use eval_io::VirtualSourceEntry;
pub use eval_io::VirtualSourceKind;
pub use flake_eval::EvalOptions;
pub use flake_eval::EvaluatedFlakeAttr;
pub use flake_eval::EvaluatedFlakeDevShell;
pub use flake_eval::NixEvalError;
pub use flake_eval::eval_flake_attr;
pub use flake_eval::eval_flake_devshell_drvs;
pub use flake_eval::eval_shell_nix_drvs;
