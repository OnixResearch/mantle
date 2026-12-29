#![forbid(unsafe_code)]
#![no_std]
#![feature(register_tool)]
#![register_tool(tigerstyle)]

//! Pure, deterministic functional core for `mantle wrap` (`mantle.wrapper.v1`).
//!
//! Validates static wrapper specifications, resolves Kahn DAG-ordered CLI flags,
//! performs literal `${CONFIG_DIR}` substitution with zero shell expansion, seals
//! single-file `#!<mantle-bin> wrap-exec` wrappers with BLAKE3 integrity verification,
//! and computes deterministic `execve` environment maps with zero host I/O.

extern crate alloc;

pub mod dag;
pub mod error;
pub mod schema;
pub mod seal;
pub mod validate;

#[cfg(test)]
mod tests;

pub use error::WrapCoreError;
pub use schema::BLAKE3_HEX_LEN;
pub use schema::CONFIG_DIR_PLACEHOLDER;
pub use schema::CredentialProvider;
pub use schema::DEFAULT_CONFIG_FILE_MODE;
pub use schema::FilePermissions;
pub use schema::FlagNode;
pub use schema::MAX_CONFIG_FILE_BYTES;
pub use schema::MAX_CONFIG_FILES;
pub use schema::MAX_CREDENTIALS;
pub use schema::MAX_ENV_ENTRIES;
pub use schema::MAX_ENV_VALUE_BYTES;
pub use schema::MAX_FLAG_ARG_BYTES;
pub use schema::MAX_FLAG_ARGS;
pub use schema::MAX_FLAG_EDGES;
pub use schema::MAX_FLAGS;
pub use schema::MAX_PATH_BYTES;
pub use schema::MAX_PATH_DEPTH;
pub use schema::MAX_PATH_MUTATIONS;
pub use schema::MAX_PERMISSION_MODE;
pub use schema::MAX_SHEBANG_LINE_BYTES;
pub use schema::MAX_TOKEN_BYTES;
pub use schema::ResolvedWrapper;
pub use schema::SEALED_WRAPPER_SCHEMA;
pub use schema::SEALED_WRAPPER_VERSION;
pub use schema::SealedWrapper;
pub use schema::USER_ARGS_SENTINEL;
pub use schema::WRAPPER_SPEC_SCHEMA;
pub use schema::WRAPPER_SPEC_VERSION;
pub use schema::WrapperConfigFile;
pub use schema::WrapperCredential;
pub use schema::WrapperSpec;
pub use seal::compute_exec_env;
pub use seal::compute_sealed_digest;
pub use seal::constant_time_eq;
pub use seal::content_blake3;
pub use seal::parse_and_verify_sealed_executable;
pub use seal::render_sealed_executable;
pub use seal::resolve_wrapper;
pub use validate::validate_blake3_hex;
pub use validate::validate_relative_config_path;
