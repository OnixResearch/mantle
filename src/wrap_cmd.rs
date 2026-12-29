#![forbid(unsafe_code)]

//! Zero-shell, BLAKE3-sealed single-file executable wrapper engine (`mantle wrap`).
//!
//! Pure schema validation, Kahn DAG flag ordering, `${CONFIG_DIR}` substitution,
//! BLAKE3 sealing/verification, and deterministic environment computation live in
//! `mantle-wrap-core`. This module provides the sub-ms `wrap-exec` fast-path and
//! the `mantle wrap inspect|build|run|verify` CLI subcommands.

mod exec;
mod io;
mod ops;

pub use exec::exec_sealed_wrapper_from_os_args;
use mantle_application_contract::OutputFormat;
pub use ops::WRAP_BUILD_SCHEMA;
pub use ops::WRAP_INSPECT_SCHEMA;
pub use ops::WRAP_VERIFY_SCHEMA;

use crate::cli::args::WrapAction;
use crate::cli::args::WrapArgs;
use crate::errors::RunError;
use crate::wrap_cmd::exec::run_spec_ephemeral;
use crate::wrap_cmd::ops::run_build;
use crate::wrap_cmd::ops::run_inspect;
use crate::wrap_cmd::ops::run_verify;

/// Entry point dispatched from `mantle wrap <subcommand>`.
pub(crate) fn run(args: &WrapArgs, output_format: OutputFormat) -> Result<(), RunError> {
    match &args.action {
        WrapAction::Inspect { target, config_dir } => run_inspect(target, config_dir.as_deref(), output_format),
        WrapAction::Build { spec, out, mantle_bin } => run_build(spec, out, mantle_bin.as_deref(), output_format),
        WrapAction::Run { spec, args } => run_spec_ephemeral(spec, args),
        WrapAction::Verify { sealed_bin } => run_verify(sealed_bin, output_format),
    }
}
