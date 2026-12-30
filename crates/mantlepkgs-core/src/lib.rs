#![forbid(unsafe_code)]
#![no_std]
#![feature(register_tool)]
#![register_tool(tigerstyle)]
// r[impl mantlepkgs.functional_core]
// r[verify mantlepkgs.functional_core]
//! Pure planning and identity logic for generated Mantlepkgs catalogs.
//!
//! This crate has no filesystem, process, environment, clock, network, store,
//! or evaluator access. Shells supply explicit observations and artifact facts.

extern crate alloc;

mod aspen_dag;
mod catalog;
mod domains;
mod error;
mod impact;
mod manifest;
mod minify;
mod nix_onramp;
mod recipe;
mod render;
pub mod sbom;
mod updates;
mod versions;

pub use aspen_dag::*;
pub use catalog::*;
pub use domains::*;
pub use error::*;
pub use impact::*;
pub use manifest::*;
pub use minify::*;
pub use nix_onramp::*;
pub use recipe::*;
pub use render::*;
pub use updates::*;
pub use versions::*;
