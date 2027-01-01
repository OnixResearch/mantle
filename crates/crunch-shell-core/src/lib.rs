#![no_std]
#![forbid(unsafe_code)]
extern crate alloc;

mod error;
pub mod flake_migrate;
pub mod flake_static_project;
mod limits;
mod plan;
mod print_env;
mod profile;
mod types;

pub use error::ShellError;
pub use plan::compute_activation;
pub use plan::compute_activation_with_options;
pub use print_env::PRINT_ENV_JSON_SCHEMA;
pub use print_env::PrintEnvFormat;
pub use print_env::PrintEnvPayload;
pub use print_env::render_direnv_stdlib;
pub use print_env::render_print_env;
pub use profile::DEV_SHELL_DECOUPLING_NON_CLAIM;
pub use profile::NAMED_SHELL_PROFILE_NON_CLAIM;
pub use profile::NamedShellProfiles;
pub use profile::ShellProfileDeclaration;
pub use profile::ShellProfileDiagnostic;
pub use profile::ShellProfileDiagnosticCode;
pub use profile::ShellProfileEnvEntry;
pub use profile::ShellProfilePlan;
pub use profile::ShellProfileSelectionRequest;
pub use profile::plan_named_shell_profile;
pub use types::ActivationPlan;
pub use types::EnvIsolationMode;
pub use types::HostEnv;
pub use types::ShellEnvOptions;
pub use types::ShellSidecar;
pub use types::ShellWarning;
pub use types::parse_shell_sidecar_json;
