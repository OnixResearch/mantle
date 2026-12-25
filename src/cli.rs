// machine-artifact-public: eval.raw-json-output
use std::ffi::OsString;
use std::fs;
use std::net::SocketAddr;
use std::path::Path;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use crate::ambient_env;
use crate::artifact_cmd;
use crate::attest_cmd;
use crate::bootstrap;
use crate::bootstrap_operation;
use crate::bootstrap_parity;
use crate::bootstrap_pin_cmd;
use crate::bootstrap_source_root;
use crate::bootstrap_validate;
use crate::build_application;
use crate::build_cmd;
use crate::build_plan;
use crate::cache_substitution;
use crate::cargo_build_bundle_cmd;
use crate::cargo_free_self_build;
use crate::cargo_import;
use crate::cargo_import_cli;
use crate::catalog_cmd;
use crate::child_exec;
use crate::command_input;
use crate::compat_shims;
use crate::devshell_realise;
use crate::direnv_fast;
use crate::elf_dynamic_fixup_shell;
use crate::eval_daemon_cmd;
use crate::evaluation_cmd;
use crate::evaluator_budget;
use crate::expression_scratch;
use crate::filegen_cmd;
use crate::foreign_import_cmd;
use crate::frontend_artifact_export;
use crate::full_source_provider;
use crate::full_source_rust_binding_shell;
use crate::generated_file_check;
use crate::host_environment;
use crate::iets_bridge;
use crate::log_cmd;
use crate::mantle_ux;
use crate::mantlepkgs_cmd;
use crate::native_toolchain_closure;
use crate::nickel_export;
use crate::nix_free_demo_cmd;
#[cfg(target_os = "linux")]
use crate::nix_gateway;
use crate::nix_index_db;
use crate::nixpkgs_adhoc;
use crate::operator_contract;
use crate::operator_diagnostics;
use crate::p2p_pool_offload;
use crate::pin_import;
use crate::portable_receipt;
use crate::presentation;
use crate::profile_cli;
use crate::project_build;
use crate::project_cmd;
use crate::protected_exec;
use crate::realization_routing;
use crate::release_cmd;
use crate::remote_build;
use crate::remote_failure_debug;
use crate::remote_failure_replay_identity;
use crate::remote_farm_config;
use crate::remote_service_secrets;
use crate::remote_telemetry_export;
use crate::remote_test_interruption;
use crate::remote_trace_context;
use crate::rust_plan;
use crate::rust_plan_execution;
use crate::rust_source_provider;
use crate::rust_source_provider_scratch;
use crate::self_build;
use crate::semantic_graph_cmd;
use crate::shared_rust_signing_key;
use crate::shell_cmd;
use crate::source_built_fixed_point_shell;
use crate::source_built_fixed_point_trust_report;
use crate::source_bundle;
use crate::source_root_capability;
use crate::source_root_provider_flow;
use crate::source_toolchain_closure;
use crate::stagex_provider;
use crate::store_cmd;
use crate::store_delta_cmd::StoreDeltaAction;
use crate::structured_refactor;
use crate::test_cli;
use crate::test_sentinel;
use crate::transcript_cmd;
use crate::trusted_keys;
use crate::wasm_component_cmd;
pub(crate) const EXPECTED_RUN_OUTCOME_COUNT: usize = 1;
const DEFAULT_SUBSTITUTER_COUNT: u32 = 0;
const EMPTY_TRUSTED_PUBLIC_KEY_COUNT: usize = 0;
const REMOTE_CLIENT_BUILD_REPORT_SCHEMA: &str = "mantle-remote-client-build-v1";
pub(crate) const BUILD_JSON_REPORT_SCHEMA: &str = "crunch-build-report-v1";
const REMOTE_BUILD_HERMETICITY_MODE: &str = "practical";
const REMOTE_TRANSFER_INTERRUPTION_REASON_FRAGMENT: &str = "transfer-interrupted-after-checkpoint";
const REMOTE_FAILURE_REPLAY_LEASE_SECS: u64 = 3_600;
const SOURCE_BUILT_FIXED_POINT_ELAPSED_SECONDS_MAX_DEFAULT: u64 = 86_400;
const SOURCE_BUILT_FIXED_POINT_DISK_BYTES_MAX_DEFAULT: u64 = 1_099_511_627_776;
const SOURCE_BUILT_FIXED_POINT_PROTECTED_EXEC_EVENTS_MAX_DEFAULT: u32 = 524_288;
const SOURCE_BUILT_FIXED_POINT_SOURCE_RECORDS_MAX_DEFAULT: u32 = 65_536;
const SOURCE_BUILT_FIXED_POINT_JOBS_DEFAULT: u32 = 4;
use clap::Command as ClapCommand;
use clap::CommandFactory;
use clap::Parser;
use clap::Subcommand;
use clap::ValueEnum;
use mantle_application_contract::ApplicationOutcome;
use mantle_application_contract::CommandFamily;
use mantle_application_contract::EffectId;
use mantle_application_contract::EffectKind;
use mantle_application_contract::EffectMeasure;
use mantle_application_contract::EffectOutput;
use mantle_application_contract::EffectSpec;
use mantle_application_contract::ExpectedOutput;
use mantle_application_contract::Observation;
use mantle_application_contract::ObservationStatus;
use mantle_application_contract::ProjectOperation;
use mantle_application_contract::classify_observations;
use mantle_application_contract::plan_effects;

#[cfg(unix)]
pub(crate) use crate::build_cmd::BuildOutputMode;
use crate::build_cmd::admit_state_dir_with_observation;
use crate::build_cmd::build_import_paths;
use crate::errors::RunError;
use crate::foreign_import_cmd::ForeignImportAction;
use crate::mantlepkgs_cmd::MantlepkgsAction;
use crate::nix_free_demo_cmd::NixFreeDemoAction;
use crate::operator_diagnostics::DoctorProfile;
use crate::operator_diagnostics::RuntimeFingerprintModeFields;

#[derive(Parser, Debug)]
#[command(
    name = "mantle",
    bin_name = "mantle",
    version,
    about = "Mantle — hermetic, zero-Nix builds, devshells, and instant packages",
    after_help = "Quick start:\n  mantle setup --apply        Configure shell hooks, shims, and nix-index\n  mantle status               One-screen store, daemon, and project dashboard\n  mantle try rg -- --version  Run any nixpkgs binary instantly (auto-resolves attrs)\n  mantle search ripgrep       Search local store & indexed nixpkgs binaries\n  mantle add jq ripgrep       Add packages to mantle.ncl / crunch.ncl\n  mantle mount omnibin --mountpoint /tmp/omnibin\n\nRun 'mantle plumbing' to list all advanced, bootstrap, and compat commands."
)]
pub(crate) struct Args {
    /// Enable verbose logging
    #[arg(short, long, global = true)]
    pub(crate) verbose: bool,

    /// Log level (trace, debug, info, warn, error)
    #[arg(long, global = true)]
    pub(crate) log_level: Option<String>,

    /// Emit machine-readable JSON output
    #[arg(long, global = true)]
    pub(crate) json: bool,

    /// Where to export final build outputs on disk. Intermediate
    /// deps stay in castore. Source inputs always come from /nix/store.
    /// If not writable, builds still succeed (outputs in castore).
    #[arg(long, global = true, default_value = "/nix/store", help_heading = "Advanced Options")]
    pub(crate) store: PathBuf,

    /// Logical store path prefix for derivation hashes. All output
    /// paths and ATerm hashes are computed against this prefix.
    /// Default: /mantle/store. Auto-enabled for nixpkgs#/flake targets.
    #[arg(
        long,
        global = true,
        default_value = "/mantle/store",
        help_heading = "Advanced Options"
    )]
    pub(crate) store_prefix: String,

    /// Shorthand for --store-prefix=/nix/store (auto-enabled for nixpkgs#/flake targets).
    #[arg(long, global = true, help_heading = "Advanced Options")]
    pub(crate) nix_compat: bool,

    /// State directory for pathinfo.redb, blobs, and logs.
    #[arg(long, global = true, help_heading = "Advanced Options")]
    pub(crate) state_dir: Option<PathBuf>,

    /// Operator-owned endpoint binding configuration for production remote operations.
    #[arg(long, global = true, help_heading = "Advanced Options")]
    pub(crate) remote_binding_config: Option<PathBuf>,

    /// Durable store backend (snix or casita).
    #[arg(long, global = true, default_value = "snix", help_heading = "Advanced Options")]
    pub(crate) store_backend: crunch_store::StoreBackend,

    /// Ordered list of read-only base store state directories for overlay
    /// composition. Declared in priority order (base A before base B).
    #[arg(long = "base-store", global = true, help_heading = "Advanced Options")]
    pub(crate) base_stores: Vec<PathBuf>,

    #[command(subcommand)]
    pub(crate) command: Command,
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RustLocalCacheMode {
    Off,
    Read,
    ReadWrite,
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RustSharedCacheMode {
    Off,
    Read,
    ReadWrite,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum OperatorContractMode {
    RawDescriptors,
    Catalog,
    Reference,
    Workflow,
    Check,
}

#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MeshOffloadModeArg {
    /// Execute locally only (unless `quorum_threshold >= 2` with configured peers).
    LocalOnly,
    /// Prefer remote gRPC peers; fall back to local execution if peers are unreachable.
    Auto,
    /// Always dispatch to remote gRPC peers (never build locally).
    Always,
}

impl MeshOffloadModeArg {
    pub(crate) fn into_mesh_offload_mode(self) -> crate::nix_grpc_builder::MeshOffloadMode {
        match self {
            Self::LocalOnly => crate::nix_grpc_builder::MeshOffloadMode::LocalOnly,
            Self::Auto => crate::nix_grpc_builder::MeshOffloadMode::Auto,
            Self::Always => crate::nix_grpc_builder::MeshOffloadMode::Always,
        }
    }
}

#[derive(Subcommand, Debug)]
pub(crate) enum RustCacheAction {
    /// Serve bounded rustc wrapper requests from one user-owned cache daemon.
    Serve {
        /// Exported and reviewed daemon policy JSON.
        #[arg(long)]
        policy: PathBuf,

        /// Directory for content-addressed wrapper receipts.
        #[arg(long)]
        receipt_dir: PathBuf,

        /// Stop after one accepted connection. Intended for tests.
        #[arg(long)]
        once: bool,
    },

    /// Serve the Tailscale-only HTTP CAS (`:7780`) backed by a content-addressed directory store.
    CasServe {
        /// IPv4 Tailscale (`100.64.0.0/10`) or loopback (`127.0.0.1`) bind address (`<ip:port>`).
        #[arg(long)]
        bind: SocketAddr,

        /// Directory storing sharded CAS objects (`<dir>/objects/<aa>/<64-hex>`).
        #[arg(long)]
        store: PathBuf,

        /// Optional IPv4 private LAN (RFC 1918), Tailscale (`100.64.0.0/10`), or loopback
        /// (`127.0.0.1`) UDP bind address for Ed25519-pinned QUIC/TLS 1.3 `/onix/mantle-cas/1`.
        #[arg(long)]
        iroh_bind: Option<SocketAddr>,

        /// Optional persisted Ed25519 signing key file for `--iroh-bind` (auto-generated if
        /// absent).
        #[arg(long)]
        iroh_secret_key: Option<PathBuf>,

        /// Optional `kiln.mantle-cas-peers.v1` manifest enabling bounded 1-hop read-through peer
        /// fetch.
        #[arg(long)]
        peers: Option<PathBuf>,

        /// Local host name excluded from `--peers` read-through lookup.
        #[arg(long)]
        host: Option<String>,
    },

    /// Fetch and BLAKE3-verify a CAS object from ranked Tailscale fleet peers.
    CasFetch {
        /// Path to the `kiln.mantle-cas-peers.v1` fleet peer manifest JSON.
        #[arg(long)]
        peers: PathBuf,

        /// Local host name (excluded from remote peer lookup).
        #[arg(long)]
        host: String,

        /// 64-character lowercase hex BLAKE3 CAS object digest.
        #[arg(long)]
        object: String,

        /// Output path to atomically write the verified object bytes.
        #[arg(long)]
        out: PathBuf,

        /// Optional peer capability preference (e.g. `nix-eval`, `rust-cache`).
        #[arg(long)]
        capability: Option<String>,
    },

    /// Transparent `cache.nixos.org` -> Aspen LAN QUIC CAS pull-through (Verus-verified
    /// fail-closed).
    CasPullThrough {
        /// 32-char nixbase32 Nix store hash or full `/nix/store/<hash>-<name>` path.
        #[arg(long = "store-hash")]
        store_hash: String,

        /// Path to the `kiln.mantle-cas-peers.v1` fleet peer manifest JSON.
        #[arg(long)]
        peers: PathBuf,

        /// Local host name (excluded from remote peer lookup).
        #[arg(long)]
        host: String,

        /// Upstream Nix binary cache base URL (defaults to `https://cache.nixos.org`).
        #[arg(long, default_value = crate::nix_accel_cmd::DEFAULT_UPSTREAM_NIX_CACHE)]
        upstream: String,

        /// Optional output path to write the verified decompressed NAR bytes.
        #[arg(long)]
        out: Option<PathBuf>,

        /// Bypass local `/nix/store` check to force Aspen LAN QUIC / upstream pull-through.
        #[arg(long = "skip-local-store")]
        skip_local_store: bool,
    },

    /// Pooled-QUIC fleet `RUSTC_WRAPPER` governed by Verus-verified BLAKE3 admission.
    RustcWrap {
        /// Optional path to `kiln.mantle-cas-peers.json` for fleet QUIC sharing.
        #[arg(long)]
        peers: Option<PathBuf>,

        /// Optional local host name (required when `--peers` is set).
        #[arg(long)]
        host: Option<String>,

        /// Bypass local disk cache (forces pooled Aspen LAN QUIC or local `rustc`).
        #[arg(long = "skip-local-cache")]
        skip_local_cache: bool,

        /// Compiler binary followed by compiler arguments (`-- rustc ...`).
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        command: Vec<String>,
    },

    /// Push a local file (BLAKE3-addressed) to a ranked or explicit fleet CAS peer.
    CasPush {
        /// Path to the `kiln.mantle-cas-peers.v1` fleet peer manifest JSON.
        #[arg(long)]
        peers: PathBuf,

        /// Local host name (excluded from remote peer selection).
        #[arg(long)]
        host: String,

        /// Local file whose bytes are BLAKE3-hashed and pushed as a CAS object.
        #[arg(long)]
        file: PathBuf,

        /// Optional explicit target peer host name (must exist in `--peers` and differ from
        /// `--host`).
        #[arg(long)]
        peer: Option<String>,

        /// Optional peer capability preference when `--peer` is omitted (e.g. `nix-eval`,
        /// `rust-cache`).
        #[arg(long)]
        capability: Option<String>,
    },

    /// Export one or more store path closures and push the verified archive over
    /// Ed25519-pinned Iroh QUIC (or fleet CAS peers).
    CasPushStore {
        /// Direct Ed25519-pinned Iroh QUIC peer URI (`iroh://<64-hex>@<ip>[:<port>]`).
        #[arg(long, conflicts_with_all = ["peers", "host", "peer", "capability"])]
        to: Option<String>,

        /// Path to the `kiln.mantle-cas-peers.v1` fleet peer manifest JSON.
        #[arg(long, requires = "host", conflicts_with = "to")]
        peers: Option<PathBuf>,

        /// Local host name (excluded from remote peer selection when `--peers` is used).
        #[arg(long, requires = "peers", conflicts_with = "to")]
        host: Option<String>,

        /// Optional explicit target peer host name (must exist in `--peers` and differ from
        /// `--host`).
        #[arg(long, requires = "peers", conflicts_with = "to")]
        peer: Option<String>,

        /// Optional peer capability preference when `--peers` is used without `--peer`.
        #[arg(long, requires = "peers", conflicts_with = "to")]
        capability: Option<String>,

        /// Include unsigned store paths in the exported archive.
        #[arg(long)]
        trust_unsigned: bool,

        /// Logical store paths (`<store-dir>/<hash>-<name>` or `<hash>-<name>`) to export and push.
        #[arg(required = true)]
        paths: Vec<String>,
    },

    /// Fetch a BLAKE3-addressed store closure archive over Ed25519-pinned Iroh QUIC
    /// (or fleet CAS peers) and import it into the local Mantle store.
    CasPullStore {
        /// Direct Ed25519-pinned Iroh QUIC peer URI (`iroh://<64-hex>@<ip>[:<port>]`).
        #[arg(long, conflicts_with_all = ["peers", "host", "capability"])]
        from: Option<String>,

        /// Path to the `kiln.mantle-cas-peers.v1` fleet peer manifest JSON.
        #[arg(long, requires = "host", conflicts_with = "from")]
        peers: Option<PathBuf>,

        /// Local host name (excluded from remote peer lookup when `--peers` is used).
        #[arg(long, requires = "peers", conflicts_with = "from")]
        host: Option<String>,

        /// 64-character lowercase hex BLAKE3 CAS object digest of the store archive.
        #[arg(long)]
        object: String,

        /// Optional peer capability preference when `--peers` is used.
        #[arg(long, requires = "peers", conflicts_with = "from")]
        capability: Option<String>,

        /// Trusted public keys for signature verification (name:base64).
        #[arg(long, value_delimiter = ',')]
        trusted_public_keys: Vec<String>,

        /// Accept unsigned/unverified PathInfo entries in the imported archive.
        #[arg(long)]
        trust_unsigned: bool,

        /// Persist into castore and PathInfo without materializing files under `--store`.
        #[arg(long)]
        no_materialize: bool,
    },

    /// Emit shell environment exports activating `mantle-rustc-wrapper` and fleet P2P rust-cache.
    Activate {
        /// Output shell format (`sh`, `bash`, `zsh`, `fish`, `nu`, `json`).
        #[arg(long, default_value = "sh")]
        format: String,

        /// Fleet P2P `crunch-rust-cache` peer endpoints (repeatable).
        #[arg(long = "peer")]
        peers: Vec<String>,

        /// Disable `.rmeta` ABI early-cutoff downstream rebuild elision.
        #[arg(long)]
        no_early_cutoff: bool,

        /// Disable canonical ELF build-id / archive normalization.
        #[arg(long)]
        no_canonical_elf: bool,

        /// Minimum number of agreeing P2P cache peers for quorum-verified promotion (`0` =
        /// disabled).
        #[arg(long, default_value_t = 1)]
        quorum_peers: usize,
    },

    /// Inspect local rust-cache storage metrics and probe configured fleet P2P peers.
    FleetStatus {
        /// Fleet P2P `crunch-rust-cache` peer endpoints (repeatable).
        #[arg(long = "peer")]
        peers: Vec<String>,
    },

    /// Partially evaluate Rust `build.rs` scripts (`capture` / `replay` / `verify`) with BLAKE3
    /// equivalence witnesses.
    BuildScriptPe {
        #[command(subcommand)]
        action: BuildScriptPeAction,
    },

    /// Probe all fleet CAS peers concurrently over Ed25519-pinned Iroh QUIC and emit health
    /// rankings.
    MeshProbe {
        /// Path to fleet CAS peer manifest JSON (e.g. `/etc/kiln/mantle-cas-peers.json`)
        #[arg(long)]
        peers: PathBuf,

        /// Local host name (excluded from remote peer probes)
        #[arg(long)]
        host: String,

        /// Per-peer probe timeout in milliseconds
        #[arg(long = "timeout-ms", default_value_t = 1200)]
        timeout_ms: u64,

        /// Optional JSON output path for the sealed mesh health snapshot
        #[arg(long)]
        out: Option<PathBuf>,
    },

    /// Check whether a Rust source file's public ABI changed since the prior build (Verus-verified
    /// early cutoff).
    AbiCutoff {
        /// Logical cache key for the target crate/file
        #[arg(long)]
        key: String,

        /// Path to the Rust source file to analyze
        #[arg(long)]
        file: PathBuf,

        /// Optional compiler/flags salt mixed into the ABI digest
        #[arg(long, default_value = "")]
        salt: String,
    },

    /// Materialize a directory tree using Verus-governed zero-copy strategy (FICLONE / hardlink /
    /// deferred).
    Materialize {
        /// Source directory tree
        #[arg(long)]
        src: PathBuf,

        /// Destination directory tree
        #[arg(long)]
        dst: PathBuf,

        /// Target tree is immutable (allows zero-copy hardlinks when FICLONE is unavailable)
        #[arg(long)]
        immutable: bool,

        /// Emit a deferred CAS handle manifest without copying bytes locally
        #[arg(long)]
        deferred: bool,
    },

    /// FastCDC content-defined delta sync of a file over pooled Ed25519 Aspen LAN QUIC.
    CdcSync {
        /// Local file to chunk and delta-sync
        #[arg(long)]
        file: PathBuf,

        /// Logical base key identifying the artifact lineage
        #[arg(long)]
        key: String,

        /// Path to the `kiln.mantle-cas-peers.v1` fleet peer manifest JSON
        #[arg(long)]
        peers: PathBuf,

        /// Local host name (excluded from remote peer selection)
        #[arg(long)]
        host: String,
    },

    /// Reconstruct a local file from a FastCDC manifest by fetching only missing delta chunks over
    /// Aspen LAN QUIC.
    CdcHydrate {
        /// Logical base key identifying the artifact lineage
        #[arg(long)]
        key: String,

        /// Destination file path to reconstruct atomically
        #[arg(long)]
        out: PathBuf,

        /// Path to the `kiln.mantle-cas-peers.v1` fleet peer manifest JSON
        #[arg(long)]
        peers: PathBuf,

        /// Local host name (excluded from remote peer selection)
        #[arg(long)]
        host: String,
    },

    /// Multi-crate parallel Rust workspace build with Verus ABI early cutoff, `.rmeta` pipelining,
    /// and pooled Aspen QUIC hydration.
    FleetBuild {
        /// Path to the Rust workspace directory containing `Cargo.toml`
        #[arg(long)]
        workspace: PathBuf,

        /// Output directory for compiled/hydrated `.rlib` artifacts
        #[arg(long = "out-dir")]
        out_dir: PathBuf,

        /// Optional path to `rustc` binary (defaults to `rustc`)
        #[arg(long, default_value = "rustc")]
        rustc: String,

        /// Optional path to the `kiln.mantle-cas-peers.v1` fleet peer manifest JSON
        #[arg(long)]
        peers: Option<PathBuf>,

        /// Optional local host name (used with `--peers`)
        #[arg(long)]
        host: Option<String>,

        /// Bypass local disk cache (force Aspen LAN QUIC or local `rustc`)
        #[arg(long = "skip-local-cache")]
        skip_local_cache: bool,

        /// Enable Verus-verified ABI early cutoff to skip downstream rebuilds on private edits
        #[arg(long = "abi-cutoff")]
        abi_cutoff: bool,

        /// Enable `.rmeta`-first metadata pipelining and Aspen `Rmeta` publication
        #[arg(long)]
        pipelined: bool,

        /// Disable Linux Landlock + CLONE_NEWNET kernel sandbox (enabled by default)
        #[arg(long = "no-sandbox")]
        no_sandbox: bool,

        /// Dispatch eligible inline-QUIC library crates to a remote Aspen peer (`POST
        /// /v1/exec/rustc`)
        #[arg(long = "remote-exec")]
        remote_exec: bool,
    },

    /// Adversarial double-build reproducibility verifier (builds workspace twice from distinct
    /// paths and enforces Verus-verified BLAKE3 bit-identity quorum).
    ReproVerify {
        /// Path to the Rust workspace directory containing `Cargo.toml`
        #[arg(long)]
        workspace: PathBuf,

        /// Output base directory for the alpha/omega reproducibility build trees
        #[arg(long = "out-dir")]
        out_dir: PathBuf,

        /// Optional path to `rustc` binary (defaults to `rustc`)
        #[arg(long)]
        rustc: Option<String>,

        /// Disable Linux Landlock + CLONE_NEWNET kernel sandbox (enabled by default)
        #[arg(long = "no-sandbox")]
        no_sandbox: bool,

        /// Optional path to `kiln.mantle-cas-peers.v1` fleet peer manifest JSON for 2-host
        /// cross-builder Ed25519 quorum verification
        #[arg(long)]
        peers: Option<PathBuf>,

        /// Optional local host name (used with `--peers`)
        #[arg(long)]
        host: Option<String>,
    },

    /// Drop-in Cargo accelerator using pure-Rust `RUSTC_WRAPPER` pooled-QUIC fleet caching.
    CargoAccel {
        /// Path to the Cargo workspace directory containing `Cargo.toml`
        #[arg(long)]
        workspace: PathBuf,

        /// Optional path to `kiln.mantle-cas-peers.v1` fleet peer manifest JSON
        #[arg(long)]
        peers: Option<PathBuf>,

        /// Optional local host name (used with `--peers`)
        #[arg(long)]
        host: Option<String>,

        /// Bypass local disk cache (force Aspen LAN QUIC or local `rustc`)
        #[arg(long = "skip-local-cache")]
        skip_local_cache: bool,

        /// Arguments passed to `cargo` (e.g. `-- build --release --offline`)
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        cargo_args: Vec<String>,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum WatchAction {
    /// Query the in-memory `inotify` watch DAG for a workspace root (zero-stat null build in
    /// `fast-daemon`, cold scan fallback in `mantle`).
    Query {
        /// Workspace root directory to watch/query
        root: PathBuf,

        /// Force a full rescan instead of using the incremental dirty frontier
        #[arg(long = "force-full")]
        force_full: bool,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum AspenMeshAction {
    /// Probe the live Iroh mesh and emit a sealed Aspen / Molten dataspace snapshot.
    DataspaceEmit {
        #[arg(long)]
        peers: PathBuf,

        #[arg(long)]
        host: String,

        #[arg(long = "timeout-ms", default_value_t = 1200)]
        timeout_ms: u64,

        #[arg(long = "minify-plan")]
        minify_plan: Option<PathBuf>,

        #[arg(long)]
        out: Option<PathBuf>,
    },

    /// Partition a Mantlepkgs MinifyPlan across live Aspen peers and mint attenuated build tickets.
    DagPlan {
        #[arg(long = "minify-plan")]
        minify_plan: PathBuf,

        #[arg(long)]
        dataspace: PathBuf,

        #[arg(long)]
        out: Option<PathBuf>,
    },

    /// Fail-closed canary rollout admission gated by verified witnesses and live peer quorum.
    CanaryAdmit {
        #[arg(long)]
        dataspace: PathBuf,

        #[arg(long = "witness")]
        witnesses: Vec<PathBuf>,

        #[arg(long = "min-live-peers", default_value_t = 1)]
        min_live_peers: u32,

        #[arg(long)]
        out: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum BuildScriptPeAction {
    /// Execute one compiled `build.rs`, freeze its directives + CAS-backed `OUT_DIR`, and seal the
    /// entry.
    Capture {
        #[arg(long = "crate-name")]
        crate_name: String,

        #[arg(long = "crate-version", default_value = "0.1.0")]
        crate_version: String,

        #[arg(long = "manifest-dir")]
        manifest_dir: PathBuf,

        #[arg(long = "build-script-bin")]
        build_script_bin: PathBuf,

        #[arg(long, default_value = "x86_64-unknown-linux-gnu")]
        target: String,

        #[arg(long, default_value = "x86_64-unknown-linux-gnu")]
        host: String,

        #[arg(long, default_value = "dev")]
        profile: String,

        #[arg(long = "opt-level", default_value = "0")]
        opt_level: String,

        #[arg(long = "feature")]
        features: Vec<String>,

        #[arg(long = "out-dir")]
        out_dir: PathBuf,

        #[arg(long = "cas-dir")]
        cas_dir: PathBuf,

        #[arg(long = "entry-out")]
        entry_out: PathBuf,

        /// Optional fleet peer manifest JSON to replicate `OUT_DIR` blobs over Iroh QUIC
        #[arg(long)]
        peers: Option<PathBuf>,

        /// Local fleet hostname used when replicating `OUT_DIR` blobs over `--peers`
        #[arg(long = "peer-host")]
        peer_host: Option<String>,
    },

    /// Replay a frozen `build.rs` entry into `OUT_DIR` with fail-closed platform/file/env drift
    /// verification.
    Replay {
        #[arg(long)]
        entry: PathBuf,

        #[arg(long = "manifest-dir")]
        manifest_dir: PathBuf,

        #[arg(long = "out-dir")]
        out_dir: PathBuf,

        #[arg(long = "cas-dir")]
        cas_dir: PathBuf,

        /// Optional fleet peer manifest JSON for Iroh QUIC read-through fetch on local CAS miss
        #[arg(long)]
        peers: Option<PathBuf>,

        /// Local fleet hostname used for Iroh QUIC read-through fetch
        #[arg(long = "peer-host")]
        peer_host: Option<String>,

        /// Emit exact captured `cargo:` directives to stdout instead of a summary.
        #[arg(long = "emit-stdout")]
        emit_stdout: bool,
    },

    /// Run live `build.rs` capture + frozen replay and emit a bit-identical BLAKE3 equivalence
    /// witness.
    Verify {
        #[arg(long = "crate-name")]
        crate_name: String,

        #[arg(long = "crate-version", default_value = "0.1.0")]
        crate_version: String,

        #[arg(long = "manifest-dir")]
        manifest_dir: PathBuf,

        #[arg(long = "build-script-bin")]
        build_script_bin: PathBuf,

        #[arg(long, default_value = "x86_64-unknown-linux-gnu")]
        target: String,

        #[arg(long, default_value = "x86_64-unknown-linux-gnu")]
        host: String,

        #[arg(long, default_value = "dev")]
        profile: String,

        #[arg(long = "opt-level", default_value = "0")]
        opt_level: String,

        #[arg(long = "feature")]
        features: Vec<String>,

        #[arg(long = "cas-dir")]
        cas_dir: PathBuf,

        #[arg(long = "witness-out")]
        witness_out: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum CompatCommand {
    /// Zero-Nix drop-in `devenv` compatibility shim (`direnvrc`, `version`, `info`,
    /// `print-dev-env`, `shell`, `tasks`, `up`, `processes`)
    #[command(disable_help_flag = true)]
    Devenv {
        /// Arguments passed verbatim to the zero-Nix `devenv` compat handler
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },

    /// Zero-Nix drop-in `nix` compatibility shim (`develop`, `print-dev-env`, `shell`, `run`,
    /// `--version`)
    #[command(disable_help_flag = true)]
    Nix {
        /// Arguments passed verbatim to the zero-Nix `nix` compat translator
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },

    /// Zero-Nix drop-in `nix-shell` compatibility shim (`-p`, `--run`, `--command`, `--pure`,
    /// `--version`)
    #[command(name = "nix-shell", disable_help_flag = true)]
    NixShell {
        /// Arguments passed verbatim to the zero-Nix `nix-shell` compat translator
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },

    /// Zero-Nix drop-in `nix-store` compatibility shim (`--query`, `--dump`, `--restore`, `--add`,
    /// `--realise`, `--version`)
    #[command(name = "nix-store", disable_help_flag = true)]
    NixStore {
        /// Arguments passed verbatim to the zero-Nix `nix-store` compat handler
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },

    /// Zero-Nix drop-in `nix-prefetch-url` compatibility shim (`--type`, `--unpack`,
    /// `--print-path`, `--name`)
    #[command(name = "nix-prefetch-url", disable_help_flag = true)]
    NixPrefetchUrl {
        /// Arguments passed verbatim to the zero-Nix `nix-prefetch-url` compat handler
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },

    /// Atomically install guarded `devenv`, `nix`, `nix-shell`, `nix-store`, and `nix-prefetch-url`
    /// POSIX shims into a bin directory
    Install {
        /// Target bin directory (default: `$HOME/.local/bin`)
        #[arg(long)]
        bin_dir: Option<PathBuf>,

        /// Compat mode embedded into installed shims (`hybrid` falls back to upstream `nix`;
        /// `strict` enforces zero-Nix mode)
        #[arg(long, default_value = "hybrid")]
        mode: String,

        /// Overwrite existing non-Mantle binaries at target paths
        #[arg(long)]
        force: bool,
    },

    /// Safely remove ONLY Mantle-managed `# mantle-compat-shim-v1` shims from a bin directory
    Uninstall {
        /// Target bin directory (default: `$HOME/.local/bin`)
        #[arg(long)]
        bin_dir: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum NixpkgsIndexCommand {
    /// Synchronize the persistent local nixpkgs index from OnixOS/structured catalogs and live
    /// Hydra
    Sync {
        /// Target system triple (default: current host system, e.g. `x86_64-linux`)
        #[arg(long)]
        system: Option<String>,

        /// Structured catalog JSON file(s) to seed into the local index (repeatable)
        #[arg(long = "catalog")]
        catalogs: Vec<PathBuf>,

        /// Override output index JSON path
        #[arg(long)]
        output: Option<PathBuf>,

        /// Seed from local catalogs only without querying live Hydra
        #[arg(long)]
        offline: bool,

        /// Optional nixpkgs package attribute names to resolve live from Hydra
        attrs: Vec<String>,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum NixIndexCommand {
    /// Locate nixpkgs attribute(s) providing an executable binary name (sub-5ms offline binary
    /// search)
    Locate {
        /// Target system triple (default: current host system, e.g. `x86_64-linux`)
        #[arg(long)]
        system: Option<String>,

        /// Override canonical nix-index JSON path
        #[arg(long)]
        index: Option<PathBuf>,

        /// Executable binary name to locate (e.g. `rg`, `dig`)
        binary: String,
    },

    /// Build a local canonical nix-index database by scanning store directories and catalogs
    Build {
        /// Store directory to scan for `*/bin/*` executables (repeatable; defaults to `/nix/store`
        /// and user-store)
        #[arg(long = "store-dir")]
        store_dir: Vec<PathBuf>,

        /// Structured package catalog or existing nix-index file to seed (repeatable)
        #[arg(long = "catalog")]
        catalog: Vec<PathBuf>,

        /// Override output canonical nix-index JSON path
        #[arg(long)]
        output: Option<PathBuf>,

        /// Target system triple when deriving the default output path
        #[arg(long)]
        system: Option<String>,
    },

    /// Download and install an upstream `nix-index-database` archive or index into the local cache
    Sync {
        /// Optional source URL (`https://...`, `file://...`, or local path; defaults to nix-index-database release)
        #[arg(long)]
        url: Option<String>,

        /// Override output canonical nix-index JSON path
        #[arg(long)]
        output: Option<PathBuf>,

        /// Target system triple (default: current host system, e.g. `x86_64-linux`)
        #[arg(long)]
        system: Option<String>,
    },

    /// Emit a `command-not-found` shell hook (`bash`, `zsh`, or `fish`) backed by `mantle nix-index
    /// locate`
    Hook {
        /// Target shell (`bash`, `zsh`, or `fish`)
        #[arg(value_name = "SHELL")]
        shell: String,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum DirenvCommand {
    /// Fast-path content-addressed shell environment export (sub-5ms warm cache hit, zero
    /// `.direnv/` clutter)
    Export {
        /// Target shell export format (`sh`, `bash`, `zsh`, `fish`, `nu`, `json`)
        #[arg(long, default_value = "sh")]
        format: String,

        /// DevShell selector name (e.g. `default` or `.#dev`)
        #[arg(long)]
        selector: Option<String>,

        /// Explicit flake devShell lock path (`.mantle/devshell-lock/<name>.json`)
        #[arg(long)]
        from_flake_lock: Option<PathBuf>,

        /// Explicit `devenv` project directory or capture path
        #[arg(long)]
        from_devenv: Option<PathBuf>,

        /// Bypass the XDG content-addressed direnv cache
        #[arg(long)]
        no_cache: bool,

        /// Additional positional selector or pass-through arguments included in cache key
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra_args: Vec<String>,
    },

    /// Emit a direct zero-direnv native shell auto-activation hook (`nu`, `zsh`, `fish`, `bash`,
    /// `sh`)
    Hook {
        /// Target shell (`nu`, `zsh`, `fish`, `bash`, `sh`)
        #[arg(value_name = "SHELL")]
        shell: String,
    },
}

#[derive(clap::Args, Debug, Clone, Copy)]
pub(crate) struct GraphBounds {
    #[arg(long, default_value_t = 65_536)]
    pub(crate) max_nodes: u32,
    #[arg(long, default_value_t = 262_144)]
    pub(crate) max_edges: u32,
    #[arg(long, default_value_t = 1_048_576)]
    pub(crate) max_steps: u32,
    #[arg(long, default_value_t = 4096)]
    pub(crate) max_depth: u32,
}

impl From<GraphBounds> for mantle_application_contract::inspection::QueryLimits {
    fn from(bounds: GraphBounds) -> Self {
        Self {
            nodes: bounds.max_nodes,
            edges: bounds.max_edges,
            steps: bounds.max_steps,
            depth: bounds.max_depth,
        }
    }
}

// CLI variants retain their complete clap payloads to preserve flag and help compatibility.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand, Debug)]
pub(crate) enum Command {
    /// Evaluate and build derivation(s).
    ///
    /// With no arguments: builds the default package from the compatibility-named crunch.ncl
    /// package root. With a .ncl file: builds derivations from that file.
    /// With .#name: builds a named output from the compatibility-named crunch.ncl package root.
    Build {
        /// Path to a .ncl file, or .#name selector, or omit for project default
        file: Option<PathBuf>,

        /// Additional import paths for Nickel
        #[arg(long = "import-path", short = 'I')]
        import_paths: Vec<PathBuf>,

        /// Auto-fix FOD hash mismatches by rewriting the .ncl source
        #[arg(long)]
        fix: bool,

        /// Automatically rewrite FOD hash mismatches in the .ncl source and retry the build (up to
        /// 3 passes)
        #[arg(long)]
        fix_hashes: bool,

        /// Show planned per-root actions without building or mutating local store state
        #[arg(long)]
        plan: bool,

        /// Rebuild an explicit Nickel file when it or its imports change (local sandbox only)
        #[arg(
            long,
            conflicts_with_all = [
                "fix", "fix_hashes", "plan", "offline_source_preflight", "offline_source_manifest", "offline_source_manifest_blake3", "interchange_dir",
                "causal_trace", "evaluation_stream", "impure", "builder",
                "ticket_fd", "builder_program", "builder_args", "trusted_builder_keys",
                "remote_delta", "remote_observability_config",
            ]
        )]
        watch: bool,

        /// Reuse independent imported root evaluations within the local watch session
        #[arg(long, requires = "watch")]
        incremental: bool,

        /// Require imported source state for selected roots before planning or building
        #[arg(long)]
        offline_source_preflight: bool,

        /// Signed store catalog of all lock-driven child fixed-output sources
        #[arg(long, requires = "offline_source_manifest_blake3",
              conflicts_with_all = ["fix", "fix_hashes", "plan", "watch", "builder", "impure", "trust_unsigned", "evaluation_stream"])]
        offline_source_manifest: Option<PathBuf>,

        /// Out-of-band BLAKE3 of the signed, complete child-source catalog
        #[arg(long, requires = "offline_source_manifest")]
        offline_source_manifest_blake3: Option<String>,

        /// Directory for owner-emitted build interchange records
        #[arg(long = "interchange-dir")]
        interchange_dir: Option<PathBuf>,

        /// Write an opt-in causal scheduler diagnostic under the state directory logs
        #[arg(long, conflicts_with_all = ["fix", "fix_hashes", "plan", "builder", "evaluation_stream"])]
        causal_trace: bool,

        /// Emit the bounded mantle-evaluation-stream-v1 NDJSON contract on stdout
        #[arg(long, conflicts_with_all = ["fix", "fix_hashes", "plan", "builder"])]
        evaluation_stream: bool,

        /// Explicit execution-only compiler cache/socket policy JSON (local, non-proof builds only)
        #[arg(long, conflicts_with_all = ["plan", "watch", "builder", "strict_hermetic", "offline_source_manifest"])]
        compile_driver_runtime: Option<PathBuf>,

        /// Collect local Rust wait observations outside store/output identity
        #[arg(long, conflicts_with_all = ["plan", "watch", "builder", "strict_hermetic", "offline_source_manifest", "offline_source_preflight"])]
        rust_wait_diagnostics: Option<PathBuf>,

        /// Exact declared Cargo wait-wrapper executable (omit for per-unit helpers)
        #[arg(long, requires = "rust_wait_diagnostics")]
        rust_wait_wrapper: Option<PathBuf>,

        /// Maximum number of concurrent builds (default: CPU count, max 16)
        #[arg(short, long)]
        jobs: Option<u32>,

        /// Opt-in binary cache URLs for substitution (comma-separated; none by default)
        #[arg(long, default_value = "")]
        substituters: String,

        /// Disable remote binary cache substitution
        #[arg(long)]
        no_substitute: bool,

        /// Path to a Nix-format ed25519 signing keypair file.
        /// If omitted, auto-generates one at $CRUNCH_CONFIG_DIR/signing-key.
        #[arg(long)]
        signing_key: Option<PathBuf>,

        /// Trusted public keys for signature verification (name:base64).
        /// Overrides the default set (which includes cache.nixos.org-1).
        #[arg(long, value_delimiter = ',')]
        trusted_public_keys: Vec<String>,

        /// Accept unsigned/unverified PathInfo on cache hits.
        /// Escape hatch for migrating from unsigned stores.
        #[arg(long)]
        trust_unsigned: bool,

        /// Reject degraded hermetic behavior once strict-mode blockers exist.
        #[arg(long, conflicts_with = "impure")]
        strict_hermetic: bool,

        /// Permit ambient host dependencies; outputs are not proof-eligible.
        #[arg(long, conflicts_with = "strict_hermetic")]
        impure: bool,

        /// Remote builder endpoint id for stdio remote-build dispatch.
        #[arg(long)]
        builder: Option<String>,

        /// Caller-owned non-terminal descriptor that provides one bearer credential
        #[arg(long, requires = "builder")]
        ticket_fd: Option<i32>,

        /// Program to spawn for stdio remote-build dispatch. Defaults to this mantle binary.
        #[arg(long)]
        builder_program: Option<PathBuf>,

        /// Argument passed to --builder-program; repeat to pass multiple arguments.
        #[arg(long = "builder-arg")]
        builder_args: Vec<String>,

        /// Trusted remote builder signing key name; repeat for multiple keys.
        #[arg(long = "trusted-builder-key")]
        trusted_builder_keys: Vec<String>,

        /// Canonical quantified remote requirement JSON; never inferred from jobs or history.
        #[arg(long, conflicts_with = "watch")]
        remote_resource_requirements: Option<PathBuf>,

        /// SecretSpec metadata manifest for the local remote service
        #[arg(long, default_value = "secretspec.toml", requires = "builder")]
        remote_secret_manifest: PathBuf,

        /// Explicit SecretSpec profile for the local remote service
        #[arg(
            long,
            default_value = remote_service_secrets::REMOTE_SECRET_PRODUCTION_PROFILE,
            requires = "builder"
        )]
        remote_secret_profile: String,

        /// Explicit bounded SecretSpec provider for the local remote service
        #[arg(
            long,
            default_value = remote_service_secrets::REMOTE_SYSTEMD_CREDENTIAL_PROVIDER,
            requires = "builder"
        )]
        remote_secret_provider: String,

        /// Remote request build-time limit in seconds.
        #[arg(long, default_value_t = remote_build::DEFAULT_TICKET_BUILD_TIME_SECS)]
        remote_build_time_secs: u64,

        /// Offer bounded delta transfer with full-NAR streaming fallback to the remote builder.
        #[arg(long)]
        remote_delta: bool,

        /// Typed Nickel configuration for disabled-by-default remote telemetry and trace
        /// propagation.
        #[arg(long, requires = "builder")]
        remote_observability_config: Option<PathBuf>,

        /// Explicitly selected native worker pool for ready-goal dispatch
        #[arg(
            long,
            conflicts_with_all = [
                "builder", "watch", "impure", "strict_hermetic",
                "evaluation_stream", "compile_driver_runtime", "rust_wait_diagnostics",
                "offline_source_preflight", "fix", "fix_hashes",
            ]
        )]
        builder_pool: Option<String>,

        /// Evaluated Nickel remote-builders configuration for pool selection
        #[arg(long, requires = "builder_pool")]
        builder_config: Option<PathBuf>,

        /// Caller-owned bearer descriptor for one pool endpoint; repeat per endpoint
        #[arg(long = "builder-ticket-fd", value_name = "ENDPOINT=FD", requires = "builder_pool")]
        builder_ticket_fds: Vec<String>,

        /// Offload .ncl builds to the local Kiln P2P builder pool daemon over Unix socket
        #[arg(long, value_enum, env = "MANTLE_P2P_OFFLOAD", default_value = "never")]
        p2p_offload: p2p_pool_offload::P2pOffloadMode,

        /// Unix domain socket path for the local Kiln P2P builder pool daemon
        #[arg(long, env = "MANTLE_P2P_POOL_SOCKET", default_value = p2p_pool_offload::DEFAULT_P2P_POOL_SOCKET)]
        p2p_pool_socket: PathBuf,
    },

    /// Build a portable WebAssembly component through the pinned production cohort.
    #[command(hide = true)]
    WasmComponent {
        #[command(subcommand)]
        action: WasmComponentAction,
    },

    /// Run operator preflight checks for a workflow profile (no-mutate unless `--repair` is passed)
    Doctor {
        /// Workflow profile to check
        #[arg(long, value_enum, default_value = "build")]
        profile: DoctorProfile,
        /// Query the live daemon's non-evidence readiness channel on stderr.
        #[arg(long)]
        readiness_socket: Option<PathBuf>,
        /// Safely reap orphaned `snix-castore` FUSE mounts under `<state-dir>/build-work`
        #[arg(long)]
        repair: bool,
    },

    /// Internal command-graph export for the checked operator catalog.
    #[command(name = "__operator-contract", hide = true)]
    OperatorContract {
        /// Select the internal export or freshness operation.
        #[arg(long, value_enum)]
        mode: OperatorContractMode,
    },

    /// Import external project metadata into Mantle-owned build files
    #[command(hide = true)]
    Import {
        #[command(subcommand)]
        action: ImportAction,
    },

    /// Run a declared libtest target through strict signed build admission.
    Test {
        #[command(flatten)]
        request: test_cli::TestArgs,
    },

    /// Compose exact admitted packages into atomic, retained user generations.
    Profile {
        #[command(flatten)]
        request: profile_cli::ProfileArgs,
    },

    /// Export, verify, or replay an immutable Cargo-planned build bundle.
    #[command(hide = true)]
    CargoBuildBundle {
        #[command(subcommand)]
        action: cargo_build_bundle_cmd::CargoBuildBundleAction,
    },

    /// Plan or explicitly apply project-declared generated files
    #[command(hide = true)]
    Filegen {
        #[command(subcommand)]
        action: FilegenCommandAction,
    },

    /// Show a semantic build graph rooted at an output/proof/source identity or alias
    Graph {
        /// Identity or alias to use as the graph root
        root: String,

        /// Semantic graph JSON file (default: <state-dir>/semantic-graph.json)
        #[arg(long = "graph-file")]
        graph_file: Option<PathBuf>,
        /// Traverse directed dependencies rather than connected provenance.
        #[arg(long, conflicts_with_all = ["path_to", "compare_configuration"])]
        dependencies: bool,
        /// Find a directed shortest dependency path to another identity.
        #[arg(long, conflicts_with = "compare_configuration")]
        path_to: Option<String>,
        /// Compare two configured-target identities in this saved graph.
        #[arg(long)]
        compare_configuration: Option<String>,
        #[command(flatten)]
        bounds: GraphBounds,
    },

    /// Explain why an output/proof identity exists from semantic graph records
    Why {
        /// Identity or alias to explain
        target: String,

        /// Semantic graph JSON file (default: <state-dir>/semantic-graph.json)
        #[arg(long = "graph-file")]
        graph_file: Option<PathBuf>,
        /// Compare declared action facts without performing a cache lookup.
        #[arg(long)]
        compare_action: Option<String>,
        #[command(flatten)]
        bounds: GraphBounds,
    },

    /// List graph dependents of an identity or alias
    #[command(hide = true)]
    Dependents {
        /// Identity or alias whose dependents should be listed
        target: String,

        /// Semantic graph JSON file (default: <state-dir>/semantic-graph.json)
        #[arg(long = "graph-file")]
        graph_file: Option<PathBuf>,
        /// Traverse all reverse dependencies rather than immediate dependents.
        #[arg(long)]
        transitive: bool,
        #[command(flatten)]
        bounds: GraphBounds,
    },

    /// Plan, check, or apply structured refactor/migration sessions
    #[command(hide = true)]
    Refactor {
        #[command(subcommand)]
        action: RefactorAction,
    },

    /// Execute Markdown Mantle transcripts with isolated store/state defaults
    #[command(hide = true)]
    Transcript {
        #[command(subcommand)]
        action: TranscriptAction,
    },

    /// Generate a host-tool-free stage0 inventory from explicit seed paths.
    #[command(hide = true)]
    Stage0Inventory {
        /// Output inventory path.
        #[arg(short, long, default_value = "target/host-tool-free-stage0/stage0-inventory.ncl")]
        output: PathBuf,
    },

    /// Validate or render the bounded Nix-free fixed-point demo bundle profile.
    #[command(hide = true)]
    NixFreeDemo {
        #[command(subcommand)]
        action: NixFreeDemoAction,
    },

    /// Validate and plan from lowered foreign derivation import artifacts.
    #[command(hide = true)]
    ForeignImport {
        #[command(subcommand)]
        action: ForeignImportAction,
    },

    /// Generate, verify, plan, and build locked Mantlepkgs catalogs.
    #[command(hide = true)]
    Mantlepkgs {
        #[command(subcommand)]
        action: MantlepkgsAction,
    },

    /// Aspen / Molten reactive dataspace, capability-scoped DAG fan-out, and canary rollout
    /// admission.
    #[command(hide = true)]
    AspenMesh {
        #[command(subcommand)]
        action: AspenMeshAction,
    },

    /// Generate and lock pre-admitted binary package catalogs (zero-nixpkgs hot path).
    #[command(hide = true)]
    Catalog(catalog_cmd::CatalogArgs),

    /// Evaluate a .ncl file in-process and print canonical JSON (zero nickel subprocesses)
    Eval {
        /// Path to the .ncl file
        file: PathBuf,

        /// Evaluate a single dot-separated attribute path lazily (e.g. devShell or packages.mantle)
        #[arg(long = "field", conflicts_with_all = ["fields", "budget_policy", "eval_cache_dir"])]
        field: Option<String>,

        /// Evaluate multiple fields concurrently via Rayon (comma-separated)
        #[arg(long = "fields", value_delimiter = ',', conflicts_with_all = ["field", "budget_policy", "eval_cache_dir"])]
        fields: Vec<String>,

        /// Additional import paths for Nickel
        #[arg(long = "import-path", short = 'I')]
        import_paths: Vec<PathBuf>,

        /// Repeatable hermetic confinement root; every transitive import must reside inside one of
        /// these roots or embedded stdlib
        #[arg(long = "allow-root", conflicts_with_all = ["budget_policy", "eval_cache_dir"])]
        allow_roots: Vec<PathBuf>,

        /// Persistent BLAKE3 disk cache directory (defaults to
        /// $XDG_CACHE_HOME/mantle/nickel-eval-v1)
        #[arg(long = "cache-dir", conflicts_with_all = ["no_cache", "budget_policy", "eval_cache_dir"])]
        cache_dir: Option<PathBuf>,

        /// Bypass local disk cache for fresh cold evaluation
        #[arg(long = "no-cache", conflicts_with_all = ["cache_dir", "budget_policy", "eval_cache_dir"])]
        no_cache: bool,

        /// Aspen fleet CAS peers manifest for Iroh QUIC fleet eval cache
        #[arg(long = "peers", requires = "host", conflicts_with_all = ["budget_policy", "eval_cache_dir"])]
        peers: Option<PathBuf>,

        /// Local host name in the Aspen fleet peers manifest
        #[arg(long = "host", requires = "peers", conflicts_with_all = ["budget_policy", "eval_cache_dir"])]
        host: Option<String>,

        /// Emit a structured mantle.nickel-eval-receipt.v1 JSON envelope instead of bare JSON
        #[arg(long = "receipt", conflicts_with_all = ["budget_policy", "eval_cache_dir"])]
        receipt: bool,

        /// Checked evaluation budget policy JSON
        #[arg(long, requires = "budget_report")]
        budget_policy: Option<PathBuf>,

        /// Write the bounded evaluation budget report to this path
        #[arg(long, requires = "budget_policy")]
        budget_report: Option<PathBuf>,

        /// Force one selected top-level root; repeat for multiple roots
        #[arg(long = "root", requires = "budget_policy", conflicts_with = "all_roots")]
        roots: Vec<String>,

        /// Discover and force all top-level roots through the bounded worker
        #[arg(long, requires = "budget_policy")]
        all_roots: bool,

        /// Legacy persistent content-addressed incremental evaluation cache directory
        #[arg(long = "eval-cache-dir", conflicts_with = "budget_policy")]
        eval_cache_dir: Option<PathBuf>,
    },

    /// Persistent loopback incremental Nickel 1.18 evaluation daemon (`serve` / `query` / `ping`).
    #[command(hide = true)]
    EvalDaemon(eval_daemon_cmd::EvalDaemonArgs),

    /// Internal owned evaluator worker
    #[command(hide = true)]
    EvaluatorWorker,

    /// Internal evaluator-worker process fixture
    #[command(hide = true)]
    EvaluatorWorkerFixture { behavior: String },

    /// Export declared Nickel data to a deterministic external JSON payload and receipt
    #[command(hide = true)]
    Export {
        /// Root Nickel source file to evaluate
        file: PathBuf,

        /// Declared dependency source file; repeatable
        #[arg(long = "dep")]
        deps: Vec<PathBuf>,

        /// Safe relative import paths for Nickel
        #[arg(long = "import-path", short = 'I')]
        import_paths: Vec<PathBuf>,

        /// Export format (currently json)
        #[arg(long, default_value = "json")]
        format: String,

        /// Write the evaluated payload to a file instead of stdout
        #[arg(long)]
        out: Option<PathBuf>,

        /// Evaluator identity recorded in the receipt
        #[arg(long = "evaluator-id", default_value_t = nickel_export::default_evaluator_id())]
        evaluator_id: String,

        /// Evaluator version recorded in the receipt
        #[arg(long = "evaluator-version", default_value = env!("CARGO_PKG_VERSION"))]
        evaluator_version: String,
    },

    /// Check or apply reviewable bootstrap source pin updates.
    #[command(hide = true)]
    BootstrapPin {
        #[command(subcommand)]
        action: BootstrapPinAction,
    },

    /// Generate bootstrap seeds or validate bootstrap runtime evidence
    #[command(hide = true)]
    Bootstrap {
        #[command(subcommand)]
        action: Option<BootstrapAction>,

        /// Output file path, or an absent absolute provider directory in StageX mode.
        #[arg(short, long, default_value = "seed.ncl")]
        output: PathBuf,

        /// Fetch the shared bootstrap seed provider instead of querying Nix.
        /// Builds the reduced normalized seed from the pinned musl.cc tarball,
        /// persists it in --store, and writes seed.ncl. No Nix required.
        #[arg(long)]
        fetch: bool,

        /// Validate a full-source root manifest and select the source-root provider path.
        #[arg(long)]
        source_root: Option<PathBuf>,

        /// Materialize from one explicit absolute StageX lineage manifest.
        #[arg(long)]
        stagex_lineage: Option<PathBuf>,

        /// Import one explicit absolute, complete protected StageX transition root.
        #[arg(long, requires = "stagex_lineage")]
        stagex_transition_root: Option<PathBuf>,

        /// Require imported/pinned bootstrap source state before fetch-mode source acquisition.
        #[arg(long)]
        offline_source_preflight: bool,

        /// Packages to include (nixpkgs attribute names, ignored with --fetch)
        #[arg(default_values_t = [
            "bash".to_string(),
            "coreutils".to_string(),
            "gcc".to_string(),
            "gnumake".to_string(),
            "binutils".to_string(),
        ])]
        packages: Vec<String>,
    },

    /// Show a stored build log
    Log {
        /// Derivation hash, store path, or path fragment to match
        query: Option<String>,

        /// List all stored logs
        #[arg(long)]
        list: bool,
    },

    /// Inspect the store's PathInfo database
    Store {
        #[command(subcommand)]
        action: StoreAction,
    },

    /// Plan, export, import, list, and verify source/input bundles
    #[command(hide = true)]
    Source {
        #[command(subcommand)]
        action: SourceAction,
    },

    /// Export, list, verify, and import portable receipt bundles
    #[command(hide = true)]
    Receipt {
        #[command(subcommand)]
        action: ReceiptAction,
    },

    /// Remote builder access, ticket, and server commands
    Remote {
        #[command(subcommand)]
        action: RemoteAction,
    },

    /// Internal bounded SecretSpec worker
    #[command(hide = true)]
    RemoteSecretWorker {
        #[arg(long)]
        manifest: PathBuf,
        #[arg(long)]
        profile: String,
        #[arg(long)]
        provider: String,
    },

    /// Frontend-neutral admitted artifact commands
    #[command(hide = true)]
    Artifact {
        #[command(subcommand)]
        action: ArtifactAction,
    },

    /// Attestation inspection and verification commands
    #[command(hide = true)]
    Attest {
        #[command(subcommand)]
        action: AttestAction,
    },

    /// Create or verify a release evidence bundle
    #[command(hide = true)]
    Release {
        #[command(subcommand)]
        action: ReleaseAction,
    },

    /// Initialize a new Mantle project (manifest, lockfile, .mantle/)
    Init,

    /// Validate project manifest, lockfile, and generated inputs
    #[command(hide = true)]
    Check {
        /// Label check as allowing freshness probes when probe adapters are available
        #[arg(long)]
        probes: bool,

        /// Label check as allowing trust verification when trust adapters are available
        #[arg(long)]
        trust: bool,
    },

    /// Show resolved input state from the lockfile
    #[command(hide = true)]
    Show,

    /// Refresh selected or all project inputs
    #[command(hide = true)]
    Refresh {
        /// Do not execute network-backed freshness probes
        #[arg(long)]
        no_network: bool,

        /// Input names to refresh (default: all non-frozen)
        names: Vec<String>,
    },

    /// List inputs that would change on refresh (read-only)
    #[command(hide = true)]
    ListStale {
        /// Do not execute network-backed freshness probes
        #[arg(long)]
        no_network: bool,
    },

    /// Migrate project files to the current schema version
    #[command(hide = true)]
    Upgrade,

    /// Build Mantle from its own source (self-hosting)
    #[command(hide = true)]
    SelfBuild {
        /// Maximum concurrent builds (default: CPU count, max 16)
        #[arg(short, long)]
        jobs: Option<u32>,

        /// Disable remote binary cache substitution
        #[arg(long)]
        no_substitute: bool,

        /// Skip verification of the output binary
        #[arg(long)]
        no_verify: bool,

        /// Path to a Nix-format ed25519 signing keypair file
        #[arg(long)]
        signing_key: Option<PathBuf>,

        /// Trusted public keys for signature verification (name:base64)
        #[arg(long, value_delimiter = ',')]
        trusted_public_keys: Vec<String>,

        /// Accept unsigned/unverified PathInfo on cache hits
        #[arg(long)]
        trust_unsigned: bool,

        /// Reject degraded hermetic behavior once strict-mode blockers exist.
        #[arg(long, conflicts_with = "impure")]
        strict_hermetic: bool,

        /// Permit ambient host dependencies; outputs are not proof-eligible.
        #[arg(long, conflicts_with = "strict_hermetic")]
        impure: bool,

        /// Require stage0 to use only declared inventory seed tools.
        #[arg(long)]
        no_host_tools: bool,

        /// Stage0 executable/source seed inventory for --no-host-tools.
        #[arg(long)]
        stage0_inventory: Option<PathBuf>,

        /// Internal: reuse an exact staged source tree from a prior self-build.
        #[arg(long, hide = true)]
        source_store_path: Option<PathBuf>,

        /// Internal: reuse the exact stage0-produced bwrap binary in later proof stages.
        #[arg(long, hide = true)]
        bootstrap_bwrap_path: Option<PathBuf>,

        /// Internal: reuse the exact stage0-produced busybox binary in later proof stages.
        #[arg(long, hide = true)]
        bootstrap_busybox_path: Option<PathBuf>,

        /// Require all builtin fetches to resolve from this pinned full-proof source manifest
        /// BLAKE3.
        #[arg(long, requires = "offline_source_state_dir")]
        offline_source_manifest_blake3: Option<String>,

        /// Read the pinned full-proof source closure from this independently hydrated source-only
        /// state.
        #[arg(long, requires = "offline_source_manifest_blake3")]
        offline_source_state_dir: Option<PathBuf>,

        /// Construct the full source lineage and prove the Cargo-free Mantle fixed point.
        #[arg(long, conflicts_with = "cargo_free")]
        source_built_fixed_point: bool,

        /// Publish a new authenticated source-program cohort without executing a proof.
        #[arg(long, requires = "source_built_fixed_point", conflicts_with_all = ["dev_provider_cache", "dev_resume", "dev_fast_fail"])]
        prepare_source_programs: bool,

        /// Reclaim superseded prepared cohorts and unpublished staging directories under a run
        /// root.
        #[arg(long, conflicts_with_all = ["cargo_free", "source_built_fixed_point"])]
        reclaim_attempts: Option<PathBuf>,

        /// Number of most recent prepared cohorts to retain during --reclaim-attempts.
        #[arg(long, default_value_t = 1, requires = "reclaim_attempts")]
        keep_cohorts: usize,

        /// Authenticated source-built-fixed-point source profile.
        #[arg(long, requires = "source_built_fixed_point")]
        source_profile: Option<PathBuf>,

        /// Independently authenticated BLAKE3 of --source-profile.
        #[arg(long, requires = "source_built_fixed_point")]
        expected_source_profile_blake3: Option<String>,

        /// Independently authenticated StageX lineage-manifest BLAKE3.
        #[arg(long, requires = "source_built_fixed_point")]
        expected_stagex_lineage_blake3: Option<String>,

        /// Independently authenticated normalized native-provider tree BLAKE3.
        #[arg(long, requires = "source_built_fixed_point")]
        expected_native_provider_blake3: Option<String>,

        /// Explicit bubblewrap executable used by the native construction shell.
        #[arg(long, requires = "source_built_fixed_point")]
        proof_bwrap: Option<PathBuf>,

        /// Explicit static sandbox shell used by native derivations.
        #[arg(long, requires = "source_built_fixed_point")]
        proof_sandbox_shell: Option<PathBuf>,

        /// Maximum proof elapsed time recorded in the immutable plan.
        #[arg(long, default_value_t = SOURCE_BUILT_FIXED_POINT_ELAPSED_SECONDS_MAX_DEFAULT, requires = "source_built_fixed_point")]
        proof_elapsed_seconds_max: u64,

        /// Maximum proof disk bytes recorded in the immutable plan.
        #[arg(long, default_value_t = SOURCE_BUILT_FIXED_POINT_DISK_BYTES_MAX_DEFAULT, requires = "source_built_fixed_point")]
        proof_disk_bytes_max: u64,

        /// Maximum protected exec decisions recorded in the immutable plan.
        #[arg(long, default_value_t = SOURCE_BUILT_FIXED_POINT_PROTECTED_EXEC_EVENTS_MAX_DEFAULT, requires = "source_built_fixed_point")]
        proof_exec_events_max: u32,

        /// Maximum native source records recorded in the immutable plan.
        #[arg(long, default_value_t = SOURCE_BUILT_FIXED_POINT_SOURCE_RECORDS_MAX_DEFAULT, requires = "source_built_fixed_point")]
        proof_source_records_max: u32,

        /// Opt-in dev-only provider-output cache and store snapshot directory.
        #[arg(long, requires = "source_built_fixed_point")]
        dev_provider_cache: Option<PathBuf>,

        /// Resume a dev run from verified bundles in the explicit dev provider-cache directory.
        #[arg(long, requires_all = ["source_built_fixed_point", "dev_provider_cache"])]
        dev_resume: bool,

        /// Fast-fail a dev run when the current source profile is unchanged.
        #[arg(long, requires = "source_built_fixed_point")]
        dev_fast_fail: bool,

        /// Build Mantle through native Rust topology execution without invoking Cargo.
        #[arg(long)]
        cargo_free: bool,

        /// Run the bounded Cargo-free stage1/stage2 fixed-point proof.
        #[arg(long, requires = "cargo_free")]
        fixed_point: bool,

        /// Output directory for evidence, or a new source cohort with --prepare-source-programs.
        #[arg(long)]
        out: Option<PathBuf>,

        /// rustc executable for --cargo-free topology execution.
        #[arg(long, default_value = "rustc", requires = "cargo_free")]
        rustc: PathBuf,

        /// Source-built toolchain closure manifest for --cargo-free proof input validation.
        #[arg(long, requires = "cargo_free")]
        toolchain_closure: Option<PathBuf>,

        /// Validated source-built Rust provider directory for --cargo-free rustc binding.
        #[arg(long, requires = "cargo_free")]
        rust_source_provider: Option<PathBuf>,

        /// Target triple for --cargo-free rust-plan execution; repeatable.
        #[arg(long = "target", requires = "cargo_free")]
        targets: Vec<String>,
    },

    /// Operate the daemon-backed Rust compiler cache.
    #[command(hide = true)]
    RustCache {
        #[command(subcommand)]
        action: RustCacheAction,
    },

    /// Capture Cargo oracle metadata and unit graph as a normalized Rust package plan receipt
    #[command(hide = true)]
    RustPlan {
        /// Rust workspace root (default: current directory)
        #[arg(long)]
        root: Option<PathBuf>,

        /// Cargo executable to invoke for metadata and unit-graph capture
        #[arg(long, default_value = "cargo")]
        cargo: PathBuf,

        /// rustc executable to invoke for verbose toolchain identity
        #[arg(long, default_value = "rustc")]
        rustc: PathBuf,

        /// Compiler-policy mode for Rust unit execution: plain, audit, deny, or required
        #[arg(long, default_value = "plain")]
        compiler_policy_mode: String,

        /// Compiler-policy provider manifest JSON consumed at the rustc invocation boundary
        #[arg(long)]
        compiler_policy_provider_manifest: Option<PathBuf>,

        /// Expected BLAKE3 digest for the compiler-policy provider manifest
        #[arg(long)]
        compiler_policy_provider_manifest_digest: Option<String>,

        /// Target triple to pass to Cargo; repeatable
        #[arg(long = "target")]
        targets: Vec<String>,

        /// Cargo profile for unit graph capture
        #[arg(long, default_value_t = rust_plan::default_profile())]
        profile: String,

        /// Comma-separated features to enable
        #[arg(long, value_delimiter = ',')]
        features: Vec<String>,

        /// Enable all Cargo features
        #[arg(long, conflicts_with = "features")]
        all_features: bool,

        /// Disable default Cargo features
        #[arg(long)]
        no_default_features: bool,

        /// Use Mantle's native Rust planner/executor only; do not invoke Cargo as oracle or
        /// orchestrator
        #[arg(long)]
        no_cargo_oracle: bool,

        /// Receipt-bound source-built C compiler route JSON for provider proof execution
        #[arg(long = "source-built-c-compiler-route-json", hide = true)]
        source_built_c_compiler_route_json: Option<String>,

        /// Normalize source/execution/provider paths for release replay proofs
        #[arg(long = "deterministic-release-paths", hide = true)]
        deterministic_release_paths: bool,

        /// Execute the first supported lib/bin unit from the captured explicit derivation graph
        #[arg(long, conflicts_with_all = ["execute_first_dependency_chain", "execute_target_topology", "execute_host_artifact_topology", "execute_topology", "execute_dev_dependency_test_topology", "execute_workspace_dependency_topology", "execute_patch_source_topology"])]
        execute_first_supported_unit: bool,

        /// Execute the first bounded dependency chain from the captured explicit derivation graph
        #[arg(long, conflicts_with_all = ["execute_first_supported_unit", "execute_target_topology", "execute_host_artifact_topology", "execute_topology", "execute_dev_dependency_test_topology", "execute_workspace_dependency_topology", "execute_patch_source_topology"])]
        execute_first_dependency_chain: bool,

        /// Execute a bounded target-only unit topology from the captured explicit derivation graph
        #[arg(long, conflicts_with_all = ["execute_first_supported_unit", "execute_first_dependency_chain", "execute_host_artifact_topology", "execute_topology", "execute_dev_dependency_test_topology", "execute_workspace_dependency_topology", "execute_patch_source_topology"])]
        execute_target_topology: bool,

        /// Execute a bounded host-artifact unit topology from the captured explicit derivation
        /// graph
        #[arg(long, conflicts_with_all = ["execute_first_supported_unit", "execute_first_dependency_chain", "execute_target_topology", "execute_topology", "execute_dev_dependency_test_topology", "execute_workspace_dependency_topology", "execute_patch_source_topology"])]
        execute_host_artifact_topology: bool,

        /// Execute a bounded unified host+target unit topology from the captured explicit
        /// derivation graph
        #[arg(long, conflicts_with_all = ["execute_first_supported_unit", "execute_first_dependency_chain", "execute_target_topology", "execute_host_artifact_topology", "execute_dev_dependency_test_topology", "execute_workspace_dependency_topology", "execute_patch_source_topology"])]
        execute_topology: bool,

        /// Execute a bounded native dev-dependency test topology from explicit receipts
        #[arg(long, conflicts_with_all = ["execute_first_supported_unit", "execute_first_dependency_chain", "execute_target_topology", "execute_host_artifact_topology", "execute_topology", "execute_workspace_dependency_topology", "execute_patch_source_topology"])]
        execute_dev_dependency_test_topology: bool,

        /// Execute a bounded native workspace-dependency topology from explicit receipts
        #[arg(long, conflicts_with_all = ["execute_first_supported_unit", "execute_first_dependency_chain", "execute_target_topology", "execute_host_artifact_topology", "execute_topology", "execute_dev_dependency_test_topology", "execute_patch_source_topology"])]
        execute_workspace_dependency_topology: bool,

        /// Execute a bounded native patch-source topology from explicit receipts
        #[arg(long, conflicts_with_all = ["execute_first_supported_unit", "execute_first_dependency_chain", "execute_target_topology", "execute_host_artifact_topology", "execute_topology", "execute_dev_dependency_test_topology", "execute_workspace_dependency_topology"])]
        execute_patch_source_topology: bool,

        /// Output directory for execution artifacts
        #[arg(long)]
        execution_output_root: Option<PathBuf>,

        /// Collect ordinary native compiler observations in a separate new private directory
        #[arg(long, requires = "execution_output_root")]
        rust_wait_diagnostics: Option<PathBuf>,

        /// Explicit local Rust unit cache policy
        #[arg(long, value_enum, default_value = "off")]
        local_rust_cache: RustLocalCacheMode,

        /// Explicit shared Rust unit cache policy
        #[arg(long, value_enum, default_value = "off")]
        shared_rust_cache: RustSharedCacheMode,

        /// Ordered shared Rust result source: an HTTP(S) base URL or directory
        #[arg(long = "shared-rust-cache-source")]
        shared_rust_cache_sources: Vec<String>,

        /// Shared Rust publication target: an HTTP(S) base URL or directory
        #[arg(long)]
        shared_rust_cache_publish_target: Option<String>,

        /// Trusted shared Rust verifier in name:base64 format; repeatable
        #[arg(long = "shared-rust-cache-trusted-key")]
        shared_rust_cache_trusted_keys: Vec<String>,

        /// Accepted shared Rust producer-policy identity; repeatable
        #[arg(long = "shared-rust-cache-producer-policy")]
        shared_rust_cache_producer_policies: Vec<String>,

        /// Nix-format Ed25519 key file for shared Rust result publication
        #[arg(long)]
        shared_rust_cache_signing_key: Option<PathBuf>,

        /// Keep remote shared Rust result and object sources unopened
        #[arg(long)]
        shared_rust_cache_offline: bool,
    },

    /// Enter a development shell from crunch.ncl devShells or a bridged Nix flake devShell
    Shell {
        /// Shell name or .#name selector (default: default.shell or only shell)
        name: Option<String>,

        /// Enter an ad-hoc zero-Nix shell with the specified nixpkgs package(s) (e.g. `-p ripgrep
        /// jq`)
        #[arg(short = 'p', long = "packages", value_name = "PKG", num_args = 1..)]
        packages: Vec<String>,

        /// Additional import paths for Nickel
        #[arg(long = "import-path", short = 'I')]
        import_paths: Vec<PathBuf>,

        /// Maximum number of concurrent builds
        #[arg(short, long)]
        jobs: Option<u32>,

        /// Disable remote binary cache substitution
        #[arg(long)]
        no_substitute: bool,

        /// Path to a Nix-format ed25519 signing keypair file
        #[arg(long)]
        signing_key: Option<PathBuf>,

        /// Accept unsigned/unverified PathInfo on cache hits
        #[arg(long)]
        trust_unsigned: bool,

        /// Execute a command inside the shell environment and exit (captures trailing args
        /// verbatim, like `nix develop -c`)
        #[arg(long, short = 'c', conflicts_with = "run_script", num_args = 1.., allow_hyphen_values = true, value_name = "CMD")]
        command: Vec<OsString>,

        /// Pass a script string to $SHELL -c inside the shell environment
        #[arg(long = "run", conflicts_with = "command")]
        run_script: Option<String>,

        /// Layer additional store paths into the shell environment
        #[arg(long = "with")]
        with_paths: Vec<PathBuf>,

        /// Suppress hook execution
        #[arg(long)]
        no_hook: bool,

        /// Make hook failure fatal (exit immediately)
        #[arg(long)]
        strict_hooks: bool,

        /// Clear the ambient host environment (pure shell mode, like `nix develop -i`)
        #[arg(short = 'i', long = "ignore-environment")]
        ignore_environment: bool,

        /// Keep specific environment variable(s) when using `-i`/`--ignore-environment`
        /// (repeatable, like `nix develop -k`)
        #[arg(short = 'k', long = "keep", value_name = "VAR")]
        keep_env: Vec<String>,

        /// Print shell environment exports instead of spawning a shell (`sh`, `nu`, or `json`; like
        /// `nix print-dev-env`)
        #[arg(long = "print-env", value_name = "FORMAT")]
        print_env: Option<String>,

        /// Print the `use_mantle()` direnv stdlib hook for `~/.config/direnv/direnvrc` and exit
        #[arg(long = "direnv-hook", alias = "direnv-stdlib")]
        direnv_hook: bool,

        /// Atomically install the Mantle direnv stdlib hook (default:
        /// `~/.config/direnv/lib/zz-mantle-direnv.sh`) and exit
        #[arg(long = "direnv-install", value_name = "PATH", num_args = 0..=1, require_equals = false)]
        direnv_install: Option<Option<PathBuf>>,

        /// Pin the active devShell closure as a retained GC root symlink (like `nix develop
        /// --profile`)
        #[arg(long = "profile", value_name = "PATH")]
        profile: Option<PathBuf>,

        /// Load a cached zero-Nix flake devShell lock file (`.mantle/devshell-lock/<name>.json`)
        #[arg(long = "from-flake-lock", value_name = "PATH", conflicts_with_all = ["from_nix_dev_env", "from_foreign_drv", "from_devenv", "auto"])]
        from_flake_lock: Option<PathBuf>,

        /// Import a `nix print-dev-env --json` file into a zero-Nix Mantle devShell
        #[arg(long = "from-nix-dev-env", value_name = "PATH", conflicts_with_all = ["from_flake_lock", "from_foreign_drv", "from_devenv", "auto"])]
        from_nix_dev_env: Option<PathBuf>,

        /// Import a `nix show-derivation` or foreign `.drv` JSON file into a zero-Nix Mantle
        /// devShell
        #[arg(long = "from-foreign-drv", value_name = "PATH", conflicts_with_all = ["from_flake_lock", "from_nix_dev_env", "from_devenv", "auto"])]
        from_foreign_drv: Option<PathBuf>,

        /// Import a `devenv` project directory (`.devenv/profile` / `devenv.nix`) or saved `devenv
        /// print-dev-env` file (JSON or shell script)
        #[arg(long = "from-devenv", value_name = "PATH", conflicts_with_all = ["from_flake_lock", "from_nix_dev_env", "from_foreign_drv", "auto"])]
        from_devenv: Option<PathBuf>,

        /// Auto-discover devShell in order: fresh `.mantle/devshell-lock/<name>.json`,
        /// `crunch.ncl`, then `.devenv/profile`
        #[arg(long = "auto", conflicts_with_all = ["from_flake_lock", "from_nix_dev_env", "from_foreign_drv", "from_devenv"])]
        auto: bool,

        /// Write imported flake devShell lock file atomically into `<DIR>/<name>.json`
        #[arg(long = "write-flake-lock", value_name = "DIR")]
        write_flake_lock: Option<PathBuf>,

        /// Print a standalone Nickel `devShells.<name>` snippet rendered from an imported flake
        /// devShell and exit
        #[arg(long = "emit-crunch-ncl")]
        emit_crunch_ncl: bool,
    },

    /// Compatibility alias for `mantle shell` (mirroring `nix develop`)
    #[command(hide = true)]
    Develop {
        /// Shell name or .#name selector (default: default.shell or only shell)
        name: Option<String>,

        /// Enter an ad-hoc zero-Nix shell with the specified nixpkgs package(s) (e.g. `-p ripgrep
        /// jq`)
        #[arg(short = 'p', long = "packages", value_name = "PKG", num_args = 1..)]
        packages: Vec<String>,

        /// Additional import paths for Nickel
        #[arg(long = "import-path", short = 'I')]
        import_paths: Vec<PathBuf>,

        /// Maximum number of concurrent builds
        #[arg(short, long)]
        jobs: Option<u32>,

        /// Disable remote binary cache substitution
        #[arg(long)]
        no_substitute: bool,

        /// Path to a Nix-format ed25519 signing keypair file
        #[arg(long)]
        signing_key: Option<PathBuf>,

        /// Accept unsigned/unverified PathInfo on cache hits
        #[arg(long)]
        trust_unsigned: bool,

        /// Execute a command inside the shell environment and exit (captures trailing args
        /// verbatim, like `nix develop -c`)
        #[arg(long, short = 'c', conflicts_with = "run_script", num_args = 1.., allow_hyphen_values = true, value_name = "CMD")]
        command: Vec<OsString>,

        /// Pass a script string to $SHELL -c inside the shell environment
        #[arg(long = "run", conflicts_with = "command")]
        run_script: Option<String>,

        /// Layer additional store paths into the shell environment
        #[arg(long = "with")]
        with_paths: Vec<PathBuf>,

        /// Suppress hook execution
        #[arg(long)]
        no_hook: bool,

        /// Make hook failure fatal (exit immediately)
        #[arg(long)]
        strict_hooks: bool,

        /// Clear the ambient host environment (pure shell mode, like `nix develop -i`)
        #[arg(short = 'i', long = "ignore-environment")]
        ignore_environment: bool,

        /// Keep specific environment variable(s) when using `-i`/`--ignore-environment`
        #[arg(short = 'k', long = "keep", value_name = "VAR")]
        keep_env: Vec<String>,

        /// Print shell environment exports instead of spawning a shell (`sh`, `nu`, or `json`)
        #[arg(long = "print-env", value_name = "FORMAT")]
        print_env: Option<String>,

        /// Print the `use_mantle()` direnv stdlib hook for `~/.config/direnv/direnvrc` and exit
        #[arg(long = "direnv-hook", alias = "direnv-stdlib")]
        direnv_hook: bool,

        /// Atomically install the Mantle direnv stdlib hook (default:
        /// `~/.config/direnv/lib/zz-mantle-direnv.sh`) and exit
        #[arg(long = "direnv-install", value_name = "PATH", num_args = 0..=1, require_equals = false)]
        direnv_install: Option<Option<PathBuf>>,

        /// Pin the active devShell closure as a retained GC root symlink
        #[arg(long = "profile", value_name = "PATH")]
        profile: Option<PathBuf>,

        /// Load a cached zero-Nix flake devShell lock file (`.mantle/devshell-lock/<name>.json`)
        #[arg(long = "from-flake-lock", value_name = "PATH", conflicts_with_all = ["from_nix_dev_env", "from_foreign_drv", "from_devenv", "auto"])]
        from_flake_lock: Option<PathBuf>,

        /// Import a `nix print-dev-env --json` file into a zero-Nix Mantle devShell
        #[arg(long = "from-nix-dev-env", value_name = "PATH", conflicts_with_all = ["from_flake_lock", "from_foreign_drv", "from_devenv", "auto"])]
        from_nix_dev_env: Option<PathBuf>,

        /// Import a `nix show-derivation` or foreign `.drv` JSON file into a zero-Nix Mantle
        /// devShell
        #[arg(long = "from-foreign-drv", value_name = "PATH", conflicts_with_all = ["from_flake_lock", "from_nix_dev_env", "from_devenv", "auto"])]
        from_foreign_drv: Option<PathBuf>,

        /// Import a `devenv` project directory (`.devenv/profile` / `devenv.nix`) or saved `devenv
        /// print-dev-env` file (JSON or shell script)
        #[arg(long = "from-devenv", value_name = "PATH", conflicts_with_all = ["from_flake_lock", "from_nix_dev_env", "from_foreign_drv", "auto"])]
        from_devenv: Option<PathBuf>,

        /// Auto-discover devShell in order: fresh `.mantle/devshell-lock/<name>.json`,
        /// `crunch.ncl`, then `.devenv/profile`
        #[arg(long = "auto", conflicts_with_all = ["from_flake_lock", "from_nix_dev_env", "from_foreign_drv", "from_devenv"])]
        auto: bool,

        /// Write imported flake devShell lock file atomically into `<DIR>/<name>.json`
        #[arg(long = "write-flake-lock", value_name = "DIR")]
        write_flake_lock: Option<PathBuf>,

        /// Print a standalone Nickel `devShells.<name>` snippet rendered from an imported flake
        /// devShell and exit
        #[arg(long = "emit-crunch-ncl")]
        emit_crunch_ncl: bool,
    },

    /// Build and run an executable from a project package or .ncl file
    Run {
        /// Package name or .#name selector
        name: Option<String>,

        /// Additional import paths for Nickel
        #[arg(long = "import-path", short = 'I')]
        import_paths: Vec<PathBuf>,

        /// Maximum number of concurrent builds
        #[arg(short, long)]
        jobs: Option<u32>,

        /// Disable remote binary cache substitution
        #[arg(long)]
        no_substitute: bool,

        /// Path to a Nix-format ed25519 signing keypair file
        #[arg(long)]
        signing_key: Option<PathBuf>,

        /// Accept unsigned/unverified PathInfo on cache hits
        #[arg(long)]
        trust_unsigned: bool,

        /// Select a specific executable from the output's bin/ directory
        #[arg(long)]
        bin: Option<String>,

        /// Arguments to pass to the executable (after --)
        #[arg(last = true)]
        run_args: Vec<String>,
    },

    /// Zero-Nix drop-in compatibility shims (`devenv`, `nix`, `nix-shell`, `install`)
    #[command(hide = true)]
    Compat {
        #[command(subcommand)]
        command: CompatCommand,
    },

    /// Sub-5ms native direnv export cache and direct zero-direnv shell hooks (`nu`, `zsh`, `fish`,
    /// `bash`, `sh`)
    #[command(hide = true)]
    Direnv {
        #[command(subcommand)]
        command: DirenvCommand,
    },

    /// Manage the local persistent nixpkgs package index (OnixOS catalogs + live Hydra resolution)
    #[command(name = "nixpkgs-index", hide = true)]
    NixpkgsIndex {
        #[command(subcommand)]
        command: NixpkgsIndexCommand,
    },

    /// Offline binary-to-nixpkgs attribute index (`locate`, `build`, `sync`, `hook`)
    #[command(name = "nix-index", hide = true)]
    NixIndex {
        #[command(subcommand)]
        command: NixIndexCommand,
    },

    /// Migrate a project's `flake.nix` / `devenv.nix` devShell into a self-contained zero-Nix
    /// `mantle.ncl` / `crunch.ncl` with optional dual-stack `.envrc` and `flake.nix` compat shim
    #[command(name = "migrate-flake", hide = true)]
    MigrateFlake {
        /// Output Nickel file path (default: `crunch.ncl` in the current directory)
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Optional devShell selector name (e.g. `default` or `.#dev`)
        #[arg(long)]
        name: Option<String>,

        /// Also write a teammate-safe dual-stack `.envrc` (`mantle direnv` with `use flake`
        /// fallback)
        #[arg(long = "dual-envrc")]
        dual_envrc: bool,

        /// Also emit a bidirectional `flake.mantle-compat.nix` helper for Nix-only teammates
        #[arg(long = "emit-flake-shim")]
        emit_flake_shim: bool,

        /// Overwrite an existing output file
        #[arg(long)]
        force: bool,
    },

    /// Guided Nix -> Mantle readiness audit, command Rosetta Stone, and graduated onramp
    Onboard {
        /// Target repository directory to inspect (default: current working directory)
        #[arg(long)]
        dir: Option<PathBuf>,

        /// Print the complete Nix -> Mantle command Rosetta Stone equivalence table
        #[arg(long)]
        rosetta: bool,

        /// Apply recommended safe coexistence setup (hybrid shims + dual-stack `.envrc`)
        #[arg(long)]
        apply: bool,

        /// Target onramp stage when applying (`0`..=`3`)
        #[arg(long)]
        stage: Option<u8>,

        /// Overwrite existing `.envrc` or non-Mantle shims when `--apply` is set
        #[arg(long)]
        force: bool,
    },

    /// Persistent local Unix-socket daemon for sub-millisecond `mantle-fast` thin-client dispatch
    FastDaemon {
        /// Unix socket path (default: `$MANTLE_FAST_SOCKET` or `$XDG_RUNTIME_DIR/mantle-fast.sock`)
        #[arg(long)]
        socket: Option<PathBuf>,

        /// Optional loopback HTTP port (`127.0.0.1:<port>`) exposing a Nix binary-cache substituter
        /// backed by `fast-daemon`'s pooled Ed25519 QUIC mesh + `cache.nixos.org` pull-through
        #[arg(long = "substituter-port")]
        substituter_port: Option<u16>,

        /// Optional fleet peers manifest JSON for the loopback substituter (default:
        /// `/etc/kiln/mantle-cas-peers.json`)
        #[arg(long)]
        peers: Option<PathBuf>,

        /// Local host name for the loopback substituter
        #[arg(long)]
        host: Option<String>,
    },

    /// In-memory `inotify` watch DAG commands (`query`) for zero-stat null builds
    Watch {
        #[command(subcommand)]
        action: WatchAction,
    },

    /// Run or enter an instant ephemeral shell with any nixpkgs package or binary (auto-resolves
    /// e.g. `rg` -> `ripgrep`)
    #[command(alias = "x")]
    Try {
        /// Package attributes or binary names (e.g. `rg`, `jq`, `nixpkgs#ripgrep`)
        #[arg(required = true)]
        packages: Vec<String>,

        /// Optional command to execute inside the ephemeral environment (after `--`)
        #[arg(last = true)]
        command: Vec<String>,
    },

    /// Search local store paths and indexed nixpkgs binaries/attributes in <10ms
    Search {
        /// Substring or exact binary/attribute name to search for
        query: String,

        /// Maximum number of search hits to display
        #[arg(long, default_value_t = 25)]
        limit: usize,
    },

    /// Add packages to `mantle.ncl` / `crunch.ncl` devShell cleanly (like `cargo add`)
    Add {
        /// Package names to add
        #[arg(required = true)]
        packages: Vec<String>,

        /// Explicit manifest file path (defaults to `mantle.ncl` or `crunch.ncl`)
        #[arg(short, long)]
        file: Option<PathBuf>,

        /// Create a minimal `mantle.ncl` if no manifest exists in the current directory
        #[arg(long)]
        init: bool,
    },

    /// Remove packages from `mantle.ncl` / `crunch.ncl` devShell
    Rm {
        /// Package names to remove
        #[arg(required = true)]
        packages: Vec<String>,

        /// Explicit manifest file path (defaults to `mantle.ncl` or `crunch.ncl`)
        #[arg(short, long)]
        file: Option<PathBuf>,
    },

    /// One-command environment setup and verification (shims, shell hooks, nix-index, systemd user
    /// units)
    Setup {
        /// Apply changes (default is read-only `--check`)
        #[arg(long)]
        apply: bool,

        /// Target shell for hook installation (`fish`, `zsh`, `bash`, `nu`; defaults to `$SHELL`)
        #[arg(long)]
        shell: Option<String>,

        /// Install `mantle-omnibin.service` user unit for zero-install FUSE 3 `$PATH`
        #[arg(long)]
        omnibin: bool,

        /// Install `mantle-eval-daemon.service` user unit
        #[arg(long = "eval-daemon")]
        eval_daemon: bool,

        /// Install `mantle-nix-daemon.service` user unit
        #[arg(long = "nix-daemon")]
        nix_daemon: bool,

        /// Check/report `mantle-rustc-wrapper` rust-cache integration
        #[arg(long = "rust-cache")]
        rust_cache: bool,

        /// Force rebuilding the local `nix-index` database when `--apply` is passed
        #[arg(long = "rebuild-index")]
        rebuild_index: bool,
    },

    /// One-screen live dashboard of store usage, mounts, daemons, zero-Nix mode, and project
    /// context
    Status,

    /// Render a colorized closure size tree (self, closure, unique, shared bytes) for a store path
    Tree {
        /// Store path to inspect (e.g. `/nix/store/...`)
        path: PathBuf,

        /// Maximum tree depth to expand
        #[arg(long, default_value_t = 4)]
        depth: usize,
    },

    /// Show an `nvd`-style closure diff (added, removed, changed, net delta bytes) between two
    /// store paths
    Diff {
        /// Baseline store path
        before: PathBuf,

        /// Target store path
        after: PathBuf,
    },

    /// Mount live FUSE 3 filesystems (`store` lazy `/nix/store`, `omnibin` zero-install `$PATH`)
    Mount {
        #[command(subcommand)]
        action: MountAction,
    },

    /// Start Mantle daemons (`cache`, `grpc`, `nix-daemon`, `eval`, `mesh`)
    Serve {
        #[command(subcommand)]
        action: ServeAction,
    },

    /// Share a local file over live Iroh P2P QUIC and mint a Bao-verified `BlobTicket`
    Share {
        /// Local file path to publish via `iroh-blobs`
        path: PathBuf,
    },

    /// Download and Bao-verify a file from an Iroh `BlobTicket`
    Pull {
        /// `iroh-blobs` `BlobTicket` emitted by `mantle share`
        ticket: String,

        /// Destination file path for the verified download
        #[arg(long, short = 'o')]
        out: PathBuf,

        /// Optional byte range `<offset>:<len>` to fetch via native 16 KiB Bao-tree QUIC range
        /// streaming
        #[arg(long)]
        range: Option<String>,

        /// Number of fetch repetitions (reuses a single warm Iroh endpoint when `--range` is set;
        /// minimum 1)
        #[arg(long, default_value_t = 1)]
        repeats: usize,
    },

    /// ELF64 Shrinkwrap, `storeld` symbol indexing, and O(1) provenance stamping
    Elf {
        #[command(subcommand)]
        action: ElfAction,
    },

    /// Language-agnostic polyglot action DAG execution with pluggable early cutoff (Go, Zig,
    /// TypeScript, Python, Native ABI, Codegen)
    Dag {
        #[command(subcommand)]
        action: DagAction,
    },

    /// High-speed BLAKE3 (AVX-512 + Rayon + mmap + Bao + Merkle + Chunked CAS) benchmarks and
    /// utilities
    Blake3 {
        #[command(subcommand)]
        action: Blake3Action,
    },

    /// Generate dynamic shell completion scripts (`fish`, `zsh`, `bash`, `nu`)
    Completions {
        /// Target shell (`fish`, `zsh`, `bash`, `nu`)
        shell: String,
    },

    /// Internal dynamic shell completion backend
    #[command(name = "_complete", hide = true)]
    InternalComplete {
        /// Completion category (`packages`, `binaries`, `devshells`, `subcommands`)
        kind: String,

        /// Current prefix being completed
        #[arg(default_value = "")]
        prefix: String,

        /// Maximum suggestions to return
        #[arg(long, default_value_t = 64)]
        limit: usize,
    },

    /// Query the build target graph (`//...`, `deps()`, `rdeps()`, `somepath()`, `allpaths()`,
    /// `kind()`, `+`/`-`/`^`)
    Query {
        /// Query DSL expression (e.g. `rdeps(//..., //crates/crunch-store:crunch-store)`)
        expr: String,

        /// Cargo workspace root to scan without acquiring Cargo's lock (default: current directory)
        #[arg(long)]
        workspace: Option<PathBuf>,

        /// Optional pre-serialized target graph JSON file (mutually exclusive with `--workspace`)
        #[arg(long, conflicts_with = "workspace")]
        graph: Option<PathBuf>,

        /// Emit Graphviz DOT output instead of target labels
        #[arg(long)]
        dot: bool,
    },

    /// Zero-contention IDE project generators (`rust-project.json` for `rust-analyzer`)
    Ide {
        #[command(subcommand)]
        action: IdeAction,
    },

    /// Content-addressed, auto-sharded, flake-retrying test runner with deterministic replay
    /// bundles
    #[command(name = "test-cached")]
    TestCached {
        /// Logical test name (defaults to executable basename)
        #[arg(long)]
        name: Option<String>,

        /// CAS test cache directory (defaults to `<state-dir>/cas-test-cache`)
        #[arg(long = "cache-dir")]
        cache_dir: Option<PathBuf>,

        /// Directory for deterministic `mantle.flake-replay.v1` bundles on flake/failure
        #[arg(long = "replay-dir")]
        replay_dir: Option<PathBuf>,

        /// Number of deterministic execution shards
        #[arg(long, default_value_t = 1)]
        shards: usize,

        /// Maximum flake retries on non-zero exit
        #[arg(long, default_value_t = 1)]
        retries: u32,

        /// Test command and arguments (after `--`)
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },

    /// Offline SLSA-4 binary provenance verification + universal ELF64/Mach-O/PE64/Wasm binary
    /// inspector
    Verify {
        /// Path to the binary to inspect and verify offline
        binary: PathBuf,

        /// Trusted Ed25519 public keys (64-char hex, repeatable)
        #[arg(long = "trusted-pubkey")]
        trusted_pubkeys: Vec<String>,

        /// Minimum distinct trusted signers required for quorum verification
        #[arg(long = "min-quorum", default_value_t = 1)]
        min_quorum: usize,

        /// Optional expected `mantle.sandbox-profile.v1` BLAKE3 digest
        #[arg(long = "expected-sandbox-hash")]
        expected_sandbox_hash: Option<String>,

        /// Optional expected source BLAKE3 digest
        #[arg(long = "expected-source-blake3")]
        expected_source_blake3: Option<String>,
    },

    /// Instant time-travel sandbox debugger for `mantle.flake-replay.v1` bundles and
    /// `mantle.debug-snapshot.v1` snapshots
    Debug {
        /// Path to a `mantle.flake-replay.v1` or `mantle.debug-snapshot.v1` JSON file
        bundle: PathBuf,

        /// Working directory to stage `repro.sh` and reconstructed inputs (defaults to a fresh temp
        /// dir)
        #[arg(long = "work-dir")]
        work_dir: Option<PathBuf>,

        /// Execute the recorded command (or override after `--`) inside the reconstructed
        /// environment instead of only staging
        #[arg(long)]
        run: bool,

        /// Optional override command to execute inside the reconstructed debug environment (after
        /// `--`)
        #[arg(last = true)]
        command: Vec<String>,
    },

    /// Inspect OS-agnostic host platform profile, Linux remote-offload routing, service manifests,
    /// and crate portability audits
    Platform {
        /// Audit a Rust crate `src/` directory for un-gated OS-specific imports (`std::os::unix`,
        /// `libc::`, `/proc/`, `/dev/fuse`)
        #[arg(long = "audit-crate")]
        audit_crate: Option<PathBuf>,

        /// Render a native background service manifest for `systemd`, `launchd`, or `windows`
        #[arg(long = "service-manifest")]
        service_manifest: Option<String>,
    },

    /// Talk to the persistent `mantled` incremental DICE + `.rmeta` pipelining daemon (`status`,
    /// `build`, `query`, `stop`)
    Daemon {
        /// Explicit `mantled` Unix-domain socket path (defaults to `<state-dir>/mantled.sock`)
        #[arg(long)]
        socket: Option<PathBuf>,

        #[command(subcommand)]
        action: DaemonAction,
    },

    /// 60-second universal on-ramp: adopt an existing ELF64 binary, Nix store entry directory, OCI
    /// layer directory, or Cargo target binary into `/mantle/store/<blake3-32>-<name>` via pure
    /// Rust `$ORIGIN` relocation + `MANTLEPROV01` provenance stamping (zero patchelf/nix-daemon)
    Adopt {
        /// Path to the existing ELF64 binary, Nix store entry dir, OCI layer dir, or Cargo binary
        source: PathBuf,

        /// Source artifact kind (`auto`, `elf-binary`, `nix-store-dir`, `oci-layer-dir`,
        /// `cargo-target-binary`)
        #[arg(long, default_value = "auto")]
        kind: String,

        /// Optional explicit package name for `<blake3-32>-<name>` (inferred if omitted)
        #[arg(long)]
        name: Option<String>,

        /// Destination content-addressed Mantle store root (must never target `/nix/store`)
        #[arg(long = "dest-store", default_value = "/mantle/store")]
        dest_store: PathBuf,

        /// Hardware root-of-trust attestation kind (`tpm2`, `apple_m1n1`, `sw_ephemeral`)
        #[arg(long = "hw-kind", default_value = "sw_ephemeral")]
        hw_kind: String,

        /// 64-hex BLAKE3 digest of host hardware attestation report (derived if omitted)
        #[arg(long = "hw-digest")]
        hw_digest: Option<String>,

        /// Ed25519 signing key file (32 raw bytes or 64 hex chars; ephemeral deterministic key if
        /// omitted)
        #[arg(long = "signing-key-file")]
        signing_key_file: Option<PathBuf>,

        /// Verify an already adopted `/mantle/store/<blake3-32>-<name>` entry without modifying it
        #[arg(long = "verify-only")]
        verify_only: bool,

        /// Trusted Ed25519 public key (64-hex, repeatable; required with `--verify-only`)
        #[arg(long = "trusted-pubkey")]
        trusted_pubkeys: Vec<String>,
    },

    /// List all advanced, compatibility, bootstrap, and internal plumbing commands
    Plumbing,
}

#[derive(Subcommand, Debug, Clone)]
pub(crate) enum DaemonAction {
    /// Ping `mantled` and print its live epoch, watched dirs, fleet peers, and Ed25519 signing key
    Status,
    /// Build a Cargo workspace via `mantled` with true 2-stage `.rmeta` + `.rlib` pipelining and
    /// optional SLSA-4 stamping
    Build {
        /// Cargo workspace root directory (default: current directory)
        #[arg(long)]
        workspace: Option<PathBuf>,
        /// Output directory for `.rmeta`, `.rlib`, and linked binaries
        #[arg(long)]
        out: PathBuf,
        /// Optional path to write a Perfetto/Chrome critical-path `trace.json`
        #[arg(long)]
        trace_out: Option<PathBuf>,
        /// Link full `.rlib` and runnable binaries (default: true)
        #[arg(long, default_value_t = true)]
        full_link: bool,
        /// Automatically stamp linked ELF64 binaries in O(1) RAM with `.note.mantle.provenance`
        #[arg(long)]
        stamp_provenance: bool,
    },
    /// Run a graph query (`rdeps(...)`, `deps(...)`, `//...`) through the warm `mantled` daemon
    Query {
        /// Query DSL expression
        expr: String,
        /// Cargo workspace root directory (default: current directory)
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// Gracefully shut down `mantled` and flush its cross-restart snapshot
    Stop,
    /// Build a C/C++ shared-library + binary manifest through warm `mantled` (auto-PCH + ELF ABI
    /// cutoff + sub-ms inotify no-op)
    #[command(name = "cpp-build")]
    CppBuild {
        /// Path to JSON manifest (`{ "libs": [...], "bins": [...] }`)
        #[arg(long)]
        manifest: PathBuf,
        /// Output directory for `.so` libraries, executables, `.cas/`, and `abi_digests.json`
        #[arg(long = "out-dir")]
        out_dir: PathBuf,
    },
    /// Build a real Cargo workspace end-to-end through warm `mantled` (`build.rs`, `proc-macro`,
    /// `crates.io`, features, `.cas/`)
    #[command(name = "cargo-build")]
    CargoBuild {
        /// Cargo workspace root directory (default: current directory)
        #[arg(long)]
        workspace: Option<PathBuf>,
        /// Output directory for compiled libraries, executables, and `.cas/`
        #[arg(long = "out-dir")]
        out_dir: PathBuf,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub(crate) enum DagAction {
    /// Execute a language-agnostic polyglot action DAG manifest with pluggable early cutoff &
    /// `.cas/`
    Build {
        /// Path to JSON `PolyglotDagManifest`
        #[arg(long)]
        manifest: PathBuf,
        /// Output directory for artifacts, `.cas/polyglot/`, and `polyglot_interfaces.json`
        #[arg(long = "out-dir")]
        out_dir: PathBuf,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub(crate) enum Blake3Action {
    /// Run live benchmarks across all 7 BLAKE3 100x subsystems
    Bench {
        /// File payload size in MiB for the mmap+Rayon file hashing benchmark
        #[arg(long = "size-mb", default_value_t = 128)]
        size_mb: usize,
        /// Number of repeats for the file hashing benchmark
        #[arg(long, default_value_t = 3)]
        repeats: usize,
        /// Emit structured JSON report
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub(crate) enum IdeAction {
    /// Emit a zero-contention `rust-project.json` for `rust-analyzer` directly from workspace TOMLs
    #[command(name = "rust-project")]
    RustProject {
        /// Cargo workspace root directory (default: current directory)
        #[arg(long)]
        workspace: Option<PathBuf>,

        /// Optional destination path (prints to stdout when omitted)
        #[arg(long, short = 'o')]
        out: Option<PathBuf>,
    },
    /// Lower a real `Cargo.lock` + workspace + local registry/vendor tree into a lock-free
    /// dependency graph (with proc-macro & build.rs detection)
    #[command(name = "cargo-graph")]
    CargoGraph {
        /// Cargo workspace root directory (default: current directory)
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// Build a real Cargo workspace end-to-end (build.rs, proc-macro, crates.io registry, features,
    /// and local .cas/)
    #[command(name = "cargo-build")]
    CargoBuild {
        /// Cargo workspace root directory (default: current directory)
        #[arg(long)]
        workspace: Option<PathBuf>,
        /// Output directory for compiled libraries, executables, and `.cas/`
        #[arg(long = "out-dir")]
        out_dir: PathBuf,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub(crate) enum MountAction {
    /// Mount a live read-only FUSE 3 lazy `/nix/store` filesystem (metadata-only hydration,
    /// on-demand NAR fetch)
    Store {
        #[arg(long)]
        mountpoint: PathBuf,
        #[arg(long = "substituter")]
        substituters: Vec<String>,
        #[arg(long = "trusted-public-key")]
        trusted_public_keys: Vec<String>,
        #[arg(long, default_value_t = 4)]
        threads: usize,
        #[arg(long)]
        prefetch_background: bool,
        #[arg(required = true)]
        store_paths: Vec<String>,
    },
    /// Mount a read-only `omnibin` FUSE 3 `$PATH` directory exposing all indexed nixpkgs binaries
    Omnibin {
        #[arg(long)]
        mountpoint: PathBuf,
        #[arg(long)]
        index: Option<PathBuf>,
        #[arg(long = "mantle-bin")]
        mantle_bin: Option<PathBuf>,
        #[arg(long = "store-prefix", default_value = "/nix/store")]
        store_prefix: String,
        #[arg(long, default_value_t = 4)]
        threads: usize,
    },
    /// Mount a zero-materialization FUSE 3 virtual output tree backed by Bao/Iroh `BlobTicket`s
    Virtual {
        /// Path to a `mantle.virtual-output.v1` JSON manifest
        #[arg(long)]
        manifest: PathBuf,
        /// Mountpoint directory for the read-only virtual output tree
        #[arg(long)]
        mountpoint: PathBuf,
        /// Local blob cache directory for faulted Bao-verified files
        #[arg(long = "cache-dir")]
        cache_dir: Option<PathBuf>,
        /// Number of FUSE worker threads
        #[arg(long, default_value_t = 4)]
        threads: usize,
    },
    /// Mount a 16 KiB Bao chunk-range-streaming FUSE 3 tree (never downloads untouched pages of
    /// huge artifacts)
    #[command(name = "bao-range")]
    BaoRange {
        /// Path to a `mantle.bao-range-mount.v1` JSON manifest
        #[arg(long)]
        manifest: PathBuf,
        /// Mountpoint directory for the read-only range-streaming FUSE 3 tree
        #[arg(long)]
        mountpoint: PathBuf,
        /// Number of FUSE worker threads
        #[arg(long, default_value_t = 4)]
        threads: usize,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub(crate) enum ServeAction {
    /// Serve a Harmonia-compatible Nix HTTP binary cache
    Cache {
        #[arg(long, default_value = "127.0.0.1:5000")]
        bind: std::net::SocketAddr,
        #[arg(long)]
        signing_key: Option<PathBuf>,
        #[arg(long, default_value_t = 30)]
        priority: u32,
    },
    /// Serve the `nix.remote.NixRemote` gRPC store & quorum mesh endpoint
    Grpc {
        #[arg(long, default_value = "127.0.0.1:50051")]
        bind: std::net::SocketAddr,
        #[arg(long = "quorum-threshold", default_value_t = 1)]
        quorum_threshold: usize,
        #[arg(long = "quorum-peer")]
        quorum_peers: Vec<String>,
        #[arg(long = "offload-mode", value_enum, default_value = "local-only")]
        offload_mode: MeshOffloadModeArg,
    },
    /// Serve the native Nix worker-protocol (`nix-daemon`) Unix socket
    NixDaemon {
        #[arg(long)]
        socket: Option<PathBuf>,
        #[arg(long = "quorum-threshold", default_value_t = 1)]
        quorum_threshold: usize,
        #[arg(long = "quorum-peer")]
        quorum_peers: Vec<String>,
        #[arg(long = "offload-mode", value_enum, default_value = "local-only")]
        offload_mode: MeshOffloadModeArg,
    },
    /// Start the persistent incremental Nickel evaluation daemon
    Eval(eval_daemon_cmd::EvalDaemonArgs),
    /// Serve the unified Iroh 1.5.0 store, lookup, gossip, and eval-cache mesh
    Mesh {
        /// UDP port to bind for the Iroh QUIC endpoint (default: OS-assigned)
        #[arg(long = "bind-port")]
        bind_port: Option<u16>,
        /// Path to the `onix.iroh-fleet.v1` allowlist JSON
        #[arg(
            long = "fleet-config",
            default_value = mantle_iroh_mesh::store_mesh::DEFAULT_IROH_FLEET_CONFIG_PATH
        )]
        fleet_config: PathBuf,
        /// Path to a 32-byte raw or 64-hex Ed25519 secret key (ephemeral if omitted)
        #[arg(long = "secret-key")]
        secret_key: Option<PathBuf>,
    },
    /// Start the unified `mantled` incremental DICE + Linux `inotify` + `.rmeta` Cargo pipelining
    /// daemon
    Daemon {
        /// Unix-domain socket path for `mantled` JSON RPC
        #[arg(long)]
        socket: Option<PathBuf>,
        /// Print a `systemd --user` unit file for `mantled` and exit
        #[arg(long)]
        emit_systemd_user: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub(crate) enum ElfAction {
    /// Inspect ELF64 `DT_NEEDED` Shrinkwrap plan and optional `storeld` symbol offset table &
    /// codegen
    Shrinkwrap {
        elf_path: PathBuf,
        #[arg(long = "store-prefix", default_value = "/nix/store")]
        store_prefix: String,
        #[arg(long)]
        storeld: bool,
        /// Optional output path for emitted `storeld` `.s` assembly trampolines (requires
        /// `--storeld` and `--out-c-loader`)
        #[arg(long = "out-asm")]
        out_asm: Option<PathBuf>,
        /// Optional output path for emitted `storeld` `O(store paths)` C loader (requires
        /// `--storeld` and `--out-asm`)
        #[arg(long = "out-c-loader")]
        out_c_loader: Option<PathBuf>,
        /// Target architecture for `storeld` codegen (`x86_64` or `aarch64`)
        #[arg(long, value_name = "ARCH", value_parser = parse_verify_elf_arch)]
        arch: Option<crunch_store::Elf64TargetArch>,
        /// Resolve `storeld` library paths relative to `$ORIGIN` via `/proc/self/exe`
        #[arg(long = "origin-relative")]
        origin_relative: bool,
        /// Optional ELF64 binary to stamp with `.note.mantle.storeld`
        #[arg(long = "stamp-binary")]
        stamp_binary: Option<PathBuf>,
    },
    /// Pure-Rust ELF64 relocator (`$ORIGIN` or store-prefix mode, zero `patchelf`/`readelf`)
    #[command(name = "make-relocatable")]
    MakeRelocatable {
        /// Relocation mode (`origin` or `prefix`)
        #[arg(long, default_value = "origin", value_parser = ["origin", "prefix"])]
        mode: String,
        /// Destination store prefix for `--mode prefix` (default `/mantle/store`)
        #[arg(long = "dest-store", default_value = "/mantle/store")]
        dest_store: String,
        /// Optional explicit count of `..` segments up to store root in `--mode origin`
        #[arg(long = "origin-up")]
        origin_up: Option<usize>,
        /// Relocate all ELF64 binaries recursively inside a store-entry directory in place
        #[arg(long, conflicts_with = "path")]
        dir: Option<PathBuf>,
        /// Optional output path when relocating a single ELF64 binary
        #[arg(long)]
        out: Option<PathBuf>,
        /// Single ELF64 binary to relocate (mutually exclusive with `--dir`)
        #[arg(conflicts_with = "dir")]
        path: Option<PathBuf>,
    },
    /// Emit real `O(store paths)` `storeld` assembly trampolines (`.s`) and C loader (`loader.c`)
    #[command(name = "storeld-emit")]
    StoreldEmit {
        /// Immutable `.so` libraries to index and generate trampolines for (repeatable)
        #[arg(long = "lib")]
        libs: Vec<PathBuf>,
        /// Optional ELF64 binary to index via `build_storeld_table_for_elf64`
        #[arg(long = "elf")]
        elf_binary: Option<PathBuf>,
        /// Store prefix used for store-hash extraction and ELF dependency resolution
        #[arg(long = "store-prefix", default_value = "/mantle/store")]
        store_prefix: String,
        /// Target architecture (`x86_64` or `aarch64`)
        #[arg(long, value_name = "ARCH", value_parser = parse_verify_elf_arch)]
        arch: Option<crunch_store::Elf64TargetArch>,
        /// Resolve shared library paths relative to `$ORIGIN` via `/proc/self/exe` at runtime
        #[arg(long = "origin-relative")]
        origin_relative: bool,
        /// Optional base directory of the final executable for computing `$ORIGIN` relative paths
        #[arg(long = "origin-base-dir")]
        origin_base_dir: Option<PathBuf>,
        /// Output path for the generated `.s` assembly file
        #[arg(long = "out-asm")]
        out_asm: PathBuf,
        /// Output path for the generated C runtime loader (`loader.c`)
        #[arg(long = "out-c-loader")]
        out_c_loader: PathBuf,
        /// Optional linked ELF64 binary to stamp with `.note.mantle.storeld`
        #[arg(long = "stamp-binary")]
        stamp_binary: Option<PathBuf>,
    },
    /// Benchmark `storeld` `O(store paths)` codegen and live trampoline dispatch vs `dlsym`
    #[command(name = "storeld-bench")]
    StoreldBench {
        /// Optional real `.so` libraries to benchmark codegen on (omit for synthetic live bench)
        #[arg(long = "lib")]
        libs: Vec<PathBuf>,
        /// Target architecture (`x86_64` or `aarch64`)
        #[arg(long, value_name = "ARCH", value_parser = parse_verify_elf_arch)]
        arch: Option<crunch_store::Elf64TargetArch>,
        /// Store prefix used for store-hash extraction
        #[arg(long = "store-prefix", default_value = "/mantle/store")]
        store_prefix: String,
        /// Number of synthetic `.so` store paths to generate when running synthetic live bench
        #[arg(long = "libs", default_value_t = 4)]
        synthetic_libs: usize,
        /// Number of exported functions per synthetic `.so`
        #[arg(long = "symbols-per-lib", default_value_t = 32)]
        symbols_per_lib: usize,
        /// Dispatch loop iterations for live benchmark comparison
        #[arg(long = "iterations", default_value_t = 5000)]
        iterations: usize,
        /// Force live `cc` compile & execute comparison
        #[arg(long = "run-live")]
        run_live: bool,
    },
    /// Stamp signed `.note.mantle.provenance` + O(1) `MANTLEPROV01` EOF trailer for Linux 7.3
    /// BPF-LSM
    #[command(name = "stamp-provenance")]
    StampProvenance {
        /// Target ELF64 binary to stamp (in place unless `--out` is passed)
        elf_path: PathBuf,
        /// Optional output path (writes atomically in place if omitted)
        #[arg(long)]
        out: Option<PathBuf>,
        /// Canonical store path bound into the signature (e.g. `/mantle/store/...`)
        #[arg(long = "store-path")]
        store_path: String,
        /// Hardware attestation root kind (`tpm2`, `apple_m1n1`, `software_ephemeral`)
        #[arg(long = "hw-kind", default_value = "software_ephemeral", value_parser = ["tpm2", "apple_m1n1", "software_ephemeral"])]
        hw_kind: String,
        /// Lowercase 64-hex BLAKE3 hardware attestation digest (defaults to BLAKE3 of store_path if
        /// omitted)
        #[arg(long = "hw-digest")]
        hw_digest: Option<String>,
        /// Optional 64-hex Ed25519 seed file (32 raw bytes or 64 hex chars); generates an ephemeral
        /// signing key if omitted
        #[arg(long = "signing-key-file")]
        signing_key_file: Option<PathBuf>,
        /// Mark binary as `$ORIGIN`-relocatable in provenance note
        #[arg(long = "origin-relocatable")]
        origin_relocatable: bool,
    },
    /// Cryptographically verify `.note.mantle.provenance` + `MANTLEPROV01` EOF trailer against
    /// trusted Ed25519 pubkey(s)
    #[command(name = "verify-provenance")]
    VerifyProvenance {
        /// Target stamped ELF64 binary to verify
        elf_path: PathBuf,
        /// Trusted 64-hex Ed25519 verifying key (repeatable; required)
        #[arg(long = "trusted-pubkey", required = true)]
        trusted_pubkeys: Vec<String>,
    },
    /// Minify an ELF64 closure by pruning dead `.so` libs, sealing `$ORIGIN` headers, and emitting
    /// a `storeld` link plan
    #[command(name = "minify-closure")]
    MinifyClosure {
        /// Source closure root directory
        source_dir: PathBuf,
        /// Destination (non-existent or empty) directory for the minified closure
        dest_dir: PathBuf,
        /// Entry binary path(s) relative to `source_dir` (repeatable, required)
        #[arg(long = "entry", required = true)]
        entries: Vec<PathBuf>,
        /// Store prefix to eliminate (default `/nix/store`)
        #[arg(long = "source-prefix", default_value = "/nix/store")]
        source_prefix: String,
    },
    /// Emit deterministic `mantle.composefs-image.v1` manifest + `fs-verity` SHA-256 Merkle roots
    /// backed by Aspen CAS
    #[command(name = "composefs-emit")]
    ComposefsEmit {
        /// Source directory to index into Aspen CAS
        source_dir: PathBuf,
        /// Aspen CAS directory containing `objects/`
        #[arg(long = "cas-dir", default_value = "/var/lib/kiln-mantle/cas")]
        cas_dir: PathBuf,
        /// Output path for `composefs-manifest.json`
        #[arg(long = "out")]
        out_manifest: PathBuf,
    },
    /// Verify a `mantle.composefs-image.v1` manifest + every CAS object BLAKE3 and `fs-verity`
    /// SHA-256 Merkle root
    #[command(name = "composefs-verify")]
    ComposefsVerify {
        /// Path to `composefs-manifest.json`
        manifest: PathBuf,
        /// Aspen CAS directory containing `objects/`
        #[arg(long = "cas-dir", default_value = "/var/lib/kiln-mantle/cas")]
        cas_dir: PathBuf,
    },
    /// Stamp `.note.mantle.provenance` into an ELF64 binary in O(1) constant memory
    Stamp {
        elf_path: PathBuf,
        #[arg(long, conflicts_with = "payload_file")]
        payload: Option<String>,
        #[arg(long = "payload-file", conflicts_with = "payload")]
        payload_file: Option<PathBuf>,
    },
    /// Read `.note.mantle.provenance` from an ELF64 binary in O(1) constant memory
    Read { elf_path: PathBuf },
    /// Extract canonical ELF64 `.dynsym` exported ABI surface & `mantle.elf-abi.v1` BLAKE3 digest
    Abi { elf_path: PathBuf },
    /// Compare exported ELF64 `.dynsym` ABIs between two shared libraries for zero-rebuild early
    /// cutoff
    #[command(name = "abi-diff")]
    AbiDiff { old_elf: PathBuf, new_elf: PathBuf },
    /// Build a C/C++ shared-library + binary manifest with ELF `.dynsym` ABI early cutoff & local
    /// CAS
    #[command(name = "cpp-build")]
    CppBuild {
        /// Path to JSON manifest (`{ "libs": [...], "bins": [...] }`)
        #[arg(long)]
        manifest: PathBuf,
        /// Output directory for `.so` libraries, executables, `.cas/`, and `abi_digests.json`
        #[arg(long = "out-dir")]
        out_dir: PathBuf,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub(crate) enum WasmComponentAction {
    /// Evaluate a typed Nickel request and execute every available component stage.
    Build {
        /// Typed Nickel expression producing a ComponentPipelineRequest.
        request: PathBuf,

        /// New output directory for portable artifacts and the execution report.
        #[arg(long)]
        out: PathBuf,

        /// Additional Nickel import path; repeatable.
        #[arg(long = "import-path", short = 'I')]
        import_paths: Vec<PathBuf>,

        /// Scratch parent; must equal the output parent for atomic publication.
        #[arg(long)]
        scratch_parent: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub(crate) enum FilegenCommandAction {
    /// Render a no-mutate generated-file plan
    Plan {
        /// Project manifest to inspect
        #[arg(long, default_value_os_t = filegen_cmd::default_manifest_path())]
        manifest: PathBuf,

        /// Write the reviewed plan JSON to this path
        #[arg(long = "plan-out")]
        plan_out: Option<PathBuf>,
    },

    /// Apply a reviewed generated-file plan after drift checks
    Apply {
        /// Project manifest to inspect
        #[arg(long, default_value_os_t = filegen_cmd::default_manifest_path())]
        manifest: PathBuf,

        /// Reviewed plan JSON produced by `mantle filegen plan --plan-out`
        #[arg(long)]
        plan: PathBuf,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub(crate) enum ImportAction {
    /// Plan or apply external pin files into Mantle project files
    Pins {
        #[command(subcommand)]
        action: PinImportAction,
    },

    /// Plan or apply a Cargo workspace scaffold for the offline Cargo build lane
    Cargo {
        /// Render the no-mutate plan (default when --apply is absent)
        #[arg(long)]
        plan: bool,

        /// Write the accepted scaffold files if the plan has no blockers
        #[arg(long)]
        apply: bool,

        /// Select a package when the workspace has multiple members
        #[arg(long)]
        package: Option<String>,

        /// Select a binary when the package has multiple binary targets
        #[arg(long)]
        binary: Option<String>,

        /// Generated Mantle project file
        #[arg(long, default_value = "mantle-project.ncl")]
        project_file: String,

        /// Generated Mantle inputs file
        #[arg(long, default_value = ".mantle/inputs.ncl")]
        inputs_file: String,

        /// Cargo target triple for the offline build package
        #[arg(long, default_value = "x86_64-unknown-linux-musl")]
        target: String,

        /// Cargo profile for the generated package
        #[arg(long, default_value = "release")]
        profile: String,
        #[command(flatten)]
        acquisition: cargo_import_cli::CargoAcquisitionArgs,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub(crate) enum PinImportAction {
    /// Render a no-mutate pin import plan
    Plan {
        /// External pin importer to use
        #[arg(long, value_enum, default_value = "nixtamal")]
        importer: PinImporter,

        /// External pin facts file to import
        #[arg(long, default_value = pin_import::PinImportShellOptions::default_pins_file())]
        pins_file: PathBuf,

        /// Planned Mantle project manifest path
        #[arg(long, default_value = crunch_project::PIN_IMPORT_DEFAULT_PROJECT_FILE)]
        project_file: String,

        /// Planned Mantle lockfile path
        #[arg(long, default_value = crunch_project::PIN_IMPORT_DEFAULT_LOCK_FILE)]
        lock_file: String,

        /// Planned generated inputs path
        #[arg(long, default_value = crunch_project::PIN_IMPORT_DEFAULT_INPUTS_FILE)]
        inputs_file: String,
    },

    /// Apply a blocker-free pin import plan immediately after recomputing it
    Apply {
        /// External pin importer to use
        #[arg(long, value_enum, default_value = "nixtamal")]
        importer: PinImporter,

        /// External pin facts file to import
        #[arg(long, default_value = pin_import::PinImportShellOptions::default_pins_file())]
        pins_file: PathBuf,

        /// Planned Mantle project manifest path
        #[arg(long, default_value = crunch_project::PIN_IMPORT_DEFAULT_PROJECT_FILE)]
        project_file: String,

        /// Planned Mantle lockfile path
        #[arg(long, default_value = crunch_project::PIN_IMPORT_DEFAULT_LOCK_FILE)]
        lock_file: String,

        /// Planned generated inputs path
        #[arg(long, default_value = crunch_project::PIN_IMPORT_DEFAULT_INPUTS_FILE)]
        inputs_file: String,
    },
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PinImporter {
    Nixtamal,
    Flake,
    Npins,
    Niv,
}

impl PinImporter {
    fn as_str(self) -> &'static str {
        match self {
            PinImporter::Nixtamal => pin_import::PIN_IMPORTER_NIXTAMAL,
            PinImporter::Flake => pin_import::PIN_IMPORTER_FLAKE,
            PinImporter::Npins => pin_import::PIN_IMPORTER_NPINS,
            PinImporter::Niv => pin_import::PIN_IMPORTER_NIV,
        }
    }
}

#[derive(Subcommand, Debug, Clone)]
pub(crate) enum RefactorAction {
    /// Show available structured refactor sessions
    List,
    /// Plan/check a structured refactor session without mutating files
    Plan {
        /// Refactor session id
        session: String,
        /// Project root to inspect (default: current directory)
        #[arg(long)]
        root: Option<PathBuf>,
        /// Store prefixes to validate, repeatable
        #[arg(long = "refactor-store-prefix")]
        store_prefixes: Vec<String>,
    },
    /// Alias for plan; exits non-zero when conflicts exist
    Check {
        /// Refactor session id
        session: String,
        /// Project root to inspect (default: current directory)
        #[arg(long)]
        root: Option<PathBuf>,
        /// Store prefixes to validate, repeatable
        #[arg(long = "refactor-store-prefix")]
        store_prefixes: Vec<String>,
    },
    /// Explicitly apply a bounded structured refactor session
    Apply {
        /// Refactor session id; required to avoid accidental migration
        session: Option<String>,
        /// Project root to mutate (default: current directory)
        #[arg(long)]
        root: Option<PathBuf>,
        /// Store prefixes to validate, repeatable
        #[arg(long = "refactor-store-prefix")]
        store_prefixes: Vec<String>,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub(crate) enum TranscriptAction {
    /// Run a Markdown executable transcript
    Run {
        /// Transcript markdown file to execute
        transcript: PathBuf,

        /// Output artifact path for transcript evidence (defaults to `<transcript>.output.json`)
        #[arg(long)]
        output: Option<PathBuf>,

        /// Mantle binary to execute for visible `mantle` blocks (defaults to current executable)
        #[arg(long = "mantle-bin")]
        mantle_bin: Option<PathBuf>,

        /// Permit transcripts marked `in_place: true` to run against caller state
        #[arg(long)]
        allow_in_place: bool,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum BootstrapPinAction {
    /// Poll all declared upstream releases and save a preimage-bound plan.
    Check {
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(long)]
        cache_dir: PathBuf,
        #[arg(long)]
        plan: PathBuf,
    },
    /// Verify and apply a reviewed plan to TOML pins and derived Nickel readers.
    Apply {
        #[arg(long, default_value = ".")]
        root: PathBuf,
        #[arg(long)]
        plan: PathBuf,
        #[arg(long, required = true)]
        reviewed: bool,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum BootstrapAction {
    /// Rewrite declared dynamic ELF references before a build output is published.
    ElfRelocate {
        /// Existing ELF regular file inside a flat-store output member.
        file: PathBuf,
        /// Number of parent directories beneath that output's root.
        #[arg(long)]
        depth: usize,
        /// Exact NEEDED string, dependency member, member-relative library path (repeat).
        #[arg(long, num_args = 3)]
        needed: Vec<String>,
        /// Exact RUNPATH string, dependency member, member-relative directory (repeat).
        #[arg(long, num_args = 3)]
        runpath: Vec<String>,
    },

    /// Report executable and unsupported source-root operations from live host observations
    Capabilities,

    /// Verify a copied fixed-point evidence bundle without executing a proof.
    TrustReport {
        #[arg(long)]
        proof_root: PathBuf,
    },

    /// Internal inherited-channel replay by the source-built predecessor.
    #[command(hide = true)]
    SourceBuiltReplay {
        #[arg(long)]
        proof_root: PathBuf,
        #[arg(long)]
        stage_id: String,
        #[arg(long, value_parser = clap::value_parser!(i32).range(3..))]
        capture_fd: i32,
        #[arg(long)]
        expected_proof_digest: String,
        #[arg(long)]
        expected_action_plan_digest: String,
        #[arg(long)]
        host_mantle_digest: String,
        #[arg(long)]
        bwrap: PathBuf,
    },

    /// Produce the deterministic whole-bootstrap parity gap report
    ParityReport {
        /// Fail closed unless the requested parity axes are complete
        #[arg(long = "require")]
        require: Vec<bootstrap_parity::ParityAxis>,
    },

    /// Materialize or import a source-built Rust provider after validation
    RustSourceProvider {
        /// Source-built Rust provider recipe anchor
        #[arg(long, default_value = "bootstrap/rust-source.ncl")]
        recipe: PathBuf,

        /// Explicit Rust source provider route plan; defaults to recipe-relative
        /// rust-source-plan.ncl
        #[arg(long)]
        route_plan: Option<PathBuf>,

        /// Independently produced full-source native-provider admission report.
        /// When present, materialization must publish a validated binding receipt.
        #[arg(
            long,
            conflicts_with = "import_dir",
            requires_all = ["full_source_host_tools", "full_source_rust_sources"]
        )]
        full_source_admission: Option<PathBuf>,

        /// Receipt-bound Make, CMake, Python, Perl, and BusyBox manifest for the full-source route.
        #[arg(long, conflicts_with = "import_dir", requires = "full_source_admission")]
        full_source_host_tools: Option<PathBuf>,

        /// Directory of verified `<source-id>.tar.gz` archives; full-source mode forbids network
        /// fetches.
        #[arg(long, conflicts_with = "import_dir", requires = "full_source_admission")]
        full_source_rust_sources: Option<PathBuf>,

        /// Existing provider directory to validate and import instead of materializing
        #[arg(long)]
        import_dir: Option<PathBuf>,

        /// Compile a provider-local no_std smoke crate after validation/import
        #[arg(long)]
        smoke: bool,

        /// Directory where provider smoke stdout/stderr, metadata, output, and JSON summary are
        /// written
        #[arg(long, requires = "smoke")]
        smoke_evidence_dir: Option<PathBuf>,

        /// Planned output directory for the Rust provider
        #[arg(long)]
        output_dir: PathBuf,

        /// Create and retain the materialization work directory for source and stage evidence.
        #[arg(long, conflicts_with = "import_dir")]
        scratch_dir: Option<PathBuf>,
    },

    /// Materialize receipt-bound Make, CMake, Python, Perl, and BusyBox evidence.
    FullSourceRustHostTools {
        #[arg(long)]
        admission_report: PathBuf,
        #[arg(long)]
        make_root: PathBuf,
        #[arg(long)]
        make_attestation: PathBuf,
        #[arg(long)]
        cmake_root: PathBuf,
        #[arg(long)]
        cmake_attestation: PathBuf,
        #[arg(long)]
        python_root: PathBuf,
        #[arg(long)]
        python_attestation: PathBuf,
        #[arg(long)]
        perl_root: PathBuf,
        #[arg(long)]
        perl_attestation: PathBuf,
        #[arg(long)]
        busybox_root: PathBuf,
        #[arg(long)]
        busybox_attestation: PathBuf,
        #[arg(long)]
        linux_headers_root: PathBuf,
        #[arg(long)]
        linux_headers_attestation: PathBuf,
        #[arg(long)]
        output_dir: PathBuf,
    },

    /// Bind a normalized full-source C/C++ provider to an expected BLAKE3 identity
    FullSourceProviderAdmit {
        /// Materialized normalized provider directory
        #[arg(long)]
        provider_dir: PathBuf,

        /// Independently authenticated expected provider-tree BLAKE3
        #[arg(long)]
        expected_output_blake3: String,

        /// Complete materialized fixed-fetch source closure for this provider graph
        #[arg(long)]
        source_closure: PathBuf,

        /// Independently authenticated expected source-closure manifest BLAKE3
        #[arg(long)]
        expected_source_closure_blake3: String,

        /// New admission report path; existing files are never replaced
        #[arg(long)]
        report: PathBuf,

        /// Adopt the independently admitted provider into the selected local store state.
        #[arg(long)]
        adopt_state: bool,
    },

    /// Materialize a zero-seed source-built native toolchain closure manifest
    NativeToolchainClosure {
        /// Validated source-built Rust provider directory
        #[arg(long)]
        rust_source_provider: PathBuf,

        /// Source-built host-native provider root containing cc/ld/libc/sysroot closure
        #[arg(long)]
        host_root: PathBuf,

        /// Source-built target musl provider root containing target-prefixed helpers
        #[arg(long)]
        target_root: PathBuf,

        /// Output manifest path; must not already exist
        #[arg(long)]
        output: PathBuf,
    },

    /// Run build-profile preflight, build a bootstrap derivation, and save evidence
    Validate {
        /// Bootstrap .ncl derivation to validate
        target: PathBuf,

        /// Additional import paths for Nickel
        #[arg(long = "import-path", short = 'I')]
        import_paths: Vec<PathBuf>,

        /// Directory where doctor/build/summary evidence is written
        #[arg(long)]
        evidence_dir: Option<PathBuf>,

        /// Bootstrap .ncl prerequisites to build before the target, reusing the same store/state
        #[arg(long = "warmup")]
        warmups: Vec<PathBuf>,

        /// Reuse the existing state/store directories instead of treating this as a fresh run
        #[arg(long)]
        resume: bool,

        /// Maximum number of concurrent builds
        #[arg(short, long)]
        jobs: Option<u32>,

        /// Reject degraded hermetic behavior once strict-mode blockers exist.
        #[arg(long, conflicts_with = "impure")]
        strict_hermetic: bool,

        /// Permit ambient host dependencies; outputs are not proof-eligible.
        #[arg(long, conflicts_with = "strict_hermetic")]
        impure: bool,
    },
}

// Release commands retain full evidence selections so clap and release JSON compatibility remain
// explicit.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand, Debug, Clone)]
pub enum ReleaseAction {
    /// Create a release evidence bundle from local artifacts
    Create {
        /// Release identifier recorded in the bundle manifest
        #[arg(long)]
        release_id: String,

        /// Output directory for the bundle (default: target/release-evidence/<release-id>)
        #[arg(long)]
        bundle_dir: Option<PathBuf>,

        /// Release binary artifact to bundle (repeat for multiple binaries)
        #[arg(long = "binary", required = true)]
        binary: Vec<PathBuf>,

        /// Full self-hosting proof bundle directory from ./scripts/prove-self-hosting.sh
        #[arg(long)]
        proof_bundle: PathBuf,

        /// Provider-backed Cargo-free fixed-point proof bundle to package as bounded
        /// release-adjacent evidence
        #[arg(long)]
        provider_fixed_point_proof: Option<PathBuf>,

        /// Optional canonical reproducibility report to package in the bundle
        #[arg(long)]
        reproducibility_report: Option<PathBuf>,

        /// External source archive URL witnesses can fetch before rebuilding
        #[arg(long, conflicts_with = "git_source_url")]
        source_acquisition_url: Option<String>,

        /// Optional path to a versioned source-observation binding (JSON) recorded with the release
        /// source
        #[arg(long)]
        source_observation: Option<PathBuf>,

        /// Git remote URL witnesses can fetch to derive the release source archive
        #[arg(long, requires = "git_source_commit")]
        git_source_url: Option<String>,

        /// Pinned Git commit for --git-source-url
        #[arg(long, requires = "git_source_url")]
        git_source_commit: Option<String>,

        /// Optional Git ref that must resolve to --git-source-commit during witness replay
        #[arg(long, requires = "git_source_url")]
        git_source_ref: Option<String>,

        /// Optional Git tag that must resolve to --git-source-commit during witness replay
        #[arg(long, requires = "git_source_url")]
        git_source_tag: Option<String>,

        /// Workflow command identity recorded in the manifest
        #[arg(long, default_value = "./scripts/prove-self-hosting.sh")]
        workflow_command: String,

        /// Cairn handoff descriptor whose referenced artifact and policy bytes are measured,
        /// bundled, and bound to this exact release
        #[arg(long = "cairn-handoff")]
        cairn_handoff: Option<PathBuf>,

        /// External evidence sidecar file to bundle opaquely (repeat with matching
        /// role/schema/scope)
        #[arg(long = "external-evidence")]
        external_evidence: Vec<PathBuf>,

        /// Role for each --external-evidence entry, e.g. stack-provenance-trace
        #[arg(long = "external-evidence-role")]
        external_evidence_role: Vec<String>,

        /// Schema identifier for each --external-evidence entry
        #[arg(long = "external-evidence-schema")]
        external_evidence_schema: Vec<String>,

        /// Claim scope for each --external-evidence entry
        #[arg(long = "external-evidence-claim-scope")]
        external_evidence_claim_scope: Vec<String>,

        /// Non-claim text applied to bundled external evidence entries
        #[arg(long = "external-evidence-non-claim")]
        external_evidence_non_claim: Vec<String>,

        /// Kani toolchain identity metadata JSON linked to a bundled Kani receipt
        #[arg(long = "kani-toolchain-evidence")]
        kani_toolchain_evidence: Vec<PathBuf>,

        /// Valence stack-provenance sidecar to package as bounded external evidence
        #[arg(long = "stack-provenance-sidecar", requires = "stack_provenance_valence_receipt")]
        stack_provenance_sidecar: Option<PathBuf>,

        /// Valence stack-provenance graph report/receipt for the sidecar
        #[arg(long = "stack-provenance-valence-receipt", requires = "stack_provenance_sidecar")]
        stack_provenance_valence_receipt: Option<PathBuf>,

        /// Release binary input this stack-provenance sidecar names; required when multiple
        /// binaries are bundled
        #[arg(long = "stack-provenance-binary", requires = "stack_provenance_sidecar")]
        stack_provenance_binary: Option<PathBuf>,

        /// Capability root for content-bound requirement input and evidence files
        #[arg(long = "requirement-evidence-root", requires = "requirement_evidence_input")]
        requirement_evidence_root: Option<PathBuf>,

        /// Capability-relative content-bound requirement creation input
        #[arg(long = "requirement-evidence-input", requires = "requirement_evidence_root")]
        requirement_evidence_input: Option<String>,

        /// Workflow version recorded in the manifest
        #[arg(long, default_value = "mantle-self-hosting-proof-v2")]
        workflow_version: String,
    },
    /// Verify a release evidence bundle using bundle-local contents only
    Verify {
        /// Bundle directory to verify
        bundle_dir: PathBuf,

        /// Fail unless a verified reproducibility report is present and matched
        #[arg(long)]
        require_reproducible: bool,

        /// Require StageX-class lineage proof with no-quorum profile
        #[arg(long)]
        require_stagex_no_quorum: bool,

        /// Canonical deterministic build proof artifact from `release reproduce`
        #[arg(long)]
        deterministic_proof: Option<PathBuf>,

        /// Canonical deterministic sandbox isolation evidence artifact from `release reproduce`
        #[arg(long)]
        deterministic_sandbox_isolation_evidence: Option<PathBuf>,

        /// Fail unless deterministic proof artifacts prove release-artifact determinism
        #[arg(long)]
        require_deterministic_release: bool,

        /// Cargo-free provider fixed-point proof bundle to validate as bounded release-adjacent
        /// evidence
        #[arg(long)]
        provider_fixed_point_proof: Option<PathBuf>,

        /// Fail unless a bundled external evidence entry with this role is present (repeatable)
        #[arg(long = "require-external-evidence-role")]
        require_external_evidence_role: Vec<String>,

        /// Fail unless a valid provider fixed-point proof bundle is supplied
        #[arg(long)]
        require_provider_fixed_point_proof: bool,

        /// Release verification profile; onix-stack requires Valence stack-provenance evidence
        #[arg(long = "release-profile", default_value = "generic")]
        release_profile: String,

        /// Stack-provenance policy for generic releases; release-profile can require a stricter
        /// mode
        #[arg(long = "stack-provenance", value_parser = ["optional", "required"], default_value = "optional")]
        stack_provenance: String,

        /// Content-bound requirement coverage policy for this verification
        #[arg(long = "requirement-coverage", value_parser = ["optional", "required"], default_value = "optional")]
        requirement_coverage: String,

        /// Trusted source-review verification policy; supplying it requires accepted source review
        #[arg(long)]
        source_review_policy: Option<PathBuf>,

        /// Require accepted source review under an explicitly supplied trusted policy
        #[arg(long)]
        require_source_review: bool,
    },
    /// Pack, inspect, or unpack an opt-in chaptered release transport
    Transport {
        #[command(subcommand)]
        action: ReleaseTransportAction,
    },
    /// Bind bundle-local function-address evidence into a Cairn-ready Mantle receipt
    FunctionAddressBind {
        /// Verified release evidence bundle containing the selected external evidence rows
        bundle_dir: PathBuf,

        /// Function-address policy mode recorded in the receipt
        #[arg(long, value_parser = ["optional", "required"], default_value = "optional")]
        mode: String,

        /// Render the canonical Preserves-backed function-address binding already declared by the
        /// manifest
        #[arg(long = "from-preserves-binding")]
        from_preserves_binding: bool,

        /// Bundle-relative function-address sidecar path declared in external evidence
        #[arg(
            long,
            required_unless_present = "from_preserves_binding",
            conflicts_with = "from_preserves_binding"
        )]
        sidecar: Option<String>,

        /// Bundle-relative Valence receipt path declared in external evidence
        #[arg(
            long = "valence-receipt",
            required_unless_present = "from_preserves_binding",
            conflicts_with = "from_preserves_binding"
        )]
        valence_receipt: Option<String>,

        /// Bundle-relative Kamacite receipt path declared in external evidence
        #[arg(long = "kamacite-receipt", conflicts_with = "from_preserves_binding")]
        kamacite_receipt: Option<String>,

        /// Bundle-relative release binary path; required when the bundle has multiple binaries
        #[arg(long = "release-binary", conflicts_with = "from_preserves_binding")]
        release_binary: Option<String>,

        /// New output path for the canonical Mantle binding receipt
        #[arg(long = "receipt-out")]
        receipt_out: PathBuf,
    },
    /// Rebuild and compare published release artifacts, then write a reproducibility report
    Reproduce {
        /// Bundle directory to verify and reproduce
        bundle_dir: PathBuf,

        /// Empty output directory where the rebuild command writes reproduced bundle artifact paths
        #[arg(long)]
        rebuild_output_dir: PathBuf,

        /// Rebuild command to execute with CRUNCH_REPRODUCE_* environment variables
        #[arg(long)]
        rebuild_command: PathBuf,

        /// Additional argument passed to the rebuild command (repeatable)
        #[arg(long = "rebuild-arg")]
        rebuild_args: Vec<OsString>,

        /// Workflow version recorded in the reproducibility report
        #[arg(long, default_value = "mantle-release-reproducibility-v1")]
        workflow_version: String,

        /// Output path for the canonical reproducibility report
        #[arg(long)]
        report_path: Option<PathBuf>,

        /// Run a repeated clean-store deterministic proof attempt after the main rebuild (0
        /// disables)
        #[arg(long, default_value_t = 0)]
        deterministic_proof_runs: u32,

        /// Empty directory for repeated deterministic proof run work areas
        #[arg(long)]
        deterministic_proof_dir: Option<PathBuf>,
    },
    /// Evaluate a digest-bound universe before making any global reproducibility claim
    GlobalReproducibility {
        /// Global reproducibility universe manifest JSON
        #[arg(long)]
        universe: PathBuf,

        /// Global reproducibility policy JSON
        #[arg(long)]
        policy: PathBuf,

        /// Surface evidence JSON file; may be repeated and may contain one object or an array
        #[arg(long = "evidence")]
        evidence: Vec<PathBuf>,

        /// Optional path where the canonical report JSON is written
        #[arg(long)]
        report_path: Option<PathBuf>,
    },
    /// Derive global reproducibility surface evidence from a verified release bundle
    GlobalReproducibilityEvidence {
        /// Global reproducibility universe manifest JSON
        #[arg(long)]
        universe: PathBuf,

        /// Global reproducibility policy JSON
        #[arg(long)]
        policy: PathBuf,

        /// Release evidence bundle directory
        #[arg(long)]
        bundle_dir: PathBuf,

        /// Release verification directory containing release/witness attestations
        #[arg(long)]
        verification_dir: PathBuf,

        /// JSON output from `mantle attest release-verify --json`
        #[arg(long)]
        release_verify_json: PathBuf,

        /// Output path for generated surface evidence JSON
        #[arg(long)]
        evidence_path: PathBuf,
    },
    /// Validate, canonicalize, and aggregate reproducibility gauntlet evidence
    Gauntlet {
        #[command(subcommand)]
        action: ReleaseGauntletAction,
    },
    /// Compare release bundle artifacts against located Nix-built artifacts and emit a Nix witness
    /// receipt
    NixWitness {
        /// Bundle directory whose release artifacts are the Mantle side of the comparison
        bundle_dir: PathBuf,

        /// Directory containing Nix-built artifacts at the same relative paths as the release
        /// bundle binaries
        #[arg(long)]
        nix_output_dir: PathBuf,

        /// Canonical deterministic build proof artifact proving the Mantle side first
        #[arg(long)]
        deterministic_proof: PathBuf,

        /// Output path for the canonical Nix cross-builder witness receipt
        #[arg(long)]
        receipt_path: Option<PathBuf>,

        /// Rust toolchain identity shared by the recorded policy
        #[arg(long)]
        rust_toolchain_identity: String,

        /// Target triple shared by the recorded policy
        #[arg(long)]
        target_triple: String,

        /// Ordered build flag/RUSTFLAGS entry recorded in the policy (repeatable, order-sensitive)
        #[arg(long = "build-flag", allow_hyphen_values = true)]
        build_flags: Vec<String>,

        /// Linker identity recorded in the policy, when known
        #[arg(long)]
        linker_identity: Option<String>,

        /// Strip/debug normalization policy
        #[arg(long, default_value = "recorded-release-policy")]
        strip_debug_policy: String,

        /// SOURCE_DATE_EPOCH normalization policy
        #[arg(long, default_value = "recorded-release-policy")]
        source_date_epoch_policy: String,

        /// Nix derivation identity used for the cross-builder comparison
        #[arg(long)]
        nix_derivation_identity: String,

        /// Nix output/store identity used for the cross-builder comparison
        #[arg(long)]
        nix_output_identity: String,

        /// Fail if the Nix-built artifact digest set does not exactly match the Mantle release
        /// artifacts
        #[arg(long)]
        require_match: bool,
    },
    /// Create and sign a release attestation for a verified release bundle
    Attest {
        /// Bundle directory to attest
        bundle_dir: PathBuf,

        /// Output directory for attestation sidecars (default:
        /// target/release-verification/<release-id>)
        #[arg(long)]
        verification_dir: Option<PathBuf>,

        /// Path to a Nix-format ed25519 signing keypair file
        #[arg(long)]
        signing_key: Option<PathBuf>,
    },
    /// Export a portable witness-request directory from verified public artifacts
    WitnessExport {
        /// Verified release-evidence bundle directory to export
        bundle_dir: PathBuf,

        /// Verification directory containing the signed release attestation
        #[arg(long)]
        verification_dir: Option<PathBuf>,

        /// Output directory for the witness request (default:
        /// target/release-witness-requests/<release-id>)
        #[arg(long)]
        request_dir: Option<PathBuf>,
    },
    /// Replay an exported witness request into witness sidecars and rebuild audit evidence
    WitnessRebuild {
        /// Exported witness request directory produced by `crunch release witness-export`
        request_dir: PathBuf,

        /// Scratch root for the rebuild work area (default: $MANTLE_WITNESS_SCRATCH_DIR or
        /// <request-dir>.work)
        #[arg(long)]
        scratch_dir: Option<PathBuf>,

        /// Run request validation and workflow preflight only, without rebuilding or writing
        /// sidecars
        #[arg(long)]
        check: bool,

        /// Require source acquisition metadata and fetch the source archive independently
        /// before rebuilding
        #[arg(long, conflicts_with = "require_git_source")]
        require_independent_source: bool,

        /// Require Git source metadata and derive the source archive from the declared Git origin
        /// before rebuilding
        #[arg(long)]
        require_git_source: bool,

        /// Stable witness identity recorded in the attestation (default: signer key name)
        #[arg(long)]
        identity: Option<String>,

        /// Short target-system label for the rebuild environment summary
        #[arg(long)]
        system: Option<String>,

        /// Short toolchain label for the rebuild environment summary
        #[arg(long)]
        toolchain: Option<String>,

        /// Short host-class label for the rebuild environment summary
        #[arg(long)]
        host_class: Option<String>,

        /// Path to a Nix-format ed25519 signing keypair file
        #[arg(long)]
        signing_key: Option<PathBuf>,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum ArtifactAction {
    /// Validate and receipt a spec-admitted frontend artifact export
    Export {
        /// Artifact ref to export, e.g. mantle://blake3/...
        #[arg(long = "artifact-ref")]
        artifact_ref: String,

        /// JSON frontend artifact admission attestation or sidecar
        #[arg(long)]
        attestation: PathBuf,

        /// Already-materialized artifact path; skips storage lookup when provided
        #[arg(long = "materialized-path")]
        materialized_path: Option<PathBuf>,

        /// Storage-backed export destination path when --materialized-path is not provided
        #[arg(long = "out")]
        out: Option<PathBuf>,

        /// Expected artifact digest, formatted as blake3:<lowercase-hex>
        #[arg(long = "artifact-digest")]
        artifact_digest: String,

        /// Expected frontend spec id
        #[arg(long = "spec-id")]
        spec_id: Option<String>,

        /// Expected frontend spec version
        #[arg(long = "spec-version")]
        spec_version: Option<String>,

        /// Expected frontend spec BLAKE3 hash
        #[arg(long = "spec-hash")]
        spec_hash: Option<String>,

        /// Export destination mode recorded in the receipt
        #[arg(long = "destination-mode", default_value = frontend_artifact_export::FRONTEND_ARTIFACT_EXPORT_MODE_DIRECTORY)]
        destination_mode: String,

        /// Content provenance entries in KEY=VALUE form; may be repeated
        #[arg(long = "content-provenance")]
        content_provenance: Vec<String>,

        /// Write the export receipt JSON to this path
        #[arg(long = "receipt-out")]
        receipt_out: Option<PathBuf>,
    },

    /// Import local content into Mantle's frontend artifact store
    Import {
        /// File, symlink, or directory to import
        path: PathBuf,

        /// Write the import report JSON to this path
        #[arg(long = "report-out")]
        report_out: Option<PathBuf>,
    },

    /// Project admitted frontend objects into an atomic local OCI image layout.
    OciExport {
        /// Sealed `mantle-oci-projection-v1` document.
        #[arg(long)]
        projection: PathBuf,

        /// Exact frontend specification material named by the admission binding.
        #[arg(long = "spec-material")]
        spec_material: PathBuf,

        /// Exact source admission bundle reduced into the sealed projection.
        #[arg(long = "source-admissions")]
        source_admissions: PathBuf,

        /// New OCI image-layout directory; existing destinations are rejected.
        #[arg(long)]
        out: PathBuf,
    },

    /// Verify and admit a local OCI image layout into the Mantle object store.
    OciImport {
        /// Local non-symlink OCI image-layout directory.
        #[arg(long)]
        layout: PathBuf,

        /// Atomic destination for the import/reconstruction report.
        #[arg(long = "report-out")]
        report_out: PathBuf,
    },

    /// Publish an admitted local OCI layout through a bounded registry transport.
    OciPush {
        /// Verified local OCI image-layout directory to publish.
        #[arg(long)]
        layout: PathBuf,

        /// Registry origin; HTTPS is required unless --allow-http is explicit.
        #[arg(long)]
        registry: String,

        /// Lowercase OCI repository path.
        #[arg(long)]
        repository: String,

        /// Image tag; Mantle also publishes metadata and signature companion tags.
        #[arg(long)]
        reference: String,

        /// Typed Nickel trust policy authorizing this repository and signer set.
        #[arg(long = "trust-policy")]
        trust_policy: PathBuf,

        /// Existing Ed25519 signing key; repeat to satisfy multi-key policy.
        #[arg(long = "signing-key", required = true)]
        signing_keys: Vec<PathBuf>,

        /// Optional bounded file containing one bearer token; its path and bytes are not receipted.
        #[arg(long = "bearer-token-file")]
        bearer_token_file: Option<PathBuf>,

        /// Permit explicit plain HTTP, intended only for controlled local registries.
        #[arg(long)]
        allow_http: bool,

        /// New destination for the contracted registry push receipt.
        #[arg(long = "receipt-out")]
        receipt_out: PathBuf,
    },

    /// Pull immutable OCI image and Mantle metadata manifests, then admit the exact layout.
    OciPull {
        /// Registry origin; HTTPS is required unless --allow-http is explicit.
        #[arg(long)]
        registry: String,

        /// Lowercase OCI repository path.
        #[arg(long)]
        repository: String,

        /// Image tag; Mantle also resolves TAG.mantle-metadata.
        #[arg(long)]
        reference: String,

        /// Immutable image-manifest SHA-256 from the push receipt.
        #[arg(long = "expected-manifest-digest")]
        expected_manifest_digest: String,

        /// Immutable Mantle metadata-manifest SHA-256 from the push receipt.
        #[arg(long = "expected-metadata-manifest-digest")]
        expected_metadata_manifest_digest: String,

        /// Immutable Mantle signature-manifest SHA-256 from the push receipt.
        #[arg(long = "expected-signature-manifest-digest")]
        expected_signature_manifest_digest: String,

        /// Typed Nickel trust policy authorizing this repository and signer set.
        #[arg(long = "trust-policy")]
        trust_policy: PathBuf,

        /// Optional bounded file containing one bearer token; its path and bytes are not receipted.
        #[arg(long = "bearer-token-file")]
        bearer_token_file: Option<PathBuf>,

        /// Permit explicit plain HTTP, intended only for controlled local registries.
        #[arg(long)]
        allow_http: bool,

        /// New destination for the reconstructed verified OCI image layout.
        #[arg(long)]
        out: PathBuf,

        /// New destination for the ordinary OCI import/admission report.
        #[arg(long = "report-out")]
        report_out: PathBuf,

        /// New destination for the contracted registry pull receipt.
        #[arg(long = "receipt-out")]
        receipt_out: PathBuf,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum ReleaseTransportAction {
    /// Pack a verified release directory into a chaptered transport directory
    Pack {
        /// Verified release evidence directory
        bundle_dir: PathBuf,

        /// New transport directory containing release.tgz and receipt.json
        #[arg(long)]
        to: PathBuf,
    },
    /// Inspect and validate a chaptered release transport directory
    Inspect {
        /// Transport directory containing release.tgz and receipt.json
        transport_dir: PathBuf,
    },
    /// Unpack a validated chaptered transport into a verified release directory
    Unpack {
        /// Transport directory containing release.tgz and receipt.json
        transport_dir: PathBuf,

        /// New destination for the verified release evidence directory
        #[arg(long)]
        to: PathBuf,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum ReleaseGauntletAction {
    /// Validate and rewrite a gauntlet report as canonical compact JSON
    Canonicalize {
        /// Report kind to parse and canonicalize
        #[arg(long, value_enum)]
        kind: GauntletReportKind,

        /// Input report JSON
        input: PathBuf,

        /// Output path for canonical JSON; stdout when omitted
        #[arg(long)]
        output: Option<PathBuf>,
    },

    /// Aggregate current track evidence into a continuous gauntlet report
    Continuous {
        /// Current claim-boundary context JSON
        #[arg(long)]
        context: PathBuf,

        /// Track evidence JSON object or array; repeat for multiple files
        #[arg(long = "track", required = true)]
        track: Vec<PathBuf>,

        /// Output path for the canonical aggregate report
        #[arg(long)]
        report_path: Option<PathBuf>,
    },

    /// Evaluate the strict hermeticity regression suite plan and fixture evidence
    StrictHermeticityRegression {
        /// Stable run identifier for this suite execution
        #[arg(long)]
        run_id: String,

        /// Suite plan JSON
        #[arg(long)]
        plan: PathBuf,

        /// Case evidence JSON object or array; repeat for multiple files
        #[arg(long = "evidence", required = true)]
        evidence: Vec<PathBuf>,

        /// Output path for the canonical suite report
        #[arg(long)]
        report_path: Option<PathBuf>,
    },
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum GauntletReportKind {
    AdversarialHermeticity,
    BootstrapPressure,
    SubstitutionCacheAttack,
    NixMantleComparison,
    ReleaseRepeatability,
    Continuous,
    StrictHermeticityRegression,
}

impl GauntletReportKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::AdversarialHermeticity => "adversarial-hermeticity",
            Self::BootstrapPressure => "bootstrap-pressure",
            Self::SubstitutionCacheAttack => "substitution-cache-attack",
            Self::NixMantleComparison => "nix-mantle-comparison",
            Self::ReleaseRepeatability => "release-repeatability",
            Self::Continuous => "continuous",
            Self::StrictHermeticityRegression => "strict-hermeticity-regression",
        }
    }
}

#[derive(Subcommand, Debug, Clone)]
pub enum AttestAction {
    /// Show an artifact attestation for a store path
    Show {
        /// Logical store path, exported store path, or store path string
        path: String,
    },
    /// Assemble and print a runtime closure attestation for one or more roots
    Closure {
        /// Root logical store paths or exported store paths
        roots: Vec<String>,
    },
    /// Verify attestation bytes against canonical reconstruction
    Verify {
        #[command(subcommand)]
        target: AttestVerifyAction,
    },
    /// Diff two attestation documents or artifact selectors
    Diff { left: String, right: String },
    /// Render a project attestation from crunch-project.ncl, crunch.lock, and selected roots
    Project {
        /// Selected built roots for the project view
        roots: Vec<String>,
    },
    /// Show a signed release attestation from a verification directory
    ReleaseShow {
        /// Verification directory containing release-attestation.json
        verification_dir: PathBuf,
    },
    /// Show the trusted public key token for an existing signing keypair
    KeyShow {
        /// Path to a Nix-format ed25519 signing keypair file (defaults to the configured signing
        /// key)
        #[arg(long)]
        signing_key: Option<PathBuf>,
    },
    /// Create and sign a witness attestation under a verification directory
    WitnessCreate {
        /// Verification directory containing release-attestation.json
        verification_dir: PathBuf,

        /// Rebuilt binary outputs in the same order as the published release artifacts
        #[arg(long = "rebuilt-binary", required = true)]
        rebuilt_binary: Vec<PathBuf>,

        /// Stable witness identity recorded in the attestation (default: signer key name)
        #[arg(long)]
        identity: Option<String>,

        /// Short target-system label for the rebuild environment summary
        #[arg(long)]
        system: String,

        /// Short toolchain label for the rebuild environment summary
        #[arg(long)]
        toolchain: String,

        /// Short host-class label for the rebuild environment summary
        #[arg(long)]
        host_class: String,

        /// Path to a Nix-format ed25519 signing keypair file
        #[arg(long)]
        signing_key: Option<PathBuf>,
    },
    /// Show witness attestations from a verification directory
    WitnessShow {
        /// Verification directory containing witnesses/*.json
        verification_dir: PathBuf,

        /// Optional witness identity to show
        identity: Option<String>,
    },
    /// Import returned witness sidecars into a verification directory
    WitnessImport {
        /// Verification directory containing release-attestation.json
        verification_dir: PathBuf,

        /// Source witness json file, witnesses/ directory, or verification dir with witnesses/
        source: PathBuf,
    },
    /// Initialize verifier-local policy and revocation files in a verification directory
    PolicyInit {
        /// Verification directory containing release-attestation.json
        verification_dir: PathBuf,

        /// Named policy profile to scaffold
        #[arg(long, value_enum)]
        profile: AttestPolicyProfileArg,

        /// Trusted release signer names recorded in policy.json
        #[arg(long = "trusted-release-signer", required = true)]
        trusted_release_signer: Vec<String>,

        /// Trusted witness identities recorded in policy.json for optional or witness-count
        /// profiles
        #[arg(long = "trusted-witness-identity")]
        trusted_witness_identity: Vec<String>,

        /// Positive witness minimum required by the witness-quorum profile
        #[arg(long)]
        min_matching_witnesses: Option<u32>,

        /// Supported policy field used to count independent witness domains
        #[arg(long)]
        independence_field: Option<String>,

        /// Overwrite existing policy.json and revocations.json
        #[arg(long)]
        force: bool,
    },
    /// Verify a release attestation, witness set, and policy from a verification directory
    ReleaseVerify {
        /// Verification directory containing attestation material and policy files
        verification_dir: PathBuf,

        /// Trusted public keys for release and witness signature verification (name:base64)
        #[arg(long = "trusted-public-key", value_delimiter = ',')]
        trusted_public_keys: Vec<String>,
    },
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, clap::ValueEnum)]
pub enum AttestPolicyProfileArg {
    SelfProofOnly,
    OptionalWitness,
    SingleWitness,
    WitnessQuorum,
}

#[derive(Subcommand, Debug, Clone)]
pub enum AttestVerifyAction {
    /// Verify a persisted artifact attestation
    Artifact { path: String },
    /// Verify a persisted runtime closure attestation
    Closure { roots: Vec<String> },
    /// Verify a synthesized project attestation against a saved envelope/file or expected digest
    Project {
        /// Saved project attestation JSON or envelope to compare against
        #[arg(long, conflicts_with = "digest")]
        file: Option<PathBuf>,

        /// Expected canonical digest hex to compare against
        #[arg(long, conflicts_with = "file")]
        digest: Option<String>,

        /// Selected built roots used to reconstruct the project attestation
        roots: Vec<String>,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum RemoteAction {
    #[cfg(target_os = "linux")]
    /// Explicitly configured owner-private Nix and asynchronous build gateway.
    Gateway {
        #[command(subcommand)]
        action: nix_gateway::api_host::GatewayAction,
    },
    #[command(hide = true)]
    UsageExecutor,
    /// Ticket management
    Ticket {
        #[command(subcommand)]
        action: RemoteTicketAction,
    },
    /// Print redacted remote queue, worker, and ticket status
    Status {
        /// Builder or coordinator endpoint id for the status snapshot
        #[arg(long, default_value = "local-builder")]
        endpoint_id: String,

        /// Configured server concurrency for the status snapshot
        #[arg(long, default_value_t = remote_build::DEFAULT_REMOTE_CONCURRENCY)]
        concurrency: u32,
    },
    /// Inspect, plan replay, execute replay, or retain remote failure debug bundles
    Debug {
        #[command(subcommand)]
        action: RemoteFailureDebugAction,
    },
    /// Serve or follow transient build facts outside build and store authority
    Live {
        #[command(subcommand)]
        action: RemoteLiveAction,
    },
    /// Validate an explicitly selected worker pool without dispatching
    Pool {
        #[command(subcommand)]
        action: RemotePoolAction,
    },
    /// Print remote server protocol metadata or serve one framed stdio session
    Serve {
        /// Builder endpoint id expected by clients
        #[arg(long, default_value = "local-builder")]
        endpoint_id: String,

        /// Transport binding to expose
        #[arg(long, value_enum, default_value = "metadata")]
        binding: RemoteServeBinding,

        /// Builder signing key id advertised in fixture framed responses
        #[arg(long, default_value = "builder-key")]
        signing_key_id: String,

        /// Executor used by stdio-once; fixture is deterministic, local-build runs derivation
        /// payloads locally
        #[arg(long, value_enum, default_value = "fixture")]
        executor: RemoteServeExecutor,

        /// Input ref already present on this builder; repeat for multiple refs
        #[arg(long = "present-input-ref")]
        present_input_refs: Vec<String>,

        /// Separate worker execution/CAS state; defaults to the global state directory.
        #[arg(long, hide = true)]
        execution_state_dir: Option<PathBuf>,

        /// Existing operator-delegated cgroup v2 subtree for isolated per-attempt measurement.
        #[arg(long)]
        usage_cgroup_root: Option<PathBuf>,

        /// SecretSpec metadata manifest
        #[arg(long, default_value = "secretspec.toml")]
        secret_manifest: PathBuf,

        /// Explicit SecretSpec profile
        #[arg(long, default_value = remote_service_secrets::REMOTE_SECRET_PRODUCTION_PROFILE)]
        secret_profile: String,

        /// Explicit bounded SecretSpec provider
        #[arg(long, default_value = remote_service_secrets::REMOTE_SYSTEMD_CREDENTIAL_PROVIDER)]
        secret_provider: String,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum RemoteLiveAction {
    /// Serve bounded live build facts over a local Unix socket
    Serve {
        /// Owner-only Unix socket path (not a store or evidence directory)
        #[arg(long)]
        socket: PathBuf,
    },
    /// Subscribe to the current matching set and later changes as NDJSON
    Subscribe {
        #[arg(long)]
        socket: PathBuf,
        /// Limit to these build owners; repeat for several owners
        #[arg(long = "owner")]
        owner_run_ids: Vec<String>,
        /// Limit to these goal or root identities; repeat for several roots
        #[arg(long = "job")]
        job_ids: Vec<String>,
        /// Limit to worker-presence, goal, reservation, or terminal-outcome
        #[arg(long = "kind")]
        kinds: Vec<String>,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum RemotePoolAction {
    /// Render the intended routes of a selected pool without credentials or side effects
    Plan {
        /// Evaluated Nickel remote-builders configuration
        #[arg(long, value_name = "PATH")]
        builder_config: PathBuf,
        /// Configured pool id to select
        #[arg(long)]
        builder_pool: String,
        /// Operator-local endpoint binding configuration
        #[arg(long, value_name = "PATH")]
        remote_binding_config: PathBuf,
    },
    /// Admit a selected pool against current bindings and caller-owned descriptors
    Check {
        /// Evaluated Nickel remote-builders configuration
        #[arg(long, value_name = "PATH")]
        builder_config: PathBuf,
        /// Configured pool id to select
        #[arg(long)]
        builder_pool: String,
        /// Operator-local endpoint binding configuration
        #[arg(long, value_name = "PATH")]
        remote_binding_config: PathBuf,
        /// Caller-owned bearer descriptor for exactly one endpoint
        #[arg(long = "builder-ticket-fd", value_name = "ENDPOINT=FD")]
        builder_ticket_fds: Vec<String>,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum RemoteFailureDebugAction {
    /// Validate and render one bounded redacted bundle summary without executing anything
    Inspect {
        /// Bundle digest, remote-failure-debug:<digest> reference, or explicit bundle directory
        bundle: String,
    },
    /// Validate and render a side-effect-free replay plan
    ReplayPlan {
        /// Bundle digest, remote-failure-debug:<digest> reference, or explicit bundle directory
        bundle: String,
    },
    /// Execute the stored request as a new fenced attempt through ordinary admission
    Replay {
        /// Bundle digest, remote-failure-debug:<digest> reference, or explicit bundle directory
        bundle: String,
        /// Remote builder endpoint id
        #[arg(long)]
        builder: String,
        /// Caller-owned non-terminal descriptor that provides one bearer credential
        #[arg(long)]
        ticket_fd: i32,
        /// Program to spawn for stdio dispatch; defaults to this Mantle binary
        #[arg(long)]
        builder_program: Option<PathBuf>,
        /// Argument passed to --builder-program; repeat for multiple arguments
        #[arg(long = "builder-arg")]
        builder_args: Vec<String>,
        /// Trusted remote builder signing key name; repeat for multiple keys
        #[arg(long = "trusted-builder-key")]
        trusted_builder_keys: Vec<String>,
        /// Replay build-time limit in seconds
        #[arg(long, default_value_t = remote_build::DEFAULT_TICKET_BUILD_TIME_SECS)]
        remote_build_time_secs: u64,
        /// SecretSpec metadata manifest for the local remote service
        #[arg(long, default_value = "secretspec.toml")]
        remote_secret_manifest: PathBuf,
        /// Explicit SecretSpec profile for the local remote service
        #[arg(long, default_value = remote_service_secrets::REMOTE_SECRET_PRODUCTION_PROFILE)]
        remote_secret_profile: String,
        /// Explicit bounded SecretSpec provider for the local remote service
        #[arg(long, default_value = remote_service_secrets::REMOTE_SYSTEMD_CREDENTIAL_PROVIDER)]
        remote_secret_provider: String,
    },
    /// Delete only expired unleased remote failure debug roots
    Gc {
        /// Retention decision time; defaults to the current Unix timestamp
        #[arg(long)]
        now_unix_s: Option<u64>,
    },
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteServeBinding {
    Metadata,
    StdioOnce,
}

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteServeExecutor {
    Fixture,
    LocalBuild,
}

#[derive(Subcommand, Debug, Clone)]
pub enum RemoteTicketAction {
    /// Create a redacted bearer ticket record
    Create {
        #[arg(long, default_value = "ticket")]
        display_name: String,

        #[arg(long, default_value_t = remote_build::DEFAULT_TICKET_TTL_SECS)]
        ttl_secs: u64,

        #[arg(long, default_value_t = remote_build::DEFAULT_TICKET_USES)]
        uses: u32,

        #[arg(long, default_value_t = remote_build::DEFAULT_TICKET_BUILD_TIME_SECS)]
        max_build_time_secs: u64,

        #[arg(long, default_value_t = remote_build::DEFAULT_TICKET_UPLOAD_BYTES)]
        max_upload_bytes: u64,

        #[arg(long)]
        bound_client_endpoint: Option<String>,

        /// Caller-owned file descriptor that receives the bearer credential once
        #[arg(long, conflicts_with = "interactive_operator_terminal_reveal")]
        ticket_fd: Option<i32>,

        /// Reveal the new bearer once through the controlling terminal
        #[arg(long, conflicts_with = "ticket_fd", required_unless_present = "ticket_fd")]
        interactive_operator_terminal_reveal: bool,

        /// SecretSpec metadata manifest
        #[arg(long, default_value = "secretspec.toml")]
        secret_manifest: PathBuf,

        /// Explicit SecretSpec profile
        #[arg(long, default_value = remote_service_secrets::REMOTE_SECRET_PRODUCTION_PROFILE)]
        secret_profile: String,

        /// Explicit bounded SecretSpec provider
        #[arg(long, default_value = remote_service_secrets::REMOTE_SYSTEMD_CREDENTIAL_PROVIDER)]
        secret_provider: String,
    },
    /// List verifier-only ticket records
    List,
    /// Inspect one verifier-only ticket record
    Inspect { id: String },
    /// Revoke one ticket
    Revoke { id: String },
    /// Invalidate every plaintext-era ticket and upgrade state to verifier-only schema
    MigrateLegacy {
        /// Confirm that all legacy ticket credentials become invalid
        #[arg(long)]
        invalidate_legacy_tickets: bool,
        /// Report the migration without changing state
        #[arg(long)]
        dry_run: bool,
    },
    /// Rotate service keys and invalidate tickets tied to older verifier key ids
    RotateKeys {
        /// SecretSpec metadata manifest
        #[arg(long, default_value = "secretspec.toml")]
        secret_manifest: PathBuf,
        /// Explicit SecretSpec rotation profile
        #[arg(long, default_value = remote_service_secrets::REMOTE_SECRET_ROTATION_PROFILE)]
        secret_profile: String,
        /// Explicit bounded SecretSpec provider
        #[arg(long)]
        secret_provider: String,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum ReceiptAction {
    /// Receipt bundle operations
    Bundle {
        #[command(subcommand)]
        action: ReceiptBundleAction,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum ReceiptBundleAction {
    /// Export a portable receipt bundle from explicit evidence records and local output state
    Export {
        /// Record specs as kind:identity:digest
        #[arg(long = "record")]
        records: Vec<String>,

        /// Logical store output path or store-path basename whose local evidence should be gathered
        #[arg(long = "output")]
        outputs: Vec<String>,

        /// Bundle output path
        #[arg(long)]
        to: std::path::PathBuf,

        /// Policy hash or policy identifier bound to the bundle
        #[arg(long, default_value = "policy-unspecified")]
        policy_hash: String,

        /// Require complete strong action-correctness evidence
        #[arg(long)]
        strong: bool,

        /// Trusted public key token name:base64 to snapshot into the bundle; repeat for multiple
        /// keys
        #[arg(long = "trusted-public-key")]
        trusted_public_keys: Vec<String>,
    },
    /// List receipt bundle metadata
    List {
        /// Bundle input path
        #[arg(long)]
        from: std::path::PathBuf,
    },
    /// Verify receipt bundle structure, trust snapshot, completeness, and optional local output
    /// facts
    Verify {
        /// Bundle input path
        #[arg(long)]
        from: std::path::PathBuf,

        /// Logical store output path or store-path basename to match against local PathInfo
        #[arg(long = "output")]
        outputs: Vec<String>,

        /// Expected policy hash or policy identifier for output verification
        #[arg(long)]
        policy_hash: Option<String>,

        /// Store archive whose listed output facts should be used instead of local PathInfo
        #[arg(long)]
        archive: Option<std::path::PathBuf>,

        /// Verification timestamp for replayed trust-window checks (defaults to current time)
        #[arg(long)]
        valid_at_unix_s: Option<u64>,

        /// Expected revocation-list reference for replayed trust checks
        #[arg(long)]
        revocation_ref: Option<String>,

        /// Revoked public key digest; repeat for multiple revoked keys
        #[arg(long = "revoked-public-key-digest")]
        revoked_public_key_digests: Vec<String>,

        /// Trusted public key token name:base64 for signature verification; repeat for multiple
        /// keys
        #[arg(long = "trusted-public-key")]
        trusted_public_keys: Vec<String>,
    },
    /// Import a verified receipt bundle into Mantle evidence state
    Import {
        /// Bundle input path
        #[arg(long)]
        from: std::path::PathBuf,

        /// Logical store output path or store-path basename to verify before import
        #[arg(long = "output")]
        outputs: Vec<String>,

        /// Expected policy hash or policy identifier for verified import
        #[arg(long)]
        policy_hash: Option<String>,

        /// Store archive whose listed output facts should be used instead of local PathInfo
        #[arg(long)]
        archive: Option<std::path::PathBuf>,

        /// Verification timestamp for replayed trust-window checks (defaults to current time)
        #[arg(long)]
        valid_at_unix_s: Option<u64>,

        /// Expected revocation-list reference for replayed trust checks
        #[arg(long)]
        revocation_ref: Option<String>,

        /// Revoked public key digest; repeat for multiple revoked keys
        #[arg(long = "revoked-public-key-digest")]
        revoked_public_key_digests: Vec<String>,

        /// Trusted public key token name:base64 for signature verification; repeat for multiple
        /// keys
        #[arg(long = "trusted-public-key")]
        trusted_public_keys: Vec<String>,
    },
}

fn parse_verify_elf_arch(raw: &str) -> Result<crunch_store::Elf64TargetArch, String> {
    crunch_store::Elf64TargetArch::parse(raw).map_err(|error| error.to_string())
}

#[derive(Subcommand, Debug, Clone)]
pub enum StoreAction {
    /// List all known store paths
    List,
    /// Show detailed PathInfo for one or more store paths
    Info {
        /// Emit batched JSON envelope (`mantle-store-info-batch-v1`) for one or more paths
        #[arg(long)]
        batch: bool,
        /// Emit compact closure membership (`mantle-store-info-members-v1`) via fast in-memory
        /// graph traversal
        #[arg(long)]
        closure_members_only: bool,
        /// One or more store paths (full or fragment to match)
        #[arg(required = true, num_args = 1..)]
        paths: Vec<String>,
    },
    /// List retained GC roots with provenance
    Roots {
        /// Persist protected versioned records for legacy path-only roots
        #[arg(long)]
        migrate: bool,
    },
    /// Report bounded retained, reclaimable, shared, and unknown store usage
    Usage,
    /// Pin a logical store path as a retained GC root
    Pin {
        /// Logical store path to retain
        path: String,
        /// Local operator owner label (not an authenticated credential)
        #[arg(long, default_value = "operator")]
        owner: String,
        /// Why this owner retains the path
        #[arg(long, default_value = "explicit-pin-registered")]
        reason: String,
    },
    /// Remove a retained GC root
    Unpin {
        /// Logical store path to remove
        path: String,
        /// Local operator owner label whose interest may be removed
        #[arg(long, default_value = "operator")]
        owner: String,
        /// Exact reason when one owner retains the path for multiple reasons
        #[arg(long)]
        reason: Option<String>,
    },
    /// Plan garbage collection, or execute one accepted unchanged plan
    Gc {
        /// Execute the accepted plan instead of creating a non-mutating plan
        #[arg(long, requires = "plan_id")]
        execute: bool,

        /// Exact BLAKE3 plan identity returned by a prior planning command
        #[arg(long, value_name = "BLAKE3_PLAN_ID", requires = "execute")]
        plan_id: Option<String>,

        /// Compatibility spelling for the now-default non-mutating plan
        #[arg(long = "dry-run", hide = true, conflicts_with = "execute")]
        legacy_dry_run: bool,
    },
    /// Verify NAR hash and trusted signatures of stored paths
    Verify {
        /// Optional: verify a specific path (default: all)
        path: Option<String>,

        /// Path to a Nix-format ed25519 signing keypair file
        #[arg(long)]
        signing_key: Option<std::path::PathBuf>,

        /// Trusted public keys for signature verification (name:base64)
        #[arg(long, value_delimiter = ',')]
        trusted_public_keys: Vec<String>,

        /// Accept unsigned/unverified PathInfo
        #[arg(long)]
        trust_unsigned: bool,
    },
    /// Sign PathInfo entries with an ed25519 key
    Sign {
        /// Store path to sign (omit for --all)
        path: Option<String>,

        /// Sign all unsigned PathInfo entries
        #[arg(long)]
        all: bool,

        /// Path to a Nix-format ed25519 signing keypair file
        #[arg(long)]
        signing_key: Option<std::path::PathBuf>,
    },
    /// Repair stale signed final-NAR metadata for one exact local path
    RepairFinalNar {
        /// Exact full logical store path to inspect or repair
        path: String,

        /// Persist freshly measured facts and replace stale signatures
        #[arg(long)]
        execute: bool,

        /// Path to a Nix-format ed25519 signing keypair file (execute mode only)
        #[arg(long)]
        signing_key: Option<std::path::PathBuf>,
    },
    /// Push store paths to a local binary cache directory, HTTP(S) cache, or S3/R2 bucket
    Push {
        /// Target binary cache directory or URL (`http://`, `https://`, `s3://bucket[/prefix]?endpoint=...`)
        #[arg(long)]
        to: String,

        /// Push all signed paths
        #[arg(long)]
        all: bool,

        /// Include unsigned PathInfo entries
        #[arg(long)]
        trust_unsigned: bool,

        /// NAR transport compression (`none`, `zstd`, or `xz`)
        #[arg(long, default_value = "none")]
        compression: String,

        /// Optional Bearer token for authenticated HTTP(S) binary caches
        #[arg(long)]
        bearer_token: Option<String>,

        /// Optional path to a Nix-format ed25519 signing keypair file to sign narinfos before
        /// upload
        #[arg(long)]
        signing_key: Option<std::path::PathBuf>,

        /// Emit `<hash>.ls` Nix NAR directory listing JSON alongside `.narinfo`
        #[arg(long)]
        emit_listings: bool,

        /// Re-upload even if `<hash>.narinfo` already exists at destination
        #[arg(long)]
        force: bool,

        /// Store paths to push (full or fragment)
        paths: Vec<String>,
    },
    /// Pull (import) store paths from one or more binary cache directories, HTTP(S) caches, or
    /// S3/R2 buckets
    Pull {
        /// Source binary cache directory or URL (`http://`, `https://`, `s3://`, `file://`); repeatable for priority-ordered multi-substituter cascades
        #[arg(long, required = true)]
        from: Vec<String>,

        /// Import all paths from the cache directory
        #[arg(long)]
        all: bool,

        /// Recursively import one or more complete signed runtime closures (supports cross-cache
        /// resolution across multiple `--from` caches)
        #[arg(long, conflicts_with = "all")]
        closure: bool,

        /// Accept unsigned/unverified narinfos
        #[arg(long)]
        trust_unsigned: bool,

        /// Trusted public keys for signature verification (name:base64)
        #[arg(long, value_delimiter = ',')]
        trusted_public_keys: Vec<String>,

        /// Optional `.netrc` file for authenticated HTTP(S) binary caches
        #[arg(long)]
        netrc: Option<PathBuf>,

        /// Optional per-host/URL Bearer token (`HOST=TOKEN` or `URL=TOKEN`); repeatable
        #[arg(long = "bearer-token")]
        bearer_token: Vec<String>,

        /// Use selected root paths from a complete foreign realization receipt
        #[arg(long = "foreign-realization-receipt", requires = "closure", conflicts_with_all = ["all", "paths"])]
        foreign_realization_receipt: Option<PathBuf>,

        /// Store paths to import (full or fragment)
        paths: Vec<String>,
    },
    /// Serve a Harmonia-compatible Nix HTTP binary cache directly from Mantle's store
    ServeNixCache {
        /// Socket address to bind (e.g. `127.0.0.1:5000` or `0.0.0.0:5000`)
        #[arg(long, default_value = "127.0.0.1:5000")]
        bind: std::net::SocketAddr,

        /// Cache priority advertised in `/nix-cache-info` (lower = higher priority)
        #[arg(long, default_value_t = 30)]
        priority: u32,

        /// NAR transport compression (`zstd` or `none`)
        #[arg(long, default_value = "zstd")]
        compression: String,

        /// Optional Nix-format ed25519 signing keypair file for live `.narinfo` signing
        #[arg(long)]
        signing_key: Option<PathBuf>,

        /// Enable authenticated `PUT` upload endpoints (`/nar/...`, `/<hash>.narinfo`,
        /// `/realisations/<id>.doi`)
        #[arg(long)]
        allow_upload: bool,

        /// Required Bearer token for `PUT` upload endpoints when `--allow-upload` is enabled
        #[arg(long)]
        upload_bearer_token: Option<String>,

        /// Optional directory containing build logs served at `GET /log/<hash>`
        #[arg(long)]
        log_dir: Option<PathBuf>,

        /// Optional directory for CA realisations served/stored at `/realisations/<id>.doi`
        #[arg(long)]
        realisations_dir: Option<PathBuf>,
    },
    /// Serve a `nix.remote.NixRemote` gRPC store endpoint for `iets --builder grpc://...`
    ServeGrpc {
        /// Socket address to bind (e.g. `127.0.0.1:50051` or `0.0.0.0:50051`)
        #[arg(long, default_value = "127.0.0.1:50051")]
        bind: std::net::SocketAddr,

        /// Optional local host store directory (e.g. `/nix/store`) for read-through fallback
        #[arg(long)]
        host_store: Option<PathBuf>,

        /// Binary cache substituter URLs (repeatable)
        #[arg(long = "substituter")]
        substituters: Vec<String>,

        /// Trusted Ed25519 public keys (`<name>:<base64>`) for substituter verification
        /// (repeatable)
        #[arg(long = "trusted-public-key")]
        trusted_public_keys: Vec<String>,

        /// Advertise this store as trusted in `StoreInfo`
        #[arg(long)]
        trusted: bool,

        /// Optional directory containing derivation build logs
        #[arg(long)]
        build_logs_dir: Option<PathBuf>,

        /// Print socket-activated `systemd --user` unit files (`mantle-grpc-store.socket` +
        /// `.service`) and exit
        #[arg(long)]
        emit_systemd_user: bool,

        /// Minimum number of independent builders that must agree bit-for-bit before admission
        #[arg(long, default_value_t = 1)]
        quorum_threshold: usize,

        /// Remote `NixRemote` gRPC peer endpoints for quorum / P2P offload (repeatable)
        #[arg(long = "quorum-peer")]
        quorum_peers: Vec<String>,

        /// Peer offload policy (`local-only`, `auto`, `always`)
        #[arg(long, value_enum, default_value_t = MeshOffloadModeArg::LocalOnly)]
        offload_mode: MeshOffloadModeArg,

        /// Per-peer gRPC RPC timeout in seconds (`0` disables timeout)
        #[arg(long, default_value_t = 120)]
        peer_timeout_secs: u64,
    },
    /// Serve the authentic Nix worker-protocol (`nix-daemon`) Unix-domain socket backed by Mantle
    ServeNixDaemon {
        /// Unix-domain socket path to bind (default: `$XDG_RUNTIME_DIR/mantle-nix-daemon.sock`)
        #[arg(long)]
        socket: Option<PathBuf>,

        /// Optional local host store directory (e.g. `/nix/store`) for read-through fallback
        #[arg(long)]
        host_store: Option<PathBuf>,

        /// Binary cache substituter URLs (repeatable)
        #[arg(long = "substituter")]
        substituters: Vec<String>,

        /// Trusted Ed25519 public keys (`<name>:<base64>`) for substituter verification
        /// (repeatable)
        #[arg(long = "trusted-public-key")]
        trusted_public_keys: Vec<String>,

        /// Advertise connecting clients as trusted (`1`) rather than untrusted (`2`)
        #[arg(long)]
        trusted: bool,

        /// Optional directory containing derivation build logs
        #[arg(long)]
        build_logs_dir: Option<PathBuf>,

        /// Minimum number of independent builders that must agree bit-for-bit before admission
        #[arg(long, default_value_t = 1)]
        quorum_threshold: usize,

        /// Remote `NixRemote` gRPC peer endpoints for quorum / P2P offload (repeatable)
        #[arg(long = "quorum-peer")]
        quorum_peers: Vec<String>,

        /// Peer offload policy (`local-only`, `auto`, `always`)
        #[arg(long, value_enum, default_value_t = MeshOffloadModeArg::LocalOnly)]
        offload_mode: MeshOffloadModeArg,

        /// Per-peer gRPC RPC timeout in seconds (`0` disables timeout)
        #[arg(long, default_value_t = 120)]
        peer_timeout_secs: u64,
    },
    /// Hydrate transitive closure metadata (`.narinfo` + `.ls` only, zero `.nar` downloads) for
    /// lazy store mounting
    LazyHydrate {
        /// Binary cache substituter URLs (repeatable; defaults to `https://cache.nixos.org`)
        #[arg(long = "substituter")]
        substituters: Vec<String>,

        /// Trusted Ed25519 public keys (`<name>:<base64>`) for `.narinfo` signature verification
        /// (repeatable)
        #[arg(long = "trusted-public-key")]
        trusted_public_keys: Vec<String>,

        /// Render a lazy-mount plan targeting this mountpoint directory
        #[arg(long)]
        mount_plan: Option<PathBuf>,

        /// Root store paths (`<store-dir>/<hash>-<name>` or `<hash>-<name>`) to hydrate
        #[arg(required = true)]
        store_paths: Vec<String>,
    },
    /// Mount a live read-only FUSE 3 lazy `/nix/store` filesystem (metadata-only hydration,
    /// on-demand NAR materialization)
    LazyMount {
        /// Mountpoint directory for the live lazy FUSE store
        #[arg(long)]
        mountpoint: PathBuf,

        /// Binary cache substituter URLs (repeatable; defaults to `https://cache.nixos.org`)
        #[arg(long = "substituter")]
        substituters: Vec<String>,

        /// Trusted Ed25519 public keys (`<name>:<base64>`) for `.narinfo` signature verification
        /// (repeatable)
        #[arg(long = "trusted-public-key")]
        trusted_public_keys: Vec<String>,

        /// Number of FUSE worker threads servicing `/dev/fuse`
        #[arg(long, default_value_t = 4)]
        threads: usize,

        /// Start background NAR prefetching after mounting
        #[arg(long)]
        prefetch_background: bool,

        /// Root store paths (`<store-dir>/<hash>-<name>` or `<hash>-<name>`) to hydrate and expose
        #[arg(required = true)]
        store_paths: Vec<String>,
    },
    /// Mount a read-only `omnibin` FUSE 3 `$PATH` directory exposing all indexed nixpkgs binaries
    /// with zero disk usage until executed
    OmnibinMount {
        /// Mountpoint directory for the virtual `bin/` FUSE 3 directory
        #[arg(long)]
        mountpoint: PathBuf,

        /// Path to the `nix-index` JSON database (defaults to the system index path)
        #[arg(long)]
        index: Option<PathBuf>,

        /// Path to the `mantle` executable invoked for unmaterialized binaries (defaults to current
        /// executable)
        #[arg(long = "mantle-bin")]
        mantle_bin: Option<PathBuf>,

        /// Store prefix for local materialized executables (defaults to `/nix/store`)
        #[arg(long = "store-prefix", default_value = "/nix/store")]
        store_prefix: String,

        /// Number of FUSE worker threads servicing `/dev/fuse`
        #[arg(long, default_value_t = 4)]
        threads: usize,
    },
    /// Compute the canonical BLAKE3 sandbox-as-input profile digest (`mantle.sandbox-profile.v1`)
    /// for this host/process
    SandboxHash {
        /// Sandbox isolation mode label recorded in the digest
        #[arg(long = "sandbox-mode", default_value = "namespace")]
        sandbox_mode: String,

        /// Sandbox network policy label recorded in the digest
        #[arg(long = "network-mode", default_value = "none")]
        network_mode: String,

        /// Host paths mounted into the sandbox (repeatable)
        #[arg(long = "mount")]
        mounted_host_paths: Vec<PathBuf>,
    },
    /// Inspect an ELF64 binary for Shrinkwrap `DT_NEEDED` resolution and optional `storeld` symbol
    /// offset indexing
    ElfShrinkwrap {
        /// Path to the ELF64 binary to inspect
        elf_path: PathBuf,

        /// Immutable store prefix used to resolve `DT_NEEDED` libraries
        #[arg(long = "store-prefix", default_value = "/nix/store")]
        store_prefix: String,

        /// Also compute the pre-resolved `storeld` symbol offset table across immutable `DT_NEEDED`
        /// libraries
        #[arg(long)]
        storeld: bool,
    },
    /// Stamp a `.note.mantle.provenance` section into an ELF64 binary in O(1) constant memory
    ElfStampProvenance {
        /// Path to the ELF64 binary to stamp in place
        elf_path: PathBuf,

        /// Inline UTF-8 provenance payload (mutually exclusive with `--payload-file`)
        #[arg(long, conflicts_with = "payload_file")]
        payload: Option<String>,

        /// Path to a file whose raw bytes will be stamped as provenance (mutually exclusive with
        /// `--payload`)
        #[arg(long = "payload-file", conflicts_with = "payload")]
        payload_file: Option<PathBuf>,
    },
    /// Read the `.note.mantle.provenance` section from an ELF64 binary in O(1) constant memory
    ElfReadProvenance {
        /// Path to the ELF64 binary to inspect
        elf_path: PathBuf,
    },
    /// Ingest a local file or directory into Mantle's local store in pure Rust (zero `nix` binary)
    AddPath {
        /// Nix store path name (defaults to the UTF-8 basename of PATH)
        #[arg(long)]
        name: Option<String>,

        /// Atomically materialize the ingested path into `--store` (fails closed if not writable)
        #[arg(long)]
        export: bool,

        /// Verify every staged executable binary is a pure-static ELF64 binary (rejecting
        /// `PT_INTERP`, `DT_NEEDED`, `DT_RPATH`, and `DT_RUNPATH`) before mutating the store
        #[arg(long = "assert-static-elf64")]
        assert_static_elf64: bool,

        /// Verify every ELF file in the staged path is little-endian ELF64 matching the target
        /// architecture (`x86_64` or `aarch64`), rejecting `ELFCLASS32` and wrong-ISA binaries
        /// fail-closed before store admission
        #[arg(long = "verify-elf-arch", value_name = "ARCH", value_parser = parse_verify_elf_arch)]
        verify_elf_arch: Option<crunch_store::Elf64TargetArch>,

        /// Stamp `.note.mantle.provenance` into staged ELF64 binaries using Mantle's O(1)
        /// constant-memory engine inside a temporary staging copy (never mutating source files)
        #[arg(long = "stamp-provenance")]
        stamp_provenance: bool,

        /// Local file or directory to ingest
        path: PathBuf,
    },
    /// Adopt one or more materialized `<store-prefix>/<hash>-<name>` paths from disk into Mantle's
    /// local store
    Adopt {
        /// One or more materialized store paths strictly under `<store-prefix>`
        #[arg(required = true, num_args = 1..)]
        paths: Vec<String>,
    },
    /// Immutably relocate an existing `/nix/store/<32>-<name>` (or un-relocated store entry) into a
    /// brand-new read-only `<dest-store>/<new-hash>-<name>` entry without mutating the source
    #[command(name = "relocate", visible_alias = "relocate-closure")]
    Relocate {
        /// Existing source store path (e.g. `/nix/store/<32>-<name>` or
        /// `/mantle/store/<32>-<name>`)
        source_path: PathBuf,

        /// Destination store root (default `/mantle/store`; never `/nix/store`)
        #[arg(long = "dest-store", default_value = "/mantle/store")]
        dest_store: PathBuf,

        /// Optional hardware attestation root kind (`tpm2`, `apple_m1n1`, `software_ephemeral`) to
        /// stamp executable ELF64 binaries with `.note.mantle.provenance` + `MANTLEPROV01`
        #[arg(long = "stamp-hw-kind", value_parser = ["tpm2", "apple_m1n1", "software_ephemeral"])]
        stamp_hw_kind: Option<String>,

        /// Optional 64-hex BLAKE3 hardware attestation digest (defaults to BLAKE3 of final path)
        #[arg(long = "hw-digest")]
        hw_digest: Option<String>,

        /// Optional Ed25519 signing key file (32 raw bytes or 64 hex chars) for `--stamp-hw-kind`
        #[arg(long = "signing-key-file")]
        signing_key_file: Option<PathBuf>,

        /// Preserve the source `<32>-<name>` basename ONLY when destination does not yet exist
        #[arg(long = "preserve-basename")]
        preserve_basename: bool,

        /// Automatically adopt the relocated store entry into Mantle's local `pathinfo.redb` state
        /// directory (also enabled automatically whenever `--state-dir` is passed)
        #[arg(long)]
        adopt: bool,
    },
    /// Discover, immutably relocate in parallel, RUNPATH-verify, optionally TPM2-stamp &
    /// BPF-LSM-allowlist, and adopt a complete transitive store closure into `--dest-store`
    #[command(name = "graduate-closure")]
    GraduateClosure {
        /// One or more concrete root store paths (e.g. `/nix/store/<32>-<name>` or
        /// `/mantle/store/<32>-<name>`)
        #[arg(required = true, num_args = 1..)]
        root_paths: Vec<PathBuf>,

        /// Destination store root (default `/mantle/store`; never `/nix/store`)
        #[arg(long = "dest-store", default_value = "/mantle/store")]
        dest_store: PathBuf,

        /// Optional additional source store directory searched for transitive dependencies
        /// (repeatable; parent directories of root paths are searched automatically)
        #[arg(long = "source-store")]
        source_stores: Vec<PathBuf>,

        /// Optional hardware attestation root kind (`tpm2`, `apple_m1n1`, `software_ephemeral`) to
        /// stamp executable ELF64 binaries with `.note.mantle.provenance` + `MANTLEPROV01`
        #[arg(long = "stamp-hw-kind", value_parser = ["tpm2", "apple_m1n1", "software_ephemeral"])]
        stamp_hw_kind: Option<String>,

        /// Optional 64-hex BLAKE3 hardware attestation digest (defaults to BLAKE3 of final path)
        #[arg(long = "hw-digest")]
        hw_digest: Option<String>,

        /// Optional Ed25519 signing key file (32 raw bytes or 64 hex chars) for `--stamp-hw-kind`
        #[arg(long = "signing-key-file")]
        signing_key_file: Option<PathBuf>,

        /// Atomically write sorted unique lowercase 64-hex `MANTLEPROV01` digests (`0644`) for
        /// BPF-LSM allowlisting (enforces the 16,384 map ceiling fail-closed)
        #[arg(long = "allowlist-out")]
        allowlist_out: Option<PathBuf>,

        /// Bounded worker thread count for parallel relocation (`1..=64`)
        #[arg(short = 'j', long = "jobs")]
        jobs: Option<usize>,

        /// Maximum transitive closure entries permitted (`1..=65536`)
        #[arg(long = "max-entries", default_value_t = crate::closure_graduate::DEFAULT_MAX_CLOSURE_ENTRIES)]
        max_entries: usize,

        /// Maximum unique `MANTLEPROV01` digests permitted in the BPF-LSM allowlist (`1..=16384`)
        #[arg(long = "max-allowlist-digests", default_value_t = crate::closure_graduate::MAX_BPF_LSM_ALLOWLIST_DIGESTS)]
        max_allowlist_digests: usize,

        /// Automatically adopt all newly graduated entries into Mantle's local `pathinfo.redb`
        /// state directory (also enabled automatically whenever `--state-dir` is passed)
        #[arg(long)]
        adopt: bool,
    },
    /// Verify a Mantle CA-store Fleet Security TCB directory (`fleet-tcb-pins.json` + all 4 fat
    /// `.npkg` v3 bundles) fail-closed
    VerifyTcb {
        /// Path to Mantle CA-store Fleet Security TCB directory containing `fleet-tcb-pins.json`
        #[arg(long = "ca-dir")]
        ca_dir: PathBuf,

        /// Optional out-of-band 64-char lowercase hex BLAKE3 digest pinning `fleet-tcb-pins.json`
        #[arg(long = "expected-manifest-blake3")]
        expected_manifest_blake3: Option<String>,

        /// Atomically emit a canonical `onixos.rising-tide-evidence.v1` JSON receipt on
        /// verification pass
        #[arg(long = "emit-rising-tide-receipt")]
        emit_rising_tide_receipt: Option<PathBuf>,

        /// Optional `provenance_class` value recorded in the emitted Rising-Tide receipt (defaults
        /// to `fresh_physical_host`)
        #[arg(long = "provenance-class")]
        provenance_class: Option<String>,

        /// Optional `host` value recorded in the emitted Rising-Tide receipt (defaults to the
        /// local hostname)
        #[arg(long = "host")]
        host: Option<String>,

        /// Optional `repo_rev` value recorded in the emitted Rising-Tide receipt (defaults to the
        /// embedded Mantle build revision or package version)
        #[arg(long = "repo-rev")]
        repo_rev: Option<String>,
    },
    /// Verify a zero-Nix ChaosControl Mantle guest-image manifest
    /// (`chaoscontrol.mantle-guest-image.v1`), live-hash every pinned guest artifact on disk, and
    /// verify any referenced Fleet TCB CA dir fail-closed
    VerifyGuestImage {
        /// Path to the `chaoscontrol.mantle-guest-image.v1` JSON manifest
        #[arg(long = "manifest")]
        manifest: PathBuf,

        /// Optional physical store root directory used to resolve `/nix/store/...` and
        /// `/mantle/store/...` manifest paths during local or mock verification
        #[arg(long = "store-root")]
        store_root: Option<PathBuf>,

        /// Atomically emit a canonical `onixos.rising-tide-evidence.v1` JSON receipt on
        /// verification pass
        #[arg(long = "emit-rising-tide-receipt")]
        emit_rising_tide_receipt: Option<PathBuf>,

        /// Optional `provenance_class` value recorded in the emitted Rising-Tide receipt (defaults
        /// to `fresh_physical_host`)
        #[arg(long = "provenance-class")]
        provenance_class: Option<String>,

        /// Optional `host` value recorded in the emitted Rising-Tide receipt (defaults to the
        /// local hostname)
        #[arg(long = "host")]
        host: Option<String>,

        /// Optional `repo_rev` value recorded in the emitted Rising-Tide receipt (defaults to the
        /// embedded Mantle build revision or package version)
        #[arg(long = "repo-rev")]
        repo_rev: Option<String>,
    },
    /// Export user-store paths (and their user-store closure) as a flat Nix binary cache directory
    PublishUserStore {
        /// Target directory for `nix-cache-info`, `.narinfo`, `nar/*.nar.zst`, and `.ls`
        #[arg(long)]
        cache_dir: PathBuf,

        /// Optional Nix-format Ed25519 signing key file (`<name>:<base64>`)
        #[arg(long)]
        signing_key: Option<PathBuf>,

        /// Logical store paths (`<store-prefix>/<hash>-<name>`) to publish
        #[arg(required = true)]
        paths: Vec<String>,
    },
    /// Export, import, or list a Mantle-native single-file store archive
    Archive {
        #[command(subcommand)]
        action: StoreArchiveAction,
    },
    /// Plan or realize an experimental frontend-neutral castore composition root
    Composition {
        #[command(subcommand)]
        action: StoreCompositionAction,
    },
    /// Plan, apply, verify, serve, pull, or sync FastCDC chunk-level delta transfers (TCP or
    /// Ed25519 QUIC)
    Delta {
        #[command(subcommand)]
        action: StoreDeltaAction,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum StoreCompositionAction {
    /// Validate a bounded generic projection and report canonical identities
    Plan {
        /// JSON composition request
        #[arg(long)]
        from: PathBuf,
    },
    /// Realize a validated composition from complete local castore roots
    Realize {
        /// JSON composition request
        #[arg(long)]
        from: PathBuf,
        /// Atomic realization receipt output
        #[arg(long)]
        receipt_out: PathBuf,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum SourceAction {
    /// Source bundle operations
    Bundle {
        #[command(subcommand)]
        action: SourceBundleAction,
    },
}

// Keep Clap's owned source-bundle DTO unboxed; boxing the largest variant adds
// an allocation to every parsed command without changing its admitted fields.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand, Debug, Clone)]
pub enum SourceBundleAction {
    /// Plan source records without mutating source state
    Plan {
        /// Source specs as kind:identity:path
        #[arg(long = "source")]
        sources: Vec<String>,

        /// Evaluate a .ncl build root and derive source records from fixed fetcher and store-path
        /// inputs
        #[arg(long = "build-root")]
        build_roots: Vec<std::path::PathBuf>,

        /// Additional Nickel import paths for --build-root evaluation
        #[arg(long = "import-path", short = 'I')]
        import_paths: Vec<std::path::PathBuf>,
    },
    /// Export a source bundle JSON file
    Export {
        /// Source specs as kind:identity:path
        #[arg(long = "source")]
        sources: Vec<String>,

        /// Evaluate a .ncl build root and derive source records from fixed fetcher and store-path
        /// inputs
        #[arg(long = "build-root")]
        build_roots: Vec<std::path::PathBuf>,

        /// Additional Nickel import paths for --build-root evaluation
        #[arg(long = "import-path", short = 'I')]
        import_paths: Vec<std::path::PathBuf>,

        /// Reuse a local archive for an exact pinned HTTPS fetch URL, as URL=ABSOLUTE_FILE
        #[arg(
            long = "cached-fetch",
            value_name = "URL=ABSOLUTE_FILE",
            conflicts_with = "fetch_missing"
        )]
        cached_fetches: Vec<String>,

        /// Bundle output path
        #[arg(long)]
        to: std::path::PathBuf,

        /// Explicitly fetch and fixed-output-validate non-local declared sources missing from
        /// imported state
        #[arg(long)]
        fetch_missing: bool,
    },
    /// Build a named bootstrap source-bundle profile from local inputs
    BootstrapProfile {
        /// Profile mode: legacy-seed, source-root, self-build-proof, fresh-clone-inputs,
        /// fresh-clone-fixed-point, fresh-clone-lock-vendor-inputs,
        /// fresh-clone-lock-vendor-fixed-point, or source-built-fixed-point
        #[arg(long, default_value = "legacy-seed")]
        mode: String,

        /// Provider archive payload path
        #[arg(long = "provider-archive")]
        provider_archive: std::path::PathBuf,

        /// Provider manifest JSON path
        #[arg(long = "provider-manifest")]
        provider_manifest: std::path::PathBuf,

        /// Bootstrap source archive/root payload; repeat for multiple inputs
        #[arg(long = "bootstrap-source")]
        bootstrap_sources: Vec<std::path::PathBuf>,

        /// Exact authenticated StageX source-bundle manifest for source-built fixed-point mode
        #[arg(long = "stagex-source-bundle")]
        stagex_source_bundle: Option<std::path::PathBuf>,

        /// Mantle source tree for self-build and lock-vendor source profiles
        #[arg(long = "mantle-source")]
        mantle_source: Option<std::path::PathBuf>,

        /// Vendored Cargo input directory for self-build proof mode
        #[arg(long = "vendor-deps")]
        vendor_deps: Option<std::path::PathBuf>,

        /// Realized lock-vendor producer executable for the separately acquired vendor tree
        #[arg(long = "lock-vendor-producer")]
        lock_vendor_producer: Option<std::path::PathBuf>,

        /// Canonical selected lock-vendor hash table (not the mutable full table)
        #[arg(long = "lock-vendor-selected-table")]
        lock_vendor_selected_table: Option<std::path::PathBuf>,

        /// Producer output store path; verify its signature and bytes independently
        #[arg(long = "lock-vendor-output")]
        lock_vendor_output: Option<std::path::PathBuf>,

        /// Admitted native dynamic-plan producer derivation path from the build report
        #[arg(long = "lock-vendor-parent-drv-path")]
        lock_vendor_parent_drv_path: Option<String>,

        /// Accepted native dynamic-plan canonical BLAKE3 digest from the build report
        #[arg(long = "lock-vendor-plan-digest")]
        lock_vendor_plan_digest: Option<String>,
        /// Previously verified vendor tree omitted from the new source archive
        #[arg(long = "excluded-vendor-deps")]
        excluded_vendor_deps: Option<std::path::PathBuf>,

        /// Toolchain/source-root record for source-root or proof modes
        #[arg(long = "toolchain-source-root")]
        toolchain_source_root: Option<std::path::PathBuf>,

        /// Proof input payload; repeat for multiple proof inputs
        #[arg(long = "proof-input")]
        proof_inputs: Vec<std::path::PathBuf>,

        /// Materialized source bundle whose records are merged into the profile; repeat for
        /// multiple bundles
        #[arg(long = "include-bundle")]
        include_bundles: Vec<std::path::PathBuf>,

        /// Bundle output path. If omitted, print the profile plan report.
        #[arg(long)]
        to: Option<std::path::PathBuf>,

        /// Compare the generated profile with imported/pinned source state
        #[arg(long)]
        preflight: bool,
    },
    /// Replace only the Mantle source record in a verified source-built profile
    RefreshMantleSource {
        /// Existing source-built fixed-point profile
        #[arg(long)]
        from: std::path::PathBuf,

        /// Mantle source tree to bind into the refreshed profile
        #[arg(long = "mantle-source")]
        mantle_source: std::path::PathBuf,

        /// Materialized fetch-source bundle to add; repeat for multiple bundles
        #[arg(long = "include-bundle")]
        include_bundles: Vec<std::path::PathBuf>,

        /// New profile output path, which must not exist
        #[arg(long)]
        to: std::path::PathBuf,
    },
    /// Replace only the vendored Cargo input record in a verified source-built profile
    RefreshVendorInputs {
        /// Existing source-built fixed-point profile
        #[arg(long)]
        from: std::path::PathBuf,

        /// Vendored Cargo input tree to bind into the refreshed profile
        #[arg(long = "vendor-inputs")]
        vendor_inputs: std::path::PathBuf,

        /// Materialized fetch-source bundle to add; repeat for multiple bundles
        #[arg(long = "include-bundle")]
        include_bundles: Vec<std::path::PathBuf>,

        /// New profile output path, which must not exist
        #[arg(long)]
        to: std::path::PathBuf,
    },
    /// List a source bundle without mutating state
    List {
        /// Bundle input path
        #[arg(long)]
        from: std::path::PathBuf,
    },
    /// Import a source bundle into Mantle source state
    Import {
        /// Bundle input path
        #[arg(long)]
        from: std::path::PathBuf,

        /// Pin imported records for planned use
        #[arg(long)]
        pin: bool,
    },
    /// Attest a pre-existing physical output using its signed PathInfo and actual NAR before
    /// pinning source state
    ImportStorePath {
        /// Exact logical store path selected as a build input
        #[arg(long)]
        logical: String,

        /// Corresponding direct physical output at --store/<logical basename>
        #[arg(long)]
        physical: std::path::PathBuf,

        /// Explicit keys trusted to sign this path's PathInfo and references
        #[arg(long = "trusted-public-keys", value_delimiter = ',', required = true)]
        trusted_public_keys: Vec<String>,

        /// Pin the signed source state for strict offline builds
        #[arg(long)]
        pin: bool,
    },
    /// Hydrate a fresh checkout's explicit self-build inputs from a verified bundle
    HydrateSelfBuild {
        /// Bundle input path
        #[arg(long)]
        from: std::path::PathBuf,

        /// Expected manifest BLAKE3 obtained independently of the bundle
        #[arg(long)]
        expected_manifest_blake3: String,

        /// Fresh checkout whose absent vendor-deps directory will be published
        #[arg(long)]
        checkout: std::path::PathBuf,

        /// Separately realized producer output; required for lock-vendor profiles
        #[arg(long = "lock-vendor-output")]
        lock_vendor_output: Option<std::path::PathBuf>,

        /// Admitted producer derivation path bound to the verified bundle receipt
        #[arg(long = "lock-vendor-parent-drv-path")]
        lock_vendor_parent_drv_path: Option<String>,

        /// Accepted plan digest bound to the verified bundle receipt
        #[arg(long = "lock-vendor-plan-digest")]
        lock_vendor_plan_digest: Option<String>,
    },
    /// Verify a bundle and optionally imported source state
    Verify {
        /// Bundle input path
        #[arg(long)]
        from: std::path::PathBuf,

        /// Require matching imported source state
        #[arg(long)]
        imported: bool,
    },
    /// Compare build-root source requirements with imported source state before building
    Preflight {
        /// Evaluate a .ncl build root and derive source records from fixed fetcher and store-path
        /// inputs
        #[arg(long = "build-root")]
        build_roots: Vec<std::path::PathBuf>,

        /// Additional Nickel import paths for --build-root evaluation
        #[arg(long = "import-path", short = 'I')]
        import_paths: Vec<std::path::PathBuf>,

        /// Explicit keys trusted to sign every attested pre-existing store root
        #[arg(long = "trusted-public-keys", value_delimiter = ',')]
        trusted_public_keys: Vec<String>,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum StoreArchiveFormat {
    #[default]
    MantleNative,
    NarioV2,
}

#[derive(Subcommand, Debug, Clone)]
pub enum StoreArchiveAction {
    /// Export selected store paths and recursive closure to an archive
    Export {
        /// Archive format. Nario v2 export is unsupported.
        #[arg(long, value_enum, default_value = "mantle-native")]
        format: StoreArchiveFormat,

        /// Archive output path, or '-' for stdout
        #[arg(long)]
        to: std::path::PathBuf,

        /// Export every known signed path as a root
        #[arg(long)]
        all: bool,

        /// Include unsigned PathInfo entries
        #[arg(long)]
        trust_unsigned: bool,

        /// Store path selectors to export (full or fragment)
        paths: Vec<String>,
    },
    /// Import a Mantle-native or supported compatibility archive
    Import {
        /// Archive format to read
        #[arg(long, value_enum, default_value = "mantle-native")]
        format: StoreArchiveFormat,

        /// Archive input path, or '-' for stdin
        #[arg(long)]
        from: std::path::PathBuf,

        /// Accept unsigned/unverified archive records
        #[arg(long)]
        trust_unsigned: bool,

        /// Trusted public keys for signature verification (name:base64)
        #[arg(long, value_delimiter = ',')]
        trusted_public_keys: Vec<String>,

        /// Do not materialize imported outputs into the physical output store
        #[arg(long)]
        no_materialize: bool,
    },
    /// List archive contents without importing
    List {
        /// Archive format to read
        #[arg(long, value_enum, default_value = "mantle-native")]
        format: StoreArchiveFormat,

        /// Archive input path, or '-' for stdin
        #[arg(long)]
        from: std::path::PathBuf,
    },
}

pub(crate) fn unix_time_now_s() -> Result<u64, RunError> {
    host_environment::unix_time_now_s()
}

fn try_rustc_wrapper_fast_path() -> Option<ExitCode> {
    if std::env::var_os("MANTLE_RUSTC_WRAP_ACTIVE").as_deref() != Some(std::ffi::OsStr::new("1")) {
        return None;
    }
    let raw_args: Vec<String> = std::env::args().collect();
    if raw_args.len() < 2 {
        return None;
    }
    let rustc_bin = &raw_args[1];
    let rustc_args = &raw_args[2..];
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let peers = std::env::var_os("MANTLE_RUSTC_WRAP_PEERS").filter(|v| !v.is_empty()).map(PathBuf::from);
    let host = std::env::var("MANTLE_RUSTC_WRAP_HOST").ok().filter(|v| !v.is_empty());
    let skip_local_cache = std::env::var_os("MANTLE_RUSTC_WRAP_SKIP_LOCAL")
        .as_deref()
        .is_some_and(|v| v == std::ffi::OsStr::new("1") || v == std::ffi::OsStr::new("true"));
    match crate::nix_accel_cmd::run_rustc_fleet_wrap(
        &cwd,
        rustc_bin,
        rustc_args,
        peers.as_deref(),
        host.as_deref(),
        None,
        skip_local_cache,
    ) {
        Ok(res) => {
            use std::io::Write as _;
            let _ = std::io::stdout().write_all(&res.stdout);
            let _ = std::io::stderr().write_all(&res.stderr);
            Some(ExitCode::from(u8::try_from(res.exit_code).unwrap_or(1)))
        }
        Err(err) => {
            eprintln!("mantle rustc wrapper error: {err}");
            Some(ExitCode::from(1))
        }
    }
}

pub fn main() -> ExitCode {
    if let Some(code) = try_rustc_wrapper_fast_path() {
        return code;
    }
    if let Some(code) = try_fast_direnv_export_main() {
        return code;
    }
    if let Some(code) = crate::ca_store_cmd::try_main() {
        return code;
    }
    if let Some(code) = crate::ca_tree_cmd::try_dispatch_tree_cli() {
        return code;
    }
    if let Some(code) = crate::ca_hyperstore_cmd::try_hyperstore_cli_main() {
        return code;
    }
    if let Some(code) = crate::ca_receipt_cmd::try_dispatch_ca_receipt_cli() {
        return code;
    }
    if let Some(code) = crate::ca_root_cmd::try_dispatch_ca_root_main() {
        return code;
    }
    if let Some(code) = crate::ucan_cmd::try_ucan_cli_main() {
        return code;
    }
    let raw_args: Vec<String> = std::env::args().collect();
    let mut args = Args::parse();
    debug_assert!(std::env::args_os().len() >= 1);
    if !args.nix_compat && crate::ux_packages::should_auto_enable_nix_compat(&raw_args) {
        args.nix_compat = true;
    }
    if has_conflicting_machine_output_modes(&args) {
        eprintln!("error: '--evaluation-stream' cannot be used with '--json'");
        return ExitCode::from(2);
    }
    init_tracing(&args);

    let is_json_error_output = args.json;
    debug_assert_eq!(is_json_error_output, args.json);

    match run(args) {
        Ok(()) => ExitCode::from(0),
        Err(error) => {
            let rendered = if is_json_error_output {
                error.format_json()
            } else {
                use std::io::IsTerminal as _;
                let system = format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS);
                let index_path = crate::nix_index_db::default_nix_index_path(&system);
                let diag = crate::ux_diagnostics::diagnose_run_error(&error, index_path.as_deref());
                crate::ux_diagnostics::render_diagnostic(&diag, std::io::stderr().is_terminal())
            };
            if !rendered.is_empty() {
                eprintln!("{rendered}");
            }
            error.exit_code()
        }
    }
}

fn has_conflicting_machine_output_modes(args: &Args) -> bool {
    args.json
        && matches!(args.command, Command::Build {
            evaluation_stream: true,
            ..
        })
}

fn init_tracing(args: &Args) {
    let is_log_requested = args.verbose || args.log_level.is_some() || ambient_env::is_rust_log_requested();
    let format = mantle_application_contract::output_format(args.json);
    let decision = mantle_application_contract::logging_decision(format, is_log_requested);
    if !decision.is_initialized {
        return;
    }

    let level = args.log_level.as_deref().map(|value| value.parse().unwrap_or(tracing::Level::INFO)).unwrap_or(
        if args.verbose {
            tracing::Level::DEBUG
        } else {
            tracing::Level::WARN
        },
    );

    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env().add_directive(level.into()))
        .with_writer(std::io::stderr)
        .init();
}

#[derive(Debug, Clone)]
pub(crate) struct RunContext {
    pub(crate) store: PathBuf,
    pub(crate) resolved_state_dir: PathBuf,
    pub(crate) resolved_log_dir: PathBuf,
    pub(crate) store_prefix: String,
    pub(crate) store_backend: crunch_store::StoreBackend,
    pub(crate) remote_binding_config: Option<PathBuf>,
    pub(crate) remote_endpoint_admission:
        Option<std::sync::Arc<remote_build::endpoint_config::RemoteEndpointBindingConfig>>,
    pub(crate) verbose: bool,
    pub(crate) json: bool,
    pub(crate) base_state_dirs: Vec<PathBuf>,
}

impl RunContext {
    pub(crate) fn store_source_admission(&self) -> Option<std::sync::Arc<dyn crunch_store::StoreSourceAdmission>> {
        self.remote_endpoint_admission
            .as_ref()
            .map(|config| std::sync::Arc::clone(config) as std::sync::Arc<dyn crunch_store::StoreSourceAdmission>)
    }

    pub(crate) fn required_remote_binding(
        &self,
    ) -> Result<&remote_build::endpoint_config::RemoteEndpointBindingConfig, RunError> {
        self.remote_endpoint_admission
            .as_deref()
            .ok_or_else(|| RunError::Internal("remote-production-endpoint-binding-config-required".into()))
    }

    /// Typed output format for the presentation boundary.
    pub(crate) fn output_format(&self) -> mantle_application_contract::OutputFormat {
        mantle_application_contract::output_format(self.json)
    }

    pub(crate) fn output_mode(&self) -> BuildOutputMode {
        if self.json {
            BuildOutputMode::Json
        } else {
            BuildOutputMode::Human
        }
    }
}

fn preflight_store_cli_capabilities(
    args: &Args,
    profile: crunch_store::StoreBackendCapabilityProfile,
) -> Result<(), RunError> {
    preflight_rust_wait_cli(args)?;
    let backend = args.store_backend.as_str();
    debug_assert!(!backend.is_empty());
    debug_assert_eq!(backend, args.store_backend.as_str());
    if matches!(&args.command, Command::Store {
        action: StoreAction::Archive {
            action: StoreArchiveAction::Import {
                format: StoreArchiveFormat::NarioV2,
                ..
            },
        },
    }) && !profile.atomic_batch_import
    {
        return Err(RunError::Build(format!("{backend}-atomic-batch-import-unsupported")));
    }
    if matches!(&args.command, Command::Store {
        action: StoreAction::RepairFinalNar { .. }
    }) && !profile.core.contains(&"store-repair-final-nar")
    {
        return Err(RunError::Build(format!("{backend}-repair-final-nar-unsupported")));
    }
    if !args.base_stores.is_empty() && !profile.overlay_composition {
        return Err(RunError::Build(format!("{backend}-overlay-unsupported")));
    }
    if matches!(&args.command, Command::RustCache { .. }) && !profile.rust_unit_cache {
        return Err(RunError::Build(format!("{backend}-rust-cache-unsupported")));
    }
    if let Command::RustPlan {
        local_rust_cache,
        shared_rust_cache,
        ..
    } = &args.command
        && !profile.rust_unit_cache
        && (*local_rust_cache != RustLocalCacheMode::Off || *shared_rust_cache != RustSharedCacheMode::Off)
    {
        return Err(RunError::Build(format!("{backend}-rust-cache-unsupported")));
    }
    let is_unsigned = match &args.command {
        Command::Build { trust_unsigned, .. }
        | Command::SelfBuild { trust_unsigned, .. }
        | Command::Shell { trust_unsigned, .. }
        | Command::Develop { trust_unsigned, .. }
        | Command::Run { trust_unsigned, .. } => *trust_unsigned,
        Command::Store { action } => match action {
            StoreAction::Verify { trust_unsigned, .. }
            | StoreAction::Push { trust_unsigned, .. }
            | StoreAction::Pull { trust_unsigned, .. } => *trust_unsigned,
            StoreAction::Archive { action } => match action {
                StoreArchiveAction::Export { trust_unsigned, .. }
                | StoreArchiveAction::Import { trust_unsigned, .. } => *trust_unsigned,
                StoreArchiveAction::List { .. } => false,
            },
            _ => false,
        },
        Command::ForeignImport {
            action: ForeignImportAction::PrepareSources {
                nario_trust_unsigned, ..
            },
        } => *nario_trust_unsigned,
        _ => false,
    };
    if is_unsigned && !profile.unsigned_admission {
        return Err(RunError::Build(format!("{backend}-trust-unsigned-unsupported")));
    }
    Ok(())
}

fn preflight_build_rust_wait(command: &Command) -> Result<(Option<&Path>, Option<&Path>), RunError> {
    let Command::Build {
        file,
        rust_wait_diagnostics,
        rust_wait_wrapper,
        plan,
        watch,
        builder,
        strict_hermetic,
        offline_source_manifest,
        offline_source_preflight,
        ..
    } = command
    else {
        return Ok((None, None));
    };
    let has_proof_or_remote_flag = *plan
        || *watch
        || builder.is_some()
        || *strict_hermetic
        || offline_source_manifest.is_some()
        || *offline_source_preflight;
    if rust_wait_diagnostics.is_some() && has_proof_or_remote_flag {
        return Err(RunError::Build("Rust wait diagnostics require ordinary local non-proof execution".into()));
    }
    if rust_wait_wrapper.is_some() && rust_wait_diagnostics.is_none() {
        return Err(RunError::Build("--rust-wait-wrapper requires --rust-wait-diagnostics".into()));
    }
    if let Some(directory) = rust_wait_diagnostics {
        debug_assert!(rust_wait_diagnostics.is_some());
        let source_root = match file.as_deref() {
            Some(file) => absolute_wait_boundary(file)?.parent().map(Path::to_path_buf),
            None => Some(std::env::current_dir().map_err(|error| RunError::Internal(error.to_string()))?),
        };
        if source_root.is_some_and(|root| directory.starts_with(root)) {
            return Err(RunError::Build(
                "Rust wait diagnostics must remain outside the local recipe/source root".into(),
            ));
        }
    }
    debug_assert!(rust_wait_wrapper.is_none() || rust_wait_diagnostics.is_some());
    Ok((rust_wait_diagnostics.as_deref(), rust_wait_wrapper.as_deref()))
}

fn preflight_rust_plan_wait(command: &Command) -> Result<Option<&Path>, RunError> {
    let Command::RustPlan {
        rust_wait_diagnostics: Some(directory),
        compiler_policy_mode,
        root,
        rustc,
        execution_output_root,
        execute_first_supported_unit,
        execute_first_dependency_chain,
        execute_target_topology,
        execute_host_artifact_topology,
        execute_topology,
        execute_dev_dependency_test_topology,
        execute_workspace_dependency_topology,
        execute_patch_source_topology,
        ..
    } = command
    else {
        return Ok(None);
    };
    let is_executing = *execute_first_supported_unit
        || *execute_first_dependency_chain
        || *execute_target_topology
        || *execute_host_artifact_topology
        || *execute_topology
        || *execute_dev_dependency_test_topology
        || *execute_workspace_dependency_topology
        || *execute_patch_source_topology;
    if compiler_policy_mode != "plain" || !is_executing {
        return Err(RunError::Build(
            "Native wait diagnostics require explicit absolute rustc and plain local execution".into(),
        ));
    }
    if execution_output_root.is_none() || !rustc.is_absolute() {
        return Err(RunError::Build(
            "Native wait diagnostics require explicit absolute rustc and plain local execution".into(),
        ));
    }
    debug_assert_eq!(compiler_policy_mode, "plain");
    debug_assert!(rustc.is_absolute());
    let workspace = root
        .clone()
        .unwrap_or(std::env::current_dir().map_err(|error| RunError::Internal(error.to_string()))?);
    for boundary in std::iter::once(workspace.as_path()).chain(execution_output_root.as_deref()) {
        let absolute = absolute_wait_boundary(boundary)?;
        if directory.starts_with(absolute) {
            return Err(RunError::Build(
                "Rust wait diagnostics must remain outside source and execution outputs".into(),
            ));
        }
    }
    Ok(Some(directory.as_path()))
}

fn preflight_rust_wait_cli(args: &Args) -> Result<(), RunError> {
    let (directory, wrapper) = match &args.command {
        Command::Build { .. } => preflight_build_rust_wait(&args.command)?,
        Command::RustPlan { .. } => (preflight_rust_plan_wait(&args.command)?, None),
        _ => (None, None),
    };
    if let Some(directory) = directory {
        debug_assert!(!args.store.as_os_str().is_empty());
        let runtime = crunch_rustc_wrapper::waits::RuntimeOptions {
            directory: directory.to_path_buf(),
            wrapper: wrapper.map(Path::to_path_buf),
            native_units: None,
        };
        crunch_build::rust_waits::validate_runtime(&runtime).map_err(|error| RunError::Build(error.to_string()))?;
        if directory.starts_with(absolute_wait_boundary(&args.store)?) {
            return Err(RunError::Build("Rust wait diagnostics must remain outside the store".into()));
        }
        debug_assert!(!directory.starts_with(absolute_wait_boundary(&args.store)?));
    }
    Ok(())
}

fn absolute_wait_boundary(path: &Path) -> Result<PathBuf, RunError> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|root| root.join(path))
            .map_err(|error| RunError::Internal(error.to_string()))?
    };
    let mut normalized = PathBuf::from("/");
    debug_assert!(normalized.is_absolute());
    for component in absolute.components() {
        match component {
            std::path::Component::Normal(part) => normalized.push(part),
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            _ => {}
        }
    }
    for ancestor in normalized.ancestors() {
        match fs::canonicalize(ancestor) {
            Ok(base) => {
                debug_assert!(base.is_absolute());
                return Ok(base
                    .join(normalized.strip_prefix(ancestor).map_err(|error| RunError::Internal(error.to_string()))?));
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(RunError::Internal(error.to_string())),
        }
    }
    Err(RunError::Internal("absolute wait boundary has no filesystem root".into()))
}

fn native_wait_runtime(
    directory: Option<&Path>,
    rustc: &Path,
    policy: &rust_plan::RustCompilerPolicySelection,
) -> Result<Option<std::sync::Arc<std::sync::Mutex<rust_plan::NativeWaitRuntime>>>, RunError> {
    let Some(directory) = directory else {
        return Ok(None);
    };
    debug_assert!(!directory.as_os_str().is_empty());
    if policy.mode != rust_plan::RustCompilerPolicyMode::Plain {
        return Err(RunError::Build("Rust wait diagnostics do not support compiler-policy providers".into()));
    }
    debug_assert_eq!(policy.mode, rust_plan::RustCompilerPolicyMode::Plain);
    let options = crunch_rustc_wrapper::waits::RuntimeOptions {
        directory: directory.to_path_buf(),
        wrapper: None,
        native_units: None,
    };
    match rust_plan::NativeWaitRuntime::start(&options, rustc) {
        Ok(runtime) => Ok(Some(std::sync::Arc::new(std::sync::Mutex::new(runtime)))),
        Err(error) => {
            tracing::warn!(%error, "native Rust wait observation unavailable; ordinary execution is unchanged");
            Ok(None)
        }
    }
}

fn run(args: Args) -> Result<(), RunError> {
    run_for_platform(args, current_platform_family())
}

fn run_for_platform(args: Args, platform: mantle_portable_client_core::PlatformFamily) -> Result<(), RunError> {
    // Sub-5ms warm fast path: `mantle direnv export` / `mantle direnv hook` MUST NOT construct
    // or open any store/state/project evaluator on a cache hit. Only on a cache miss inside the
    // `compute_env` closure does `run_direnv_command` call `build_run_context`.
    if let Command::Direnv { command } = &args.command {
        return run_direnv_command(&args, command);
    }
    let ctx = build_run_context(&args)?;
    debug_assert!(ctx.store_prefix.starts_with('/'));
    debug_assert_eq!(ctx.json, args.json);
    match &args.command {
        Command::EvaluatorWorker => return evaluator_budget::worker_main(),
        Command::EvaluatorWorkerFixture { behavior } => {
            return evaluator_budget::worker_fixture_main(behavior);
        }
        _ => {}
    }
    enforce_portable_command_admission(platform, &args.command)?;
    preflight_store_cli_capabilities(&args, args.store_backend.profile())?;
    if let Command::RemoteSecretWorker {
        manifest,
        profile,
        provider,
    } = &args.command
    {
        command_input::admit_remote_secret_worker(manifest, profile)?;
        return remote_service_secrets::run_remote_secret_worker(manifest, profile, provider);
    }
    apply_state_dir_override(&args)?;
    if !ctx.base_state_dirs.is_empty()
        && matches!(
            &args.command,
            Command::Run { .. } | Command::Shell { .. } | Command::Develop { .. } | Command::SelfBuild { .. }
        )
    {
        crunch_store::StoreConfig::preflight_backend_identity_for(
            ctx.store_backend,
            &ctx.resolved_state_dir,
            &ctx.store_prefix,
            &ctx.base_state_dirs,
            ctx.store_source_admission().as_deref(),
        )
        .map_err(|error| RunError::Internal(format!("opening store: {error}")))?;
    }
    let physical_store_dir = ctx.store.display().to_string();
    let state_dir = ctx.resolved_state_dir.display().to_string();
    let fingerprint_request = presentation::runtime_fingerprint::RuntimeFingerprintRequest {
        is_verbose: args.verbose,
        log_level: args.log_level.as_deref(),
        format: ctx.output_format(),
        command_label: command_label(&args.command),
        logical_store_prefix: &ctx.store_prefix,
        physical_store_dir: &physical_store_dir,
        state_dir: &state_dir,
        modes: runtime_fingerprint_mode_fields(&args),
    };
    presentation::runtime_fingerprint::emit_runtime_fingerprint(&fingerprint_request)?;
    dispatch_command(&args, &ctx)
}

fn mark_test_local_route_entry() -> Result<(), RunError> {
    let sentinel_path = ambient_env::read_test_sentinel_path();
    let decision =
        mantle_application_contract::test_sentinel_decision(&mantle_application_contract::TestSentinelFacts {
            is_debug_build: cfg!(debug_assertions),
            has_sentinel_path: sentinel_path.is_some(),
        });
    if !decision.is_active {
        debug_assert!(!cfg!(debug_assertions) || sentinel_path.is_none());
        return Ok(());
    }
    let Some(path) = sentinel_path else {
        let missing_path = RunError::Internal("local-route test sentinel path disappeared".to_string());
        return Err(missing_path);
    };
    test_sentinel::publish_local_route_marker(Path::new(&path), &decision.marker_text)?;
    Ok(())
}

fn current_platform_family() -> mantle_portable_client_core::PlatformFamily {
    if cfg!(target_os = "linux") {
        return mantle_portable_client_core::PlatformFamily::Linux;
    }
    if cfg!(target_os = "macos") {
        return mantle_portable_client_core::PlatformFamily::Darwin;
    }
    mantle_portable_client_core::PlatformFamily::Other
}

fn enforce_portable_command_admission(
    platform: mantle_portable_client_core::PlatformFamily,
    command: &Command,
) -> Result<(), RunError> {
    if matches!(
        command,
        Command::Catalog(_)
            | Command::EvalDaemon(_)
            | Command::Compat { .. }
            | Command::Direnv { .. }
            | Command::NixpkgsIndex { .. }
            | Command::NixIndex { .. }
            | Command::MigrateFlake { .. }
            | Command::Onboard { .. }
            | Command::FastDaemon { .. }
            | Command::Watch { .. }
            | Command::Try { .. }
            | Command::Search { .. }
            | Command::Add { .. }
            | Command::Rm { .. }
            | Command::Setup { .. }
            | Command::Status
            | Command::Tree { .. }
            | Command::Diff { .. }
            | Command::Mount { .. }
            | Command::Serve { .. }
            | Command::Share { .. }
            | Command::Pull { .. }
            | Command::Elf { .. }
            | Command::Dag { .. }
            | Command::Blake3 { .. }
            | Command::Completions { .. }
            | Command::InternalComplete { .. }
            | Command::Query { .. }
            | Command::Ide { .. }
            | Command::TestCached { .. }
            | Command::Verify { .. }
            | Command::Debug { .. }
            | Command::Platform { .. }
            | Command::Daemon { .. }
            | Command::Adopt { .. }
            | Command::AspenMesh { .. }
            | Command::Plumbing
    ) {
        return Ok(());
    }
    let root = command_root(command);
    let facts = command_admission_facts(command);
    mantle_portable_client_core::admit_command(platform, root, facts)
        .map(|_| ())
        .map_err(|blocker| RunError::Internal(format!("{}: {}", blocker.code, blocker.detail)))
}

/// Derive portable-admission facts from the parsed command through the policy.
fn command_admission_facts(command: &Command) -> mantle_portable_client_core::AdmissionFacts {
    let request = match command {
        Command::Build { builder, plan, .. } => mantle_application_contract::RemoteAdmissionRequest {
            is_build_command: true,
            has_builder_selection: builder.is_some(),
            is_plan_requested: *plan,
            is_remote_command: false,
            is_serve_action: false,
        },
        Command::Remote { action } => mantle_application_contract::RemoteAdmissionRequest {
            is_build_command: false,
            has_builder_selection: false,
            is_plan_requested: false,
            is_remote_command: true,
            is_serve_action: matches!(action, RemoteAction::Serve { .. }),
        },
        _ => mantle_application_contract::RemoteAdmissionRequest {
            is_build_command: false,
            has_builder_selection: false,
            is_plan_requested: false,
            is_remote_command: false,
            is_serve_action: false,
        },
    };
    let facts = mantle_application_contract::remote_admission_facts(&request);
    let admission = mantle_portable_client_core::AdmissionFacts {
        remote_route_selected: facts.is_remote_route_selected,
        remote_operation_is_client: facts.is_remote_operation_client,
    };
    debug_assert_eq!(admission.remote_route_selected, facts.is_remote_route_selected);
    debug_assert_eq!(admission.remote_operation_is_client, facts.is_remote_operation_client);
    admission
}

fn command_root(command: &Command) -> &'static str {
    match command {
        Command::Build { .. } => "build",
        Command::WasmComponent { .. } => "wasm-component",
        Command::Doctor { .. } => "doctor",
        Command::OperatorContract { .. } => "__operator-contract",
        Command::Import { .. } => "import",
        Command::Profile { .. } => "profile",
        Command::Test { .. } => "test",
        Command::CargoBuildBundle { .. } => "cargo-build-bundle",
        Command::Filegen { .. } => "filegen",
        Command::Graph { .. } => "graph",
        Command::Why { .. } => "why",
        Command::Dependents { .. } => "dependents",
        Command::Refactor { .. } => "refactor",
        Command::Transcript { .. } => "transcript",
        Command::Stage0Inventory { .. } => "stage0-inventory",
        Command::NixFreeDemo { .. } => "nix-free-demo",
        Command::ForeignImport { .. } => "foreign-import",
        Command::Mantlepkgs { .. } => "mantlepkgs",
        Command::AspenMesh { .. } => "aspen-mesh",
        Command::Catalog(_) => "catalog",
        Command::Eval { .. } => "eval",
        Command::EvalDaemon(_) => "eval-daemon",
        Command::EvaluatorWorker => "__evaluator-worker",
        Command::EvaluatorWorkerFixture { .. } => "__evaluator-worker-fixture",
        Command::Export { .. } => "export",
        Command::Bootstrap { .. } => "bootstrap",
        Command::BootstrapPin { .. } => "bootstrap-pin",
        Command::Log { .. } => "log",
        Command::Store { .. } => "store",
        Command::Source { .. } => "source",
        Command::Receipt { .. } => "receipt",
        Command::Remote { .. } => "remote",
        Command::RemoteSecretWorker { .. } => "__remote-secret-worker",
        Command::Artifact { .. } => "artifact",
        Command::Attest { .. } => "attest",
        Command::Release { .. } => "release",
        Command::Init => "init",
        Command::Check { .. } => "check",
        Command::Show => "show",
        Command::Refresh { .. } => "refresh",
        Command::ListStale { .. } => "list-stale",
        Command::Upgrade => "upgrade",
        Command::SelfBuild { .. } => "self-build",
        Command::RustCache { .. } => "rust-cache",
        Command::RustPlan { .. } => "rust-plan",
        Command::Shell { .. } => "shell",
        Command::Develop { .. } => "develop",
        Command::Run { .. } => "run",
        Command::Compat { .. } => "compat",
        Command::Direnv { .. } => "direnv",
        Command::NixpkgsIndex { .. } => "nixpkgs-index",
        Command::NixIndex { .. } => "nix-index",
        Command::MigrateFlake { .. } => "migrate-flake",
        Command::Onboard { .. } => "onboard",
        Command::FastDaemon { .. } => "fast-daemon",
        Command::Watch { .. } => "watch",
        Command::Try { .. } => "try",
        Command::Search { .. } => "search",
        Command::Add { .. } => "add",
        Command::Rm { .. } => "rm",
        Command::Setup { .. } => "setup",
        Command::Status => "status",
        Command::Tree { .. } => "tree",
        Command::Diff { .. } => "diff",
        Command::Mount { .. } => "mount",
        Command::Serve { .. } => "serve",
        Command::Share { .. } => "share",
        Command::Pull { .. } => "pull",
        Command::Elf { .. } => "elf",
        Command::Dag { .. } => "dag",
        Command::Blake3 { .. } => "blake3",
        Command::Completions { .. } => "completions",
        Command::InternalComplete { .. } => "_complete",
        Command::Query { .. } => "query",
        Command::Ide { .. } => "ide",
        Command::TestCached { .. } => "test-cached",
        Command::Verify { .. } => "verify",
        Command::Debug { .. } => "debug",
        Command::Platform { .. } => "platform",
        Command::Daemon { .. } => "daemon",
        Command::Adopt { .. } => "adopt",
        Command::Plumbing => "plumbing",
    }
}

fn apply_state_dir_override(args: &Args) -> Result<(), RunError> {
    if let Some(state_dir) = &args.state_dir {
        host_environment::export_state_dir(state_dir)?;
    }
    Ok(())
}

fn admit_root_state_dir(args: &Args, family: CommandFamily) -> Result<PathBuf, RunError> {
    const ROOT_STATE_ENV_EFFECT: &str = "root-state-directory-environment";
    let environment_plan = if args.state_dir.is_none() {
        Some(
            plan_effects(family, &[EffectSpec {
                effect_id: ROOT_STATE_ENV_EFFECT,
                kind: EffectKind::ReadEnvironment,
                limit: EffectMeasure::Calls(3),
                expected_output: ExpectedOutput::None,
            }])
            .map_err(|error| RunError::Internal(format!("{}: root state-directory effect plan", error.code())))?,
        )
    } else {
        None
    };
    let observed = admit_state_dir_with_observation(args.state_dir.as_deref());
    if let Some(plan) = environment_plan {
        let kind = observed
            .environment_kind
            .ok_or_else(|| RunError::Internal("root state-directory environment read was not observed".to_string()))?;
        if observed.environment_reads == 0 {
            return Err(RunError::Internal("root state-directory environment read count was zero".to_string()));
        }
        let outcome = classify_observations(&plan, &[Observation {
            effect_id: EffectId(ROOT_STATE_ENV_EFFECT.to_string()),
            kind,
            status: ObservationStatus::Succeeded,
            output: EffectOutput::None,
            usage: EffectMeasure::Calls(observed.environment_reads),
            diagnostics_code: None,
        }]);
        if outcome != ApplicationOutcome::Completed {
            return Err(RunError::Internal(format!(
                "root state-directory environment observations were inconsistent: {outcome:?}"
            )));
        }
        debug_assert_eq!(outcome, ApplicationOutcome::Completed);
    } else if observed.environment_kind.is_some() || observed.environment_reads != 0 {
        return Err(RunError::Internal("explicit state-directory override unexpectedly read environment".to_string()));
    }
    observed.resolved.map_err(|error| RunError::Internal(error.to_string()))
}

/// Plan the root environment read before the state-directory port executes.
/// An explicit CLI override performs no environment read and needs no such effect.
fn build_run_context(args: &Args) -> Result<RunContext, RunError> {
    let family = match &args.command {
        Command::OperatorContract { .. } => CommandFamily::Planning,
        Command::Catalog(_) => CommandFamily::Planning,
        Command::EvalDaemon(_) => CommandFamily::Evaluation,
        Command::EvaluatorWorker | Command::EvaluatorWorkerFixture { .. } => CommandFamily::Evaluation,
        Command::RemoteSecretWorker { .. } => CommandFamily::RemoteExecution,
        Command::BootstrapPin { .. } => CommandFamily::Bootstrap,
        Command::Compat { .. }
        | Command::Direnv { .. }
        | Command::NixpkgsIndex { .. }
        | Command::NixIndex { .. }
        | Command::MigrateFlake { .. }
        | Command::Onboard { .. }
        | Command::FastDaemon { .. }
        | Command::Watch { .. }
        | Command::Try { .. }
        | Command::Search { .. }
        | Command::Add { .. }
        | Command::Rm { .. }
        | Command::Setup { .. }
        | Command::Status
        | Command::Tree { .. }
        | Command::Diff { .. }
        | Command::Mount { .. }
        | Command::Serve { .. }
        | Command::Share { .. }
        | Command::Pull { .. }
        | Command::Elf { .. }
        | Command::Dag { .. }
        | Command::Blake3 { .. }
        | Command::Completions { .. }
        | Command::InternalComplete { .. }
        | Command::Query { .. }
        | Command::Ide { .. }
        | Command::TestCached { .. }
        | Command::Verify { .. }
        | Command::Debug { .. }
        | Command::Platform { .. }
        | Command::Daemon { .. }
        | Command::Adopt { .. }
        | Command::AspenMesh { .. }
        | Command::Plumbing => CommandFamily::Realization,
        command => CommandFamily::of_root(command_root(command))
            .ok_or_else(|| RunError::Internal("unclassified root environment command".to_string()))?,
    };
    let resolved_state_dir = admit_root_state_dir(args, family)?;
    let resolved_log_dir = admit_root_log_dir(&resolved_state_dir, family)?;
    let store_prefix = resolve_store_prefix(args);
    let remote_endpoint_admission = args
        .remote_binding_config
        .as_deref()
        .map(remote_build::endpoint_config::RemoteEndpointBindingConfig::load)
        .transpose()?
        .map(std::sync::Arc::new);
    debug_assert!(!store_prefix.is_empty(), "store_prefix must not be empty");
    debug_assert!(store_prefix.starts_with('/'), "store_prefix must be absolute");
    Ok(RunContext {
        store: args.store.clone(),
        resolved_state_dir,
        resolved_log_dir,
        store_prefix,
        store_backend: args.store_backend,
        remote_binding_config: args.remote_binding_config.clone(),
        remote_endpoint_admission,
        verbose: args.verbose,
        json: args.json,
        base_state_dirs: args.base_stores.clone(),
    })
}

/// Observe and classify the only CRUNCH_LOG_DIR read before command effects.
fn admit_root_log_dir(state_dir: &Path, family: CommandFamily) -> Result<PathBuf, RunError> {
    const ROOT_LOG_ENV_EFFECT: &str = "root-build-log-environment";
    debug_assert!(!state_dir.as_os_str().is_empty());
    let plan = plan_effects(family, &[EffectSpec {
        effect_id: ROOT_LOG_ENV_EFFECT,
        kind: EffectKind::ReadEnvironment,
        limit: EffectMeasure::Calls(1),
        expected_output: ExpectedOutput::None,
    }])
    .map_err(|error| RunError::Internal(format!("{}: root log-directory effect plan", error.code())))?;
    let observed = build_cmd::admit_log_dir_with_observation(state_dir);
    let kind = observed
        .environment_kind
        .ok_or_else(|| RunError::Internal("root log-directory environment read was not observed".to_string()))?;
    let outcome = classify_observations(&plan, &[Observation {
        effect_id: EffectId(ROOT_LOG_ENV_EFFECT.to_string()),
        kind,
        status: ObservationStatus::Succeeded,
        output: EffectOutput::None,
        usage: EffectMeasure::Calls(observed.environment_reads),
        diagnostics_code: None,
    }]);
    if outcome != ApplicationOutcome::Completed {
        return Err(RunError::Internal(format!(
            "root log-directory environment observations were inconsistent: {outcome:?}"
        )));
    }
    debug_assert_eq!(outcome, ApplicationOutcome::Completed);
    observed.resolved.map_err(|error| RunError::Internal(error.to_string()))
}

fn command_label(command: &Command) -> &'static str {
    match command {
        Command::Build { .. } => "build",
        Command::WasmComponent { .. } => "wasm-component.build",
        Command::Doctor { .. } => "doctor",
        Command::OperatorContract { .. } => "operator-contract",
        Command::Import { .. } => "import",
        Command::Profile { .. } => "profile",
        Command::Test { .. } => "test",
        Command::CargoBuildBundle { .. } => "cargo-build-bundle",
        Command::Filegen { action } => filegen_command_label(action),
        Command::Graph { .. } => "graph",
        Command::Why { .. } => "why",
        Command::Dependents { .. } => "dependents",
        Command::Refactor { .. } => "refactor",
        Command::Transcript { .. } => "transcript",
        Command::Stage0Inventory { .. } => "stage0-inventory",
        Command::NixFreeDemo { .. } => "nix-free-demo",
        Command::ForeignImport { .. } => "foreign-import",
        Command::Mantlepkgs { .. } => "mantlepkgs",
        Command::AspenMesh { .. } => "aspen-mesh",
        Command::Catalog(catalog_args) => catalog_cmd::command_label(catalog_args),
        Command::Eval { .. } => "eval",
        Command::EvalDaemon(eval_daemon_args) => eval_daemon_cmd::command_label(eval_daemon_args),
        Command::EvaluatorWorker => "evaluator-worker",
        Command::EvaluatorWorkerFixture { .. } => "evaluator-worker-fixture",
        Command::Export { .. } => "export",
        Command::Bootstrap { action, .. } => bootstrap_command_label(action.as_ref()),
        Command::BootstrapPin { action } => match action {
            BootstrapPinAction::Check { .. } => "bootstrap-pin.check",
            BootstrapPinAction::Apply { .. } => "bootstrap-pin.apply",
        },
        Command::Log { .. } => "log",
        Command::Store { action } => store_command_label(action),
        Command::Source { action } => source_command_label(action),
        Command::Receipt { action } => receipt_command_label(action),
        Command::Remote { action } => remote_command_label(action),
        Command::RemoteSecretWorker { .. } => "remote-secret-worker",
        Command::Artifact { .. } => "artifact",
        Command::Attest { .. } => "attest",
        Command::Release { .. } => "release",
        Command::Init => "init",
        Command::Check { .. } => "check",
        Command::Show => "show",
        Command::Refresh { .. } => "refresh",
        Command::ListStale { .. } => "list-stale",
        Command::Upgrade => "upgrade",
        Command::SelfBuild { .. } => "self-build",
        Command::RustCache { .. } => "rust-cache",
        Command::RustPlan { .. } => "rust-plan",
        Command::Shell { .. } => "shell",
        Command::Develop { .. } => "develop",
        Command::Run { .. } => "run",
        Command::Compat { .. } => "compat",
        Command::Direnv { .. } => "direnv",
        Command::NixpkgsIndex { .. } => "nixpkgs-index",
        Command::NixIndex { .. } => "nix-index",
        Command::MigrateFlake { .. } => "migrate-flake",
        Command::Onboard { .. } => "onboard",
        Command::FastDaemon { .. } => "fast-daemon",
        Command::Watch { .. } => "watch",
        Command::Try { .. } => "try",
        Command::Search { .. } => "search",
        Command::Add { .. } => "add",
        Command::Rm { .. } => "rm",
        Command::Setup { .. } => "setup",
        Command::Status => "status",
        Command::Tree { .. } => "tree",
        Command::Diff { .. } => "diff",
        Command::Mount { .. } => "mount",
        Command::Serve { .. } => "serve",
        Command::Share { .. } => "share",
        Command::Pull { .. } => "pull",
        Command::Elf { .. } => "elf",
        Command::Dag { .. } => "dag",
        Command::Blake3 { .. } => "blake3",
        Command::Completions { .. } => "completions",
        Command::InternalComplete { .. } => "_complete",
        Command::Query { .. } => "query",
        Command::Ide { .. } => "ide",
        Command::TestCached { .. } => "test-cached",
        Command::Verify { .. } => "verify",
        Command::Debug { .. } => "debug",
        Command::Platform { .. } => "platform",
        Command::Daemon { .. } => "daemon",
        Command::Adopt { .. } => "adopt",
        Command::Plumbing => "plumbing",
    }
}

fn collect_public_command_descriptors(
    root_command: &ClapCommand,
    descriptors: &mut Vec<operator_contract::CommandDescriptor>,
) -> Result<(), RunError> {
    const CLAP_GENERATED_HELP_SUBCOMMAND: &str = "help";
    let mut pending: Vec<(String, &ClapCommand)> = vec![(String::new(), root_command)];
    while let Some((parent_path, command)) = pending.pop() {
        let mut child_entries = Vec::with_capacity(operator_contract::COMMAND_SURFACE_COUNT_MAX);
        for child in command.get_subcommands() {
            if child.is_hide_set() || child.get_name() == CLAP_GENERATED_HELP_SUBCOMMAND {
                continue;
            }
            if descriptors.len() == operator_contract::COMMAND_SURFACE_COUNT_MAX {
                return Err(RunError::Internal("operator command graph reached its public command limit".to_string()));
            }
            let name = child.get_name();
            let path = if parent_path.is_empty() {
                name.to_string()
            } else {
                format!("{parent_path} {name}")
            };
            debug_assert!(!path.is_empty());
            let aliases = child
                .get_all_aliases()
                .map(|alias| {
                    if parent_path.is_empty() {
                        alias.to_string()
                    } else {
                        format!("{parent_path} {alias}")
                    }
                })
                .collect();
            let flags = public_command_flags(child);
            let is_json_enabled = flags.iter().any(|flag| flag == "--json");
            let help =
                child.get_about().map(ToString::to_string).unwrap_or_else(|| "No public help summary.".to_string());
            descriptors.push(operator_contract::CommandDescriptor {
                path: path.clone(),
                aliases,
                flags,
                help,
                supports_json: is_json_enabled,
            });
            child_entries.push((path, child));
        }
        debug_assert!(descriptors.len() <= operator_contract::COMMAND_SURFACE_COUNT_MAX);
        for entry in child_entries.into_iter().rev() {
            pending.push(entry);
        }
    }
    Ok(())
}

fn clap_command_descriptors() -> Result<Vec<operator_contract::CommandDescriptor>, RunError> {
    let mut root = Args::command();
    root.build();
    let mut descriptors = Vec::with_capacity(operator_contract::COMMAND_SURFACE_COUNT_MAX);
    collect_public_command_descriptors(&root, &mut descriptors)?;
    descriptors.sort_by(|left, right| left.path.cmp(&right.path));
    if descriptors.is_empty() {
        return Err(RunError::Internal("operator command graph has no public commands".to_string()));
    }
    if descriptors.len() > operator_contract::COMMAND_SURFACE_COUNT_MAX {
        return Err(RunError::Internal(format!(
            "operator command graph exceeds {} public commands",
            operator_contract::COMMAND_SURFACE_COUNT_MAX
        )));
    }
    Ok(descriptors)
}

fn public_command_flags(command: &ClapCommand) -> Vec<String> {
    let mut flags = Vec::with_capacity(operator_contract::COMMAND_FLAG_COUNT_MAX);
    for argument in command.get_arguments() {
        if argument.is_hide_set() {
            continue;
        }
        if let Some(long) = argument.get_long() {
            flags.push(format!("--{long}"));
        }
        if let Some(short) = argument.get_short() {
            flags.push(format!("-{short}"));
        }
    }
    flags.sort();
    flags.dedup();
    flags
}

enum OperatorCatalogMode {
    Catalog,
    Reference,
    Workflow,
    Check,
}

fn run_operator_contract(mode: OperatorContractMode) -> Result<(), RunError> {
    let descriptors = clap_command_descriptors()?;
    debug_assert!(!descriptors.is_empty());
    let catalog_mode = match mode {
        OperatorContractMode::RawDescriptors => {
            return presentation::reports::print_operator_json(&descriptors, "operator command descriptors");
        }
        OperatorContractMode::Catalog => OperatorCatalogMode::Catalog,
        OperatorContractMode::Reference => OperatorCatalogMode::Reference,
        OperatorContractMode::Workflow => OperatorCatalogMode::Workflow,
        OperatorContractMode::Check => OperatorCatalogMode::Check,
    };

    let inventory: operator_contract::OperatorInventory =
        serde_json::from_str(include_str!("../config/operator-surfaces.json"))
            .map_err(|error| RunError::Internal(format!("parsing checked operator inventory: {error}")))?;
    let catalog = operator_contract::build_command_catalog(&descriptors, &inventory)
        .map_err(|error| RunError::Internal(format!("operator command contract: {error}")))?;
    debug_assert!(!catalog.entries.is_empty());
    match catalog_mode {
        OperatorCatalogMode::Catalog => {
            presentation::reports::print_operator_json(&catalog, "operator command catalog")
        }
        OperatorCatalogMode::Reference => presentation::reports::print_operator_text(
            operator_contract::render_command_reference(&catalog),
            "operator command reference",
        ),
        OperatorCatalogMode::Workflow => {
            let workflow = operator_contract::render_canonical_workflow(&catalog)
                .map_err(|error| RunError::Internal(format!("operator workflow: {error}")))?;
            presentation::reports::print_operator_text(&workflow, "operator workflow")
        }
        OperatorCatalogMode::Check => check_operator_generated_files(&catalog),
    }
}

fn check_operator_generated_files(catalog: &operator_contract::CommandCatalog) -> Result<(), RunError> {
    debug_assert!(!catalog.entries.is_empty());
    let expected_catalog = serde_json::to_string_pretty(catalog)
        .map_err(|error| RunError::Internal(format!("rendering operator command catalog: {error}")))?
        + "\n";
    let expected_reference = operator_contract::render_command_reference(catalog);
    let expected_workflow = operator_contract::render_canonical_workflow(catalog)
        .map_err(|error| RunError::Internal(format!("operator workflow: {error}")))?;
    debug_assert!(!expected_reference.is_empty());
    generated_file_check::check_generated_file(Path::new("config/operator-command-catalog.json"), &expected_catalog)?;
    generated_file_check::check_generated_file(
        Path::new("docs/generated/operator-command-reference.md"),
        &expected_reference,
    )?;
    generated_file_check::check_generated_file(
        Path::new("docs/generated/canonical-operator-workflow.md"),
        &expected_workflow,
    )?;
    presentation::reports::print_operator_text(
        format_args!("operator command contract: PASS (commands={})\n", catalog.entries.len()),
        "operator command contract check",
    )
}

fn filegen_command_label(action: &FilegenCommandAction) -> &'static str {
    match action {
        FilegenCommandAction::Plan { .. } => "filegen.plan",
        FilegenCommandAction::Apply { .. } => "filegen.apply",
    }
}

fn bootstrap_command_label(action: Option<&BootstrapAction>) -> &'static str {
    match action {
        Some(BootstrapAction::ElfRelocate { .. }) => "bootstrap.elf-relocate",
        Some(BootstrapAction::Capabilities) => "bootstrap.capabilities",
        Some(BootstrapAction::TrustReport { .. }) => "bootstrap.trust-report",
        Some(BootstrapAction::SourceBuiltReplay { .. }) => "bootstrap.source-built-replay",
        Some(BootstrapAction::ParityReport { .. }) => "bootstrap.parity-report",
        Some(BootstrapAction::RustSourceProvider { .. }) => "bootstrap.rust-source-provider",
        Some(BootstrapAction::FullSourceRustHostTools { .. }) => "bootstrap.full-source-rust-host-tools",
        Some(BootstrapAction::FullSourceProviderAdmit { .. }) => "bootstrap.full-source-provider-admit",
        Some(BootstrapAction::NativeToolchainClosure { .. }) => "bootstrap.native-toolchain-closure",
        Some(BootstrapAction::Validate { .. }) => "bootstrap.validate",
        None => "bootstrap",
    }
}

fn remote_command_label(action: &RemoteAction) -> &'static str {
    match action {
        RemoteAction::Ticket { action } => remote_ticket_command_label(action),
        RemoteAction::Status { .. } => "remote.status",
        RemoteAction::Debug { action } => match action {
            RemoteFailureDebugAction::Inspect { .. } => "remote.debug.inspect",
            RemoteFailureDebugAction::ReplayPlan { .. } => "remote.debug.replay-plan",
            RemoteFailureDebugAction::Replay { .. } => "remote.debug.replay",
            RemoteFailureDebugAction::Gc { .. } => "remote.debug.gc",
        },
        RemoteAction::Live { action } => match action {
            RemoteLiveAction::Serve { .. } => "remote.live.serve",
            RemoteLiveAction::Subscribe { .. } => "remote.live.subscribe",
        },
        RemoteAction::Pool { action } => match action {
            RemotePoolAction::Plan { .. } => "remote.pool.plan",
            RemotePoolAction::Check { .. } => "remote.pool.check",
        },
        #[cfg(target_os = "linux")]
        RemoteAction::Gateway { .. } => "remote.gateway",
        RemoteAction::UsageExecutor => "remote.usage-executor",
        RemoteAction::Serve { .. } => "remote.serve",
    }
}

fn remote_ticket_command_label(action: &RemoteTicketAction) -> &'static str {
    match action {
        RemoteTicketAction::Create { .. } => "remote.ticket.create",
        RemoteTicketAction::List => "remote.ticket.list",
        RemoteTicketAction::Inspect { .. } => "remote.ticket.inspect",
        RemoteTicketAction::Revoke { .. } => "remote.ticket.revoke",
        RemoteTicketAction::MigrateLegacy { .. } => "remote.ticket.migrate-legacy",
        RemoteTicketAction::RotateKeys { .. } => "remote.ticket.rotate-keys",
    }
}

fn receipt_command_label(action: &ReceiptAction) -> &'static str {
    match action {
        ReceiptAction::Bundle { action } => receipt_bundle_command_label(action),
    }
}

fn receipt_bundle_command_label(action: &ReceiptBundleAction) -> &'static str {
    match action {
        ReceiptBundleAction::Export { .. } => "receipt.bundle.export",
        ReceiptBundleAction::List { .. } => "receipt.bundle.list",
        ReceiptBundleAction::Verify { .. } => "receipt.bundle.verify",
        ReceiptBundleAction::Import { .. } => "receipt.bundle.import",
    }
}

fn source_command_label(action: &SourceAction) -> &'static str {
    match action {
        SourceAction::Bundle { action } => source_bundle_command_label(action),
    }
}

fn source_bundle_command_label(action: &SourceBundleAction) -> &'static str {
    match action {
        SourceBundleAction::Plan { .. } => "source.bundle.plan",
        SourceBundleAction::Export { .. } => "source.bundle.export",
        SourceBundleAction::BootstrapProfile { .. } => "source.bundle.bootstrap-profile",
        SourceBundleAction::RefreshMantleSource { .. } => "source.bundle.refresh-mantle-source",
        SourceBundleAction::RefreshVendorInputs { .. } => "source.bundle.refresh-vendor-inputs",
        SourceBundleAction::List { .. } => "source.bundle.list",
        SourceBundleAction::Import { .. } => "source.bundle.import",
        SourceBundleAction::ImportStorePath { .. } => "source.bundle.import-store-path",
        SourceBundleAction::HydrateSelfBuild { .. } => "source.bundle.hydrate-self-build",
        SourceBundleAction::Verify { .. } => "source.bundle.verify",
        SourceBundleAction::Preflight { .. } => "source.bundle.preflight",
    }
}

fn store_command_label(action: &StoreAction) -> &'static str {
    match action {
        StoreAction::List => "store.list",
        StoreAction::Info { .. } => "store.info",
        StoreAction::Roots { .. } => "store.roots",
        StoreAction::Usage => "store.usage",
        StoreAction::Pin { .. } => "store.pin",
        StoreAction::Unpin { .. } => "store.unpin",
        StoreAction::Gc { .. } => "store.gc",
        StoreAction::Verify { .. } => "store.verify",
        StoreAction::Sign { .. } => "store.sign",
        StoreAction::RepairFinalNar { .. } => "store.repair-final-nar",
        StoreAction::Push { .. } => "store.push",
        StoreAction::Pull { .. } => "store.pull",
        StoreAction::ServeNixCache { .. } => "store.serve-nix-cache",
        StoreAction::ServeGrpc { .. } => "store.serve-grpc",
        StoreAction::ServeNixDaemon { .. } => "store.serve-nix-daemon",
        StoreAction::LazyHydrate { .. } => "store.lazy-hydrate",
        StoreAction::LazyMount { .. } => "store.lazy-mount",
        StoreAction::OmnibinMount { .. } => "store.omnibin-mount",
        StoreAction::SandboxHash { .. } => "store.sandbox-hash",
        StoreAction::ElfShrinkwrap { .. } => "store.elf-shrinkwrap",
        StoreAction::ElfStampProvenance { .. } => "store.elf-stamp-provenance",
        StoreAction::ElfReadProvenance { .. } => "store.elf-read-provenance",
        StoreAction::AddPath { .. } => "store.add-path",
        StoreAction::Adopt { .. } => "store.adopt",
        StoreAction::Relocate { .. } => "store.relocate",
        StoreAction::GraduateClosure { .. } => "store.graduate-closure",
        StoreAction::VerifyTcb { .. } => "store.verify-tcb",
        StoreAction::VerifyGuestImage { .. } => "store.verify-guest-image",
        StoreAction::PublishUserStore { .. } => "store.publish-user-store",
        StoreAction::Archive { action } => store_archive_command_label(action),
        StoreAction::Composition { action } => store_composition_command_label(action),
        StoreAction::Delta { action } => store_delta_command_label(action),
    }
}

fn store_delta_command_label(action: &StoreDeltaAction) -> &'static str {
    match action {
        StoreDeltaAction::Plan { .. } => "store.delta.plan",
        StoreDeltaAction::Apply { .. } => "store.delta.apply",
        StoreDeltaAction::Verify { .. } => "store.delta.verify",
        StoreDeltaAction::Serve { .. } => "store.delta.serve",
        StoreDeltaAction::Pull { .. } => "store.delta.pull",
        StoreDeltaAction::Sync { .. } => "store.delta.sync",
    }
}

fn store_composition_command_label(action: &StoreCompositionAction) -> &'static str {
    match action {
        StoreCompositionAction::Plan { .. } => "store.composition.plan",
        StoreCompositionAction::Realize { .. } => "store.composition.realize",
    }
}

fn store_archive_command_label(action: &StoreArchiveAction) -> &'static str {
    match action {
        StoreArchiveAction::Export { .. } => "store.archive.export",
        StoreArchiveAction::Import { .. } => "store.archive.import",
        StoreArchiveAction::List { .. } => "store.archive.list",
    }
}

#[derive(Debug, Clone, Copy)]
struct HermeticitySelection {
    strict_hermetic: bool,
    impure: bool,
}

#[derive(Debug, Clone, Copy)]
struct RuntimeBuildModeInput<'a> {
    hermeticity: HermeticitySelection,
    no_substitute: bool,
    substituters: Option<&'a str>,
    signing_key_selected: bool,
    trusted_public_key_count: usize,
    trust_unsigned: bool,
}

fn runtime_fingerprint_mode_fields(args: &Args) -> RuntimeFingerprintModeFields {
    let mut modes = RuntimeFingerprintModeFields {
        nix_compat_mode: args.nix_compat.then_some(true),
        ..RuntimeFingerprintModeFields::default()
    };
    apply_runtime_fingerprint_command_fields(&mut modes, args);
    modes
}

fn apply_runtime_fingerprint_command_fields(modes: &mut RuntimeFingerprintModeFields, args: &Args) {
    debug_assert_eq!(modes.nix_compat_mode.is_some(), args.nix_compat);
    debug_assert!(modes.substituter_count.is_none());
    if apply_primary_build_fingerprint_fields(modes, &args.command) {
        return;
    }
    if apply_interactive_build_fingerprint_fields(modes, &args.command) {
        return;
    }
    apply_remaining_fingerprint_fields(modes, &args.command);
}

fn apply_primary_build_fingerprint_fields(modes: &mut RuntimeFingerprintModeFields, command: &Command) -> bool {
    debug_assert!(modes.hermeticity_mode.is_none());
    debug_assert!(modes.substitution_mode.is_none());
    match command {
        Command::Build {
            substituters,
            no_substitute,
            signing_key,
            trusted_public_keys,
            trust_unsigned,
            strict_hermetic,
            impure,
            builder,
            ticket_fd,
            ..
        } => {
            apply_build_mode_fields(modes, RuntimeBuildModeInput {
                hermeticity: HermeticitySelection {
                    strict_hermetic: *strict_hermetic,
                    impure: *impure,
                },
                no_substitute: *no_substitute,
                substituters: Some(substituters),
                signing_key_selected: signing_key.is_some(),
                trusted_public_key_count: trusted_public_keys.len(),
                trust_unsigned: *trust_unsigned,
            });
            if builder.is_some() || ticket_fd.is_some() {
                modes.bearer_ticket_count =
                    Some(operator_diagnostics::bounded_runtime_count(usize::from(ticket_fd.is_some())));
            }
            true
        }
        Command::SelfBuild {
            no_substitute,
            signing_key,
            trusted_public_keys,
            trust_unsigned,
            strict_hermetic,
            impure,
            ..
        } => {
            apply_build_mode_fields(modes, RuntimeBuildModeInput {
                hermeticity: HermeticitySelection {
                    strict_hermetic: *strict_hermetic,
                    impure: *impure,
                },
                no_substitute: *no_substitute,
                substituters: None,
                signing_key_selected: signing_key.is_some(),
                trusted_public_key_count: trusted_public_keys.len(),
                trust_unsigned: *trust_unsigned,
            });
            true
        }
        _ => false,
    }
}

fn apply_interactive_build_fingerprint_fields(modes: &mut RuntimeFingerprintModeFields, command: &Command) -> bool {
    debug_assert!(modes.hermeticity_mode.is_none());
    debug_assert!(modes.substitution_mode.is_none());
    let (no_substitute, signing_key_selected, trust_unsigned) = match command {
        Command::Shell {
            no_substitute,
            signing_key,
            trust_unsigned,
            ..
        }
        | Command::Develop {
            no_substitute,
            signing_key,
            trust_unsigned,
            ..
        }
        | Command::Run {
            no_substitute,
            signing_key,
            trust_unsigned,
            ..
        } => (*no_substitute, signing_key.is_some(), *trust_unsigned),
        _ => return false,
    };
    apply_build_mode_fields(modes, RuntimeBuildModeInput {
        hermeticity: HermeticitySelection {
            strict_hermetic: false,
            impure: false,
        },
        no_substitute,
        substituters: None,
        signing_key_selected,
        trusted_public_key_count: EMPTY_TRUSTED_PUBLIC_KEY_COUNT,
        trust_unsigned,
    });
    true
}

fn apply_remaining_fingerprint_fields(modes: &mut RuntimeFingerprintModeFields, command: &Command) {
    match command {
        Command::Bootstrap {
            action:
                Some(BootstrapAction::Validate {
                    strict_hermetic,
                    impure,
                    ..
                }),
            ..
        } => {
            modes.hermeticity_mode = Some(
                selected_hermeticity_mode_label(HermeticitySelection {
                    strict_hermetic: *strict_hermetic,
                    impure: *impure,
                })
                .to_string(),
            );
        }
        Command::Store { action } => apply_store_mode_fields(modes, action),
        _ => {}
    }
}

fn selected_hermeticity_mode_label(selection: HermeticitySelection) -> &'static str {
    match (selection.strict_hermetic, selection.impure) {
        (true, false) => "strict",
        (false, true) => "impure",
        (false, false) => "practical",
        (true, true) => "conflicting",
    }
}

fn apply_build_mode_fields(modes: &mut RuntimeFingerprintModeFields, input: RuntimeBuildModeInput<'_>) {
    modes.hermeticity_mode = Some(selected_hermeticity_mode_label(input.hermeticity).to_string());
    modes.substitution_mode = Some(substitution_mode_label(input.no_substitute).to_string());
    modes.substituter_count = Some(substituter_count_for_mode(input.no_substitute, input.substituters));
    modes.signing_key_selected = Some(input.signing_key_selected);
    modes.trusted_public_key_count = Some(operator_diagnostics::bounded_runtime_count(input.trusted_public_key_count));
    modes.trust_unsigned = Some(input.trust_unsigned);
}

fn substitution_mode_label(no_substitute: bool) -> &'static str {
    if no_substitute { "disabled" } else { "enabled" }
}

fn substituter_count_for_mode(no_substitute: bool, substituters: Option<&str>) -> u32 {
    if no_substitute {
        return Default::default();
    }
    substituters.map(operator_diagnostics::count_substituters).unwrap_or(DEFAULT_SUBSTITUTER_COUNT)
}

fn apply_store_mode_fields(modes: &mut RuntimeFingerprintModeFields, action: &StoreAction) {
    match action {
        StoreAction::Verify {
            signing_key,
            trusted_public_keys,
            trust_unsigned,
            ..
        } => {
            modes.signing_key_selected = Some(signing_key.is_some());
            modes.trusted_public_key_count =
                Some(operator_diagnostics::bounded_runtime_count(trusted_public_keys.len()));
            modes.trust_unsigned = Some(*trust_unsigned);
        }
        StoreAction::Sign { signing_key, .. } | StoreAction::RepairFinalNar { signing_key, .. } => {
            modes.signing_key_selected = Some(signing_key.is_some());
        }
        StoreAction::Push {
            trust_unsigned,
            signing_key,
            ..
        } => {
            modes.trust_unsigned = Some(*trust_unsigned);
            modes.signing_key_selected = Some(signing_key.is_some());
        }
        StoreAction::ServeNixCache { signing_key, .. } => {
            modes.signing_key_selected = Some(signing_key.is_some());
        }
        StoreAction::Pull {
            trust_unsigned,
            trusted_public_keys,
            ..
        } => {
            modes.trusted_public_key_count =
                Some(operator_diagnostics::bounded_runtime_count(trusted_public_keys.len()));
            modes.trust_unsigned = Some(*trust_unsigned);
        }
        StoreAction::Archive { action } => apply_store_archive_mode_fields(modes, action),
        _ => {}
    }
}

fn apply_store_archive_mode_fields(modes: &mut RuntimeFingerprintModeFields, action: &StoreArchiveAction) {
    match action {
        StoreArchiveAction::Export { trust_unsigned, .. } => modes.trust_unsigned = Some(*trust_unsigned),
        StoreArchiveAction::Import {
            trust_unsigned,
            trusted_public_keys,
            ..
        } => {
            modes.trusted_public_key_count =
                Some(operator_diagnostics::bounded_runtime_count(trusted_public_keys.len()));
            modes.trust_unsigned = Some(*trust_unsigned);
        }
        StoreArchiveAction::List { .. } => {}
    }
}

fn graph_query_kind<'a>(
    path_to: Option<&'a str>,
    compare_configuration: Option<&'a str>,
    is_dependencies: bool,
) -> (mantle_application_contract::GraphQueryKind, Option<&'a str>) {
    if let Some(target) = path_to {
        return (mantle_application_contract::GraphQueryKind::Path, Some(target));
    }
    if let Some(target) = compare_configuration {
        return (mantle_application_contract::GraphQueryKind::CompareConfiguration, Some(target));
    }
    if is_dependencies {
        return (mantle_application_contract::GraphQueryKind::Dependencies, None);
    }
    (mantle_application_contract::GraphQueryKind::Graph, None)
}

fn dispatch_adapter_command(args: &Args, ctx: &RunContext) -> Result<(), RunError> {
    debug_assert!(ctx.store_prefix.starts_with('/'));
    debug_assert_eq!(ctx.json, args.json);
    match &args.command {
        Command::Dependents {
            target,
            graph_file,
            transitive,
            bounds,
        } => {
            let kind = if *transitive {
                mantle_application_contract::GraphQueryKind::ReverseDependencies
            } else {
                mantle_application_contract::GraphQueryKind::Dependents
            };
            semantic_graph_cmd::run(
                ctx,
                command_input::SemanticGraphCommandInput::new(
                    kind,
                    target,
                    None,
                    (*bounds).into(),
                    graph_file.as_deref(),
                ),
            )
        }
        Command::Refactor { action } => run_refactor_command(ctx, action.clone()),
        Command::Transcript { action } => run_transcript_command(action.clone(), ctx),
        Command::Stage0Inventory { output } => run_stage0_inventory_command(ctx, output),
        Command::NixFreeDemo { action } => nix_free_demo_cmd::cmd_nix_free_demo(action.clone(), ctx.json),
        Command::ForeignImport { action } => {
            foreign_import_cmd::cmd_foreign_import(action.clone(), foreign_import_cmd::ForeignImportContext {
                output_dir: &ctx.store,
                state_dir: &ctx.resolved_state_dir,
                backend: ctx.store_backend,
                base_state_dirs: &ctx.base_state_dirs,
                source_admission: ctx.store_source_admission().as_ref(),
                source_bundle_bytes_max: foreign_import_cmd::DEFAULT_FOREIGN_JSON_ARTIFACT_BYTES_MAX,
                verbose: ctx.verbose,
                json: ctx.json,
            })
        }
        Command::Mantlepkgs { action } => {
            mantlepkgs_cmd::cmd_mantlepkgs(action.clone(), mantlepkgs_cmd::MantlepkgsContext {
                output_dir: &ctx.store,
                state_dir: &ctx.resolved_state_dir,
                backend: ctx.store_backend,
                base_state_dirs: &ctx.base_state_dirs,
                source_admission: ctx.store_source_admission().as_ref(),
                verbose: ctx.verbose,
                json: ctx.json,
            })
        }
        Command::AspenMesh { action } => match action {
            AspenMeshAction::DataspaceEmit {
                peers,
                host,
                timeout_ms,
                minify_plan,
                out,
            } => crate::aspen_mesh_cmd::run_aspen_dataspace_emit(crate::aspen_mesh_cmd::DataspaceEmitRequest {
                peers_path: peers,
                local_host: host,
                timeout_ms: *timeout_ms,
                minify_plan: minify_plan.as_deref(),
                out: out.as_deref(),
                is_json: ctx.json,
            })
            .map(|_| ()),
            AspenMeshAction::DagPlan {
                minify_plan,
                dataspace,
                out,
            } => crate::aspen_mesh_cmd::run_aspen_dag_plan(crate::aspen_mesh_cmd::DagPlanRequest {
                minify_plan,
                dataspace,
                out: out.as_deref(),
                is_json: ctx.json,
            })
            .map(|_| ()),
            AspenMeshAction::CanaryAdmit {
                dataspace,
                witnesses,
                min_live_peers,
                out,
            } => crate::aspen_mesh_cmd::run_aspen_canary_admit(crate::aspen_mesh_cmd::CanaryAdmitRequest {
                dataspace,
                witnesses,
                min_live_peers: *min_live_peers,
                out: out.as_deref(),
                is_json: ctx.json,
            })
            .map(|_| ()),
        },
        _ => Err(RunError::Internal("unexpected command in graph/adapter dispatcher".to_string())),
    }
}

fn dispatch_graph_or_adapter_command(args: &Args, ctx: &RunContext) -> Result<(), RunError> {
    match &args.command {
        Command::Doctor {
            profile,
            readiness_socket,
            repair,
        } => run_doctor_command(ctx, *profile, readiness_socket.as_deref(), *repair),
        Command::OperatorContract { mode } => run_operator_contract(*mode),
        Command::Graph {
            root,
            graph_file,
            dependencies,
            path_to,
            compare_configuration,
            bounds,
        } => {
            let (kind, other) = graph_query_kind(path_to.as_deref(), compare_configuration.as_deref(), *dependencies);
            semantic_graph_cmd::run(
                ctx,
                command_input::SemanticGraphCommandInput::new(
                    kind,
                    root,
                    other,
                    (*bounds).into(),
                    graph_file.as_deref(),
                ),
            )
        }
        Command::Why {
            target,
            graph_file,
            compare_action,
            bounds,
        } => {
            let kind = if compare_action.is_some() {
                mantle_application_contract::GraphQueryKind::CompareAction
            } else {
                mantle_application_contract::GraphQueryKind::Why
            };
            semantic_graph_cmd::run(
                ctx,
                command_input::SemanticGraphCommandInput::new(
                    kind,
                    target,
                    compare_action.as_deref(),
                    (*bounds).into(),
                    graph_file.as_deref(),
                ),
            )
        }
        _ => dispatch_adapter_command(args, ctx),
    }
}

fn dispatch_bootstrap_pin_action(action: &BootstrapPinAction) -> Result<(), RunError> {
    match action {
        BootstrapPinAction::Check { root, cache_dir, plan } => {
            let is_pending = bootstrap_pin_cmd::check(root, cache_dir, plan).map_err(RunError::Internal)?;
            if is_pending {
                Err(RunError::Internal("bootstrap source updates pending or resolution failed".into()))
            } else {
                Ok(())
            }
        }
        BootstrapPinAction::Apply { root, plan, reviewed } => {
            bootstrap_pin_cmd::apply(root, plan, *reviewed).map_err(RunError::Internal)
        }
    }
}

fn dispatch_execution_or_store_command(args: &Args, ctx: &RunContext) -> Result<(), RunError> {
    match &args.command {
        Command::Eval {
            file,
            field,
            fields,
            import_paths,
            allow_roots,
            cache_dir,
            no_cache,
            peers,
            host,
            receipt,
            budget_policy,
            budget_report,
            roots,
            all_roots,
            eval_cache_dir,
        } => {
            command_input::admit_evaluation(&command_input::evaluation_command(file, roots))?;
            if budget_policy.is_some() || budget_report.is_some() || eval_cache_dir.is_some() {
                run_eval(EvalCommandInput {
                    file,
                    import_paths,
                    budget_policy: budget_policy.as_deref(),
                    budget_report: budget_report.as_deref(),
                    roots,
                    is_all_roots: *all_roots,
                    eval_cache_dir: eval_cache_dir.as_deref(),
                })
            } else {
                crate::nickel_fast_eval::run_cli_eval(&crate::nickel_fast_eval::NickelFastEvalRequest {
                    file,
                    field: field.as_deref(),
                    fields,
                    import_paths,
                    allow_roots,
                    cache_dir: cache_dir.as_deref(),
                    is_no_cache: *no_cache,
                    peers: peers.as_deref(),
                    host: host.as_deref(),
                    is_receipt: *receipt,
                    stdlib_dir_override: None,
                    ram_cache: None,
                    projection_ram_cache: None,
                    existing_cas_session: None,
                })
            }
        }
        Command::EvaluatorWorker => evaluator_budget::worker_main(),
        Command::EvaluatorWorkerFixture { behavior } => evaluator_budget::worker_fixture_main(behavior),
        Command::Export { .. } => run_nickel_export_from_command(ctx, &args.command),
        Command::Build { .. } => run_build_from_command(ctx, &args.command),
        Command::WasmComponent { action } => run_wasm_component_command(ctx, action),
        Command::Bootstrap { .. } => run_bootstrap_from_command(ctx, &args.command),
        Command::BootstrapPin { action } => dispatch_bootstrap_pin_action(action),
        Command::Release { action } => run_release_command(ctx, action.clone()),
        Command::Log { query, list } => log_cmd::cmd_log(&ctx.resolved_log_dir, query.as_deref(), *list),
        Command::Store { action } => match action {
            StoreAction::Relocate {
                source_path,
                dest_store,
                stamp_hw_kind,
                hw_digest,
                signing_key_file,
                preserve_basename,
                adopt,
            } => store_cmd::cmd_store_relocate(store_cmd::StoreRelocateCliRequest {
                source_path,
                dest_store,
                stamp_hw_kind: stamp_hw_kind.as_deref(),
                hw_digest: hw_digest.as_deref(),
                signing_key_file: signing_key_file.as_deref(),
                preserve_basename: *preserve_basename,
                adopt_state_dir: if args.state_dir.is_some() || *adopt {
                    Some(&ctx.resolved_state_dir)
                } else {
                    None
                },
                backend: ctx.store_backend,
                base_state_dirs: &ctx.base_state_dirs,
                source_admission: ctx.store_source_admission().as_ref(),
                is_json_output: ctx.json,
            }),
            StoreAction::GraduateClosure {
                root_paths,
                dest_store,
                source_stores,
                stamp_hw_kind,
                hw_digest,
                signing_key_file,
                allowlist_out,
                jobs,
                max_entries,
                max_allowlist_digests,
                adopt,
            } => store_cmd::cmd_store_graduate_closure(store_cmd::StoreGraduateClosureCliRequest {
                root_paths,
                dest_store,
                source_stores,
                stamp_hw_kind: stamp_hw_kind.as_deref(),
                hw_digest: hw_digest.as_deref(),
                signing_key_file: signing_key_file.as_deref(),
                allowlist_out: allowlist_out.as_deref(),
                max_jobs: jobs.unwrap_or_else(crate::closure_graduate::default_worker_jobs),
                max_entries: *max_entries,
                max_allowlist_digests: *max_allowlist_digests,
                adopt_state_dir: if args.state_dir.is_some() || *adopt {
                    Some(&ctx.resolved_state_dir)
                } else {
                    None
                },
                backend: ctx.store_backend,
                base_state_dirs: &ctx.base_state_dirs,
                source_admission: ctx.store_source_admission().as_ref(),
                is_json_output: ctx.json,
            }),
            _ => store_cmd::cmd_store(
                action.clone(),
                &ctx.store,
                &ctx.resolved_state_dir,
                ctx.store_backend,
                &ctx.store_prefix,
                &ctx.base_state_dirs,
                ctx.store_source_admission().as_ref(),
                ctx.json,
            ),
        },
        Command::Source { action } => {
            command_input::admit_source_action_or_block(action)?;
            source_bundle::cmd_source(
                action.clone(),
                &ctx.resolved_state_dir,
                &ctx.store,
                ctx.store_backend,
                &ctx.store_prefix,
                ctx.json,
            )
        }
        Command::Receipt { action } => {
            portable_receipt::cmd_receipt(action.clone(), &ctx.resolved_state_dir, &ctx.store_prefix, ctx.json)
        }
        Command::Remote { action } => {
            command_input::admit_remote_action(action);
            run_remote_command(ctx, action.clone())
        }
        Command::RemoteSecretWorker {
            manifest,
            profile,
            provider,
        } => remote_service_secrets::run_remote_secret_worker(manifest, profile, provider),
        _ => dispatch_tail_command(args, ctx),
    }
}

fn dispatch_tail_command(args: &Args, ctx: &RunContext) -> Result<(), RunError> {
    debug_assert!(ctx.store_prefix.starts_with('/'));
    debug_assert_eq!(ctx.json, args.json);
    match &args.command {
        Command::Artifact { action } => {
            artifact_cmd::cmd_artifact(action.clone(), &current_dir_or_error()?, &ctx.resolved_state_dir, ctx.json)
        }
        Command::Attest { action } => run_attest_command(ctx, action.clone()),
        Command::Import { action } => run_import_command(ctx, action.clone()),
        Command::Test { request } => test_cli::run(request, ctx),
        Command::Catalog(catalog_args) => catalog_cmd::run(catalog_args, &ctx.store),
        Command::EvalDaemon(eval_daemon_args) => eval_daemon_cmd::run(eval_daemon_args, ctx.json),
        Command::Profile { request } => profile_cli::run(request, crunch_store::StoreConfig {
            source_admission: ctx.store_source_admission(),
            ..crunch_store::StoreConfig::new(
                ctx.store_backend,
                ctx.resolved_state_dir.clone(),
                std::path::absolute(&ctx.store).map_err(|error| RunError::Internal(error.to_string()))?,
                ctx.store_prefix.clone(),
            )
            .with_base_state_dirs(ctx.base_state_dirs.clone())
        }),
        Command::CargoBuildBundle { action } => {
            let runtime = tokio::runtime::Runtime::new()
                .map_err(|error| RunError::Internal(format!("bundle runtime: {error}")))?;
            runtime.block_on(cargo_build_bundle_cmd::cmd_cargo_build_bundle(action.clone()))
        }
        Command::Filegen { action } => run_filegen_command(ctx, action.clone()),
        Command::Init
        | Command::Check { .. }
        | Command::Show
        | Command::Refresh { .. }
        | Command::ListStale { .. }
        | Command::Upgrade => run_project_command(ctx, &args.command),
        Command::SelfBuild { .. } => run_self_build_from_command(ctx, &args.command),
        Command::RustCache { action } => run_rust_cache_command(ctx, action),
        Command::RustPlan { .. } => run_rust_plan_command(ctx, &args.command),
        Command::Shell { name, jobs, .. } => {
            command_input::admit_shell_realization(name.as_deref(), *jobs)?;
            run_shell_from_command(ctx, &args.command)
        }
        Command::Develop { name, jobs, .. } => {
            command_input::admit_develop_realization(name.as_deref(), *jobs)?;
            run_develop_from_command(ctx, &args.command)
        }
        Command::Run { name, jobs, .. } => {
            command_input::admit_run_realization(name.as_deref(), *jobs)?;
            run_run_from_command(ctx, &args.command)
        }
        Command::Compat { command } => run_compat_command(ctx, command),
        Command::Direnv { command } => run_direnv_command(args, command),
        Command::NixpkgsIndex { command } => run_nixpkgs_index_command(ctx, command),
        Command::NixIndex { command } => run_nix_index_command(ctx, command),
        Command::MigrateFlake {
            output,
            name,
            dual_envrc,
            emit_flake_shim,
            force,
        } => run_migrate_flake_command(ctx, output.as_deref(), name.as_deref(), *dual_envrc, *emit_flake_shim, *force),
        Command::Onboard {
            dir,
            rosetta,
            apply,
            stage,
            force,
        } => {
            let target_dir = match dir {
                Some(path) => path.clone(),
                None => current_dir_or_error()?,
            };
            crate::nix_onramp_cmd::run_nix_onramp_command(crate::nix_onramp_cmd::OnboardRequest {
                dir: &target_dir,
                show_rosetta: *rosetta,
                apply: *apply,
                target_stage: *stage,
                force: *force,
                is_json: ctx.json,
            })
            .map(|_| ())
        }
        Command::FastDaemon {
            socket,
            substituter_port,
            peers,
            host,
        } => crate::fast_daemon_cmd::run_fast_daemon_with_options(
            socket.as_deref(),
            *substituter_port,
            peers.as_deref(),
            host.as_deref(),
        ),
        Command::Watch { action } => match action {
            WatchAction::Query { root, force_full: _ } => {
                let summary = crate::build_singularity_cmd::run_watch_query_cold(root)?;
                let line = serde_json::to_string(&summary)
                    .map_err(|err| RunError::Internal(format!("serializing watch query summary: {err}")))?;
                println!("{line}");
                Ok(())
            }
        },
        Command::Try { packages, command } => run_ux_try_command(ctx, packages, command),
        Command::Search { query, limit } => run_ux_search_command(ctx, query, *limit),
        Command::Add { packages, file, init } => {
            run_ux_manifest_pkg_command(ctx, crate::ux_packages::ManifestPkgOp::Add, packages, file.as_deref(), *init)
        }
        Command::Rm { packages, file } => run_ux_manifest_pkg_command(
            ctx,
            crate::ux_packages::ManifestPkgOp::Remove,
            packages,
            file.as_deref(),
            false,
        ),
        Command::Setup {
            apply,
            shell,
            omnibin,
            eval_daemon,
            nix_daemon,
            rust_cache,
            rebuild_index,
        } => run_ux_setup_command(
            ctx,
            *apply,
            shell.as_deref(),
            *omnibin,
            *eval_daemon,
            *nix_daemon,
            *rust_cache,
            *rebuild_index,
        ),
        Command::Status => run_ux_status_command(ctx),
        Command::Tree { path, depth } => run_ux_tree_command(ctx, path, *depth),
        Command::Diff { before, after } => run_ux_diff_command(ctx, before, after),
        Command::Mount { action } => run_ux_mount_command(ctx, action),
        Command::Serve { action } => run_ux_serve_command(ctx, action),
        Command::Share { path } => run_ux_share_command(ctx, path),
        Command::Pull {
            ticket,
            out,
            range,
            repeats,
        } => run_ux_pull_command(ctx, ticket, out, range.as_deref(), *repeats),
        Command::Elf { action } => run_ux_elf_command(ctx, action),
        Command::Dag { action } => match action {
            DagAction::Build { manifest, out_dir } => {
                let report = crate::polyglot_dag::execute_polyglot_dag_manifest_file(manifest, out_dir)?;
                if ctx.json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&report).map_err(|err| RunError::Internal(err.to_string()))?
                    );
                } else {
                    println!(
                        "dag build: executed={} cas_hits={} skipped_cutoff={} skipped_unchanged={} elapsed_ms={}",
                        report.executed_actions,
                        report.cas_hits,
                        report.skipped_via_early_cutoff,
                        report.skipped_unchanged,
                        report.elapsed_ms,
                    );
                }
                Ok(())
            }
        },
        Command::Blake3 { action } => match action {
            Blake3Action::Bench { size_mb, repeats, json } => {
                let report = crate::blake3_fast::run_all_blake3_benchmarks(*size_mb, *repeats)?;
                if ctx.json || *json {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&report).map_err(|err| RunError::Internal(err.to_string()))?
                    );
                } else {
                    println!(
                        "blake3 bench: file_hash={} MiB/s ({:.2}x), merkle_sync={:.1}x, merkle_dir={:.1}x, sha256_evict={:.2}x, chunk_cas={:.2}x",
                        report["file_hash"]["mmap_rayon_mibs"].as_f64().unwrap_or(0.0).round(),
                        report["file_hash"]["speedup_rayon_vs_serial"].as_f64().unwrap_or(0.0),
                        report["merkle_sync"]["wire_reduction_ratio"].as_f64().unwrap_or(0.0),
                        report["merkle_dir"]["speedup_inc_vs_cold"].as_f64().unwrap_or(0.0),
                        report["sha256_bridge"]["blake3_vs_sha256_speedup"].as_f64().unwrap_or(0.0),
                        report["chunk_cas"]["dedup_ratio"].as_f64().unwrap_or(0.0),
                    );
                }
                Ok(())
            }
        },
        Command::Completions { shell } => run_ux_completions_command(shell),
        Command::InternalComplete { kind, prefix, limit } => run_ux_internal_complete_command(kind, prefix, *limit),
        Command::Query {
            expr,
            workspace,
            graph,
            dot,
        } => run_ux_query_command(ctx, expr, workspace.as_deref(), graph.as_deref(), *dot),
        Command::Ide { action } => run_ux_ide_command(ctx, action),
        Command::TestCached {
            name,
            cache_dir,
            replay_dir,
            shards,
            retries,
            command,
        } => run_ux_test_cached_command(
            ctx,
            name.as_deref(),
            cache_dir.as_deref(),
            replay_dir.as_deref(),
            *shards,
            *retries,
            command,
        ),
        Command::Verify {
            binary,
            trusted_pubkeys,
            min_quorum,
            expected_sandbox_hash,
            expected_source_blake3,
        } => run_ux_verify_command(
            ctx,
            binary,
            trusted_pubkeys,
            *min_quorum,
            expected_sandbox_hash.as_deref(),
            expected_source_blake3.as_deref(),
        ),
        Command::Debug {
            bundle,
            work_dir,
            run,
            command,
        } => run_ux_debug_command(ctx, bundle, work_dir.as_deref(), *run, command),
        Command::Platform {
            audit_crate,
            service_manifest,
        } => run_ux_platform_command(ctx, audit_crate.as_deref(), service_manifest.as_deref()),
        Command::Daemon { socket, action } => run_ux_daemon_client_command(ctx, socket.as_deref(), action),
        Command::Adopt {
            source,
            kind,
            name,
            dest_store,
            hw_kind,
            hw_digest,
            signing_key_file,
            verify_only,
            trusted_pubkeys,
        } => run_ux_adopt_command(ctx, AdoptCliArgs {
            source,
            kind_str: kind,
            package_name: name.as_deref(),
            dest_store,
            hw_kind_str: hw_kind,
            hw_digest_opt: hw_digest.as_deref(),
            signing_key_file: signing_key_file.as_deref(),
            verify_only: *verify_only,
            trusted_pubkeys,
        }),
        Command::Plumbing => run_ux_plumbing_command(),
        _ => Err(RunError::Internal("unexpected command in tail dispatcher".to_string())),
    }
}

struct AdoptCliArgs<'a> {
    source: &'a Path,
    kind_str: &'a str,
    package_name: Option<&'a str>,
    dest_store: &'a Path,
    hw_kind_str: &'a str,
    hw_digest_opt: Option<&'a str>,
    signing_key_file: Option<&'a Path>,
    verify_only: bool,
    trusted_pubkeys: &'a [String],
}

fn run_ux_adopt_command(ctx: &RunContext, args: AdoptCliArgs<'_>) -> Result<(), RunError> {
    let AdoptCliArgs {
        source,
        kind_str,
        package_name,
        dest_store,
        hw_kind_str,
        hw_digest_opt,
        signing_key_file,
        verify_only,
        trusted_pubkeys,
    } = args;
    use crate::adopt::AdoptRequest;
    use crate::adopt::AdoptSourceKind;
    use crate::adopt::HwAttestationKind;
    use crate::adopt::SigningKey;
    use crate::adopt::VerifyingKey;
    use crate::adopt::adopt_artifact;
    use crate::adopt::verify_adopted_store_entry;

    let receipt = if verify_only {
        if trusted_pubkeys.is_empty() {
            return Err(RunError::Internal(
                "--verify-only requires at least one --trusted-pubkey <64-hex>".to_string(),
            ));
        }
        let mut keys = Vec::with_capacity(trusted_pubkeys.len());
        for hex_str in trusted_pubkeys {
            let trimmed = hex_str.trim();
            if trimmed.len() != 64 {
                return Err(RunError::Internal(format!(
                    "trusted pubkey must be 64 hex chars, got {} chars",
                    trimmed.len()
                )));
            }
            let mut arr = [0u8; 32];
            for (idx, chunk) in trimmed.as_bytes().chunks_exact(2).enumerate() {
                let s = std::str::from_utf8(chunk)
                    .map_err(|err| RunError::Internal(format!("trusted pubkey utf8 error: {err}")))?;
                arr[idx] = u8::from_str_radix(s, 16)
                    .map_err(|err| RunError::Internal(format!("trusted pubkey hex decode error: {err}")))?;
            }
            let vk = VerifyingKey::from_bytes(&arr)
                .map_err(|err| RunError::Internal(format!("invalid Ed25519 verifying key: {err}")))?;
            keys.push(vk);
        }
        verify_adopted_store_entry(source, &keys)?
    } else {
        let source_kind = match kind_str {
            "auto" => {
                if source.is_dir() {
                    AdoptSourceKind::NixStoreDir
                } else {
                    AdoptSourceKind::ElfBinary
                }
            }
            "elf-binary" => AdoptSourceKind::ElfBinary,
            "nix-store-dir" => AdoptSourceKind::NixStoreDir,
            "oci-layer-dir" => AdoptSourceKind::OciLayerDir,
            "cargo-target-binary" => AdoptSourceKind::CargoTargetBinary,
            other => {
                return Err(RunError::Internal(format!(
                    "unknown --kind {other:?}; expected auto|elf-binary|nix-store-dir|oci-layer-dir|cargo-target-binary"
                )));
            }
        };
        let hw_attestation_kind = match hw_kind_str {
            "tpm2" => HwAttestationKind::Tpm2,
            "apple_m1n1" => HwAttestationKind::AppleM1n1,
            "sw_ephemeral" => HwAttestationKind::SoftwareEphemeral,
            other => {
                return Err(RunError::Internal(format!(
                    "unknown --hw-kind {other:?}; expected tpm2|apple_m1n1|sw_ephemeral"
                )));
            }
        };
        let derived_hw_digest = hw_digest_opt.map(str::to_string).unwrap_or_else(|| {
            blake3::hash(format!("mantle-adopt:{}:{}", dest_store.display(), source.display()).as_bytes())
                .to_hex()
                .to_string()
        });
        let signing_key = if let Some(key_path) = signing_key_file {
            let raw = std::fs::read(key_path).map_err(|err| {
                RunError::Internal(format!("failed to read signing key {}: {err}", key_path.display()))
            })?;
            if raw.len() == 32 {
                let mut arr = [0u8; 32];
                arr.copy_from_slice(&raw);
                SigningKey::from_bytes(&arr)
            } else {
                let trimmed = std::str::from_utf8(&raw)
                    .map_err(|err| RunError::Internal(format!("signing key utf8 error: {err}")))?
                    .trim();
                if trimmed.len() != 64 {
                    return Err(RunError::Internal(
                        "signing key file must be 32 raw bytes or 64 hex chars".to_string(),
                    ));
                }
                let mut arr = [0u8; 32];
                for (idx, chunk) in trimmed.as_bytes().chunks_exact(2).enumerate() {
                    let s = std::str::from_utf8(chunk)
                        .map_err(|err| RunError::Internal(format!("signing key hex utf8: {err}")))?;
                    arr[idx] = u8::from_str_radix(s, 16)
                        .map_err(|err| RunError::Internal(format!("signing key hex decode: {err}")))?;
                }
                SigningKey::from_bytes(&arr)
            }
        } else {
            let seed = *blake3::hash(format!("mantle-adopt-ephemeral-key:{}", source.display()).as_bytes()).as_bytes();
            SigningKey::from_bytes(&seed)
        };
        let req = AdoptRequest {
            source_kind,
            source_path: source,
            package_name,
            dest_store,
            signing_key: &signing_key,
            hw_attestation_kind,
            hw_attestation_digest: &derived_hw_digest,
        };
        adopt_artifact(&req)?
    };

    if ctx.json {
        println!("{}", receipt.to_json_summary()?);
    } else {
        println!(
            "adopted {} -> {} (elf_verified={}, relocated={}, stamped={}, nix_refs={}, patchelf=0, readelf=0)",
            receipt.package_name(),
            receipt.store_entry_path().display(),
            receipt.elf_files_verified(),
            receipt.elf_files_relocated(),
            receipt.elf_executables_stamped(),
            receipt.nix_store_elf_refs_remaining(),
        );
    }
    Ok(())
}

fn current_nix_system_string() -> String {
    format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS)
}

fn run_ux_try_command(ctx: &RunContext, packages: &[String], command: &[String]) -> Result<(), RunError> {
    let system = current_nix_system_string();
    let index_path = crate::nix_index_db::default_nix_index_path(&system);
    let store_dirs = vec![
        PathBuf::from("/nix/store"),
        crate::nixpkgs_adhoc::default_user_store_dir(),
    ];
    let cmd_hint = command.first().map(String::as_str);
    let resolved: Vec<crate::ux_packages::ResolvedTryPackage> = packages
        .iter()
        .map(|spec| {
            crate::ux_packages::resolve_try_spec_with_command_hint(spec, cmd_hint, index_path.as_deref(), &store_dirs)
        })
        .collect();
    let resolved_store_paths: Vec<PathBuf> = resolved.iter().filter_map(|r| r.local_store_path.clone()).collect();
    if resolved_store_paths.len() == resolved.len() && !resolved_store_paths.is_empty() && !command.is_empty() {
        let mut path_entries: Vec<PathBuf> = Vec::with_capacity(resolved_store_paths.len() + 1);
        for store_path in &resolved_store_paths {
            let bin_dir = store_path.join("bin");
            if bin_dir.is_dir() {
                path_entries.push(bin_dir);
            } else {
                path_entries.push(store_path.clone());
            }
        }
        if let Some(existing) = std::env::var_os("PATH") {
            path_entries.extend(std::env::split_paths(&existing));
        }
        let joined_path = std::env::join_paths(&path_entries)
            .map_err(|err| RunError::Internal(format!("mantle try: joining PATH: {err}")))?;
        let status = std::process::Command::new(&command[0])
            .args(&command[1..])
            .env("PATH", joined_path)
            .status()
            .map_err(|err| RunError::Build(format!("mantle try: exec '{}': {err}", command[0])))?;
        return exit_if_nonzero(status.code().unwrap_or(1));
    }

    let (resolved_attrs, with_paths): (Vec<String>, Vec<PathBuf>) =
        if resolved_store_paths.len() == resolved.len() && !resolved_store_paths.is_empty() {
            (Vec::new(), resolved_store_paths)
        } else {
            (resolved.into_iter().map(|r| r.attr).collect(), Vec::new())
        };
    let empty_paths: Vec<PathBuf> = Vec::new();
    let empty_strings: Vec<String> = Vec::new();
    let cmd_os: Vec<OsString> = command.iter().map(OsString::from).collect();
    shell_cmd::cmd_shell(shell_cmd::ShellCommandRequest {
        name: None,
        packages: &resolved_attrs,
        import_paths: &empty_paths,
        jobs: None,
        signing_key: None,
        is_unsigned_trusted: false,
        command_argv: &cmd_os,
        run_script: None,
        with_paths: &with_paths,
        hook_execution: shell_cmd::HookExecutionMode::from(false),
        strict_hooks: shell_cmd::StrictHookMode::from(false),
        ignore_environment: false,
        keep_env: &empty_strings,
        print_env: None,
        direnv_hook: false,
        direnv_install: None,
        profile: None,
        from_flake_lock: None,
        from_nix_dev_env: None,
        from_foreign_drv: None,
        from_devenv: None,
        auto_discover: false,
        write_flake_lock: None,
        emit_crunch_ncl: false,
        output_dir: &ctx.store,
        state_dir: &ctx.resolved_state_dir,
        store_prefix: "/nix/store",
        backend: ctx.store_backend,
        is_verbose: ctx.verbose,
        source_admission: ctx.store_source_admission().as_ref(),
    })
}

fn run_ux_search_command(ctx: &RunContext, query: &str, limit: usize) -> Result<(), RunError> {
    use std::io::IsTerminal as _;
    let system = current_nix_system_string();
    let index_path = crate::nix_index_db::default_nix_index_path(&system);
    let store_dirs = vec![
        PathBuf::from("/nix/store"),
        crate::nixpkgs_adhoc::default_user_store_dir(),
    ];
    let hits = crate::ux_packages::search_packages(query, index_path.as_deref(), &store_dirs, limit)?;
    if ctx.json {
        let json = serde_json::to_string_pretty(&hits)
            .map_err(|err| RunError::Internal(format!("serializing search hits: {err}")))?;
        println!("{json}");
    } else {
        println!("{}", crate::ux_packages::render_search_results(&hits, query, std::io::stdout().is_terminal()));
    }
    Ok(())
}

fn run_ux_manifest_pkg_command(
    ctx: &RunContext,
    op: crate::ux_packages::ManifestPkgOp,
    packages: &[String],
    file: Option<&Path>,
    create_if_missing: bool,
) -> Result<(), RunError> {
    let cwd =
        std::env::current_dir().map_err(|err| RunError::Internal(format!("resolving current directory: {err}")))?;
    let manifest_path = match file {
        Some(path) => path.to_path_buf(),
        None => crate::ux_packages::discover_project_manifest(&cwd).unwrap_or_else(|| cwd.join("mantle.ncl")),
    };
    let report = crate::ux_packages::edit_manifest_packages(&manifest_path, op, packages, create_if_missing)?;
    if ctx.json {
        let json = serde_json::to_string_pretty(&report)
            .map_err(|err| RunError::Internal(format!("serializing manifest edit report: {err}")))?;
        println!("{json}");
    } else {
        println!(
            "updated {} (added={}, removed={}, unchanged={}, total={})",
            report.manifest_path.display(),
            report.added.len(),
            report.removed.len(),
            report.unchanged.len(),
            report.packages.len(),
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_ux_setup_command(
    ctx: &RunContext,
    apply: bool,
    shell: Option<&str>,
    enable_omnibin: bool,
    enable_eval_daemon: bool,
    enable_nix_daemon: bool,
    enable_rust_cache: bool,
    rebuild_index: bool,
) -> Result<(), RunError> {
    use std::io::IsTerminal as _;
    let opts = crate::ux_setup_status::SetupOptions {
        apply,
        shell: shell.map(ToString::to_string),
        enable_omnibin,
        enable_eval_daemon,
        enable_nix_daemon,
        enable_rust_cache,
        rebuild_index,
        home_override: None,
        mantle_bin: std::env::current_exe().ok(),
    };
    let report = crate::ux_setup_status::run_setup(&opts)?;
    if ctx.json {
        let json = serde_json::to_string_pretty(&report)
            .map_err(|err| RunError::Internal(format!("serializing setup report: {err}")))?;
        println!("{json}");
    } else {
        println!("{}", crate::ux_setup_status::render_setup_report(&report, std::io::stdout().is_terminal()));
    }
    Ok(())
}

fn run_ux_status_command(ctx: &RunContext) -> Result<(), RunError> {
    use std::io::IsTerminal as _;
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let report = crate::ux_setup_status::collect_status_report(&cwd, &ctx.resolved_state_dir, &ctx.store_prefix);
    if ctx.json {
        let json = serde_json::to_string_pretty(&report)
            .map_err(|err| RunError::Internal(format!("serializing status report: {err}")))?;
        println!("{json}");
    } else {
        println!("{}", crate::ux_setup_status::render_status_dashboard(&report, std::io::stdout().is_terminal()));
    }
    Ok(())
}

fn run_ux_tree_command(ctx: &RunContext, path: &Path, depth: usize) -> Result<(), RunError> {
    use std::io::IsTerminal as _;
    let report = crate::ux_packages::build_closure_tree(path, depth)?;
    if ctx.json {
        let json = serde_json::to_string_pretty(&report)
            .map_err(|err| RunError::Internal(format!("serializing closure tree: {err}")))?;
        println!("{json}");
    } else {
        println!("{}", crate::ux_packages::render_closure_tree(&report, std::io::stdout().is_terminal()));
    }
    Ok(())
}

fn run_ux_diff_command(ctx: &RunContext, before: &Path, after: &Path) -> Result<(), RunError> {
    use std::io::IsTerminal as _;
    let report = crate::ux_packages::diff_closure_paths(before, after)?;
    if ctx.json {
        let json = serde_json::to_string_pretty(&report)
            .map_err(|err| RunError::Internal(format!("serializing closure diff: {err}")))?;
        println!("{json}");
    } else {
        println!("{}", crate::ux_packages::render_closure_diff(&report, std::io::stdout().is_terminal()));
    }
    Ok(())
}

fn run_ux_mount_command(ctx: &RunContext, action: &MountAction) -> Result<(), RunError> {
    let store_action = match action {
        MountAction::Store {
            mountpoint,
            substituters,
            trusted_public_keys,
            threads,
            prefetch_background,
            store_paths,
        } => StoreAction::LazyMount {
            mountpoint: mountpoint.clone(),
            substituters: substituters.clone(),
            trusted_public_keys: trusted_public_keys.clone(),
            threads: *threads,
            prefetch_background: *prefetch_background,
            store_paths: store_paths.clone(),
        },
        MountAction::Omnibin {
            mountpoint,
            index,
            mantle_bin,
            store_prefix,
            threads,
        } => StoreAction::OmnibinMount {
            mountpoint: mountpoint.clone(),
            index: index.clone(),
            mantle_bin: mantle_bin.clone(),
            store_prefix: store_prefix.clone(),
            threads: *threads,
        },
        MountAction::Virtual {
            manifest,
            mountpoint,
            cache_dir,
            threads,
        } => {
            return run_ux_mount_virtual_command(ctx, manifest, mountpoint, cache_dir.as_deref(), *threads);
        }
        MountAction::BaoRange {
            manifest,
            mountpoint,
            threads,
        } => {
            return run_ux_mount_bao_range_command(ctx, manifest, mountpoint, *threads);
        }
    };
    store_cmd::cmd_store(
        store_action,
        &ctx.store,
        &ctx.resolved_state_dir,
        ctx.store_backend,
        &ctx.store_prefix,
        &ctx.base_state_dirs,
        ctx.store_source_admission().as_ref(),
        ctx.json,
    )
}

fn run_ux_serve_command(ctx: &RunContext, action: &ServeAction) -> Result<(), RunError> {
    match action {
        ServeAction::Eval(eval_args) => eval_daemon_cmd::run(eval_args, ctx.json),
        ServeAction::Cache {
            bind,
            signing_key,
            priority,
        } => store_cmd::cmd_store(
            StoreAction::ServeNixCache {
                bind: *bind,
                priority: *priority,
                compression: "zstd".to_string(),
                signing_key: signing_key.clone(),
                allow_upload: false,
                upload_bearer_token: None,
                log_dir: None,
                realisations_dir: None,
            },
            &ctx.store,
            &ctx.resolved_state_dir,
            ctx.store_backend,
            &ctx.store_prefix,
            &ctx.base_state_dirs,
            ctx.store_source_admission().as_ref(),
            ctx.json,
        ),
        ServeAction::Grpc {
            bind,
            quorum_threshold,
            quorum_peers,
            offload_mode,
        } => store_cmd::cmd_store(
            StoreAction::ServeGrpc {
                bind: *bind,
                host_store: Some(ctx.store.clone()),
                substituters: Vec::new(),
                trusted_public_keys: Vec::new(),
                trusted: true,
                build_logs_dir: None,
                emit_systemd_user: false,
                quorum_threshold: *quorum_threshold,
                quorum_peers: quorum_peers.clone(),
                offload_mode: *offload_mode,
                peer_timeout_secs: 120,
            },
            &ctx.store,
            &ctx.resolved_state_dir,
            ctx.store_backend,
            &ctx.store_prefix,
            &ctx.base_state_dirs,
            ctx.store_source_admission().as_ref(),
            ctx.json,
        ),
        ServeAction::NixDaemon {
            socket,
            quorum_threshold,
            quorum_peers,
            offload_mode,
        } => store_cmd::cmd_store(
            StoreAction::ServeNixDaemon {
                socket: socket.clone(),
                host_store: Some(PathBuf::from("/nix/store")),
                substituters: Vec::new(),
                trusted_public_keys: Vec::new(),
                trusted: true,
                build_logs_dir: None,
                quorum_threshold: *quorum_threshold,
                quorum_peers: quorum_peers.clone(),
                offload_mode: *offload_mode,
                peer_timeout_secs: 120,
            },
            &ctx.store,
            &ctx.resolved_state_dir,
            ctx.store_backend,
            &ctx.store_prefix,
            &ctx.base_state_dirs,
            ctx.store_source_admission().as_ref(),
            ctx.json,
        ),
        ServeAction::Mesh {
            bind_port,
            fleet_config,
            secret_key,
        } => run_ux_serve_mesh(ctx, *bind_port, fleet_config, secret_key.as_deref()),
        ServeAction::Daemon {
            socket,
            emit_systemd_user,
        } => run_ux_serve_daemon(ctx, socket.as_deref(), *emit_systemd_user),
    }
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::SignalKind;
        use tokio::signal::unix::signal;
        match signal(SignalKind::terminate()) {
            Ok(mut sigterm) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = sigterm.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn run_ux_serve_mesh(
    ctx: &RunContext,
    bind_port: Option<u16>,
    fleet_config: &Path,
    secret_key_path: Option<&Path>,
) -> Result<(), RunError> {
    let secret_key = mantle_iroh_mesh::load_or_generate_secret_key(secret_key_path)
        .map_err(|err| RunError::Internal(err.to_string()))?;

    let (policy, fleet_source) = if fleet_config.is_file() {
        let raw = std::fs::read_to_string(fleet_config).map_err(|err| {
            RunError::Internal(format!("failed to read fleet config {}: {err}", fleet_config.display()))
        })?;
        let policy = mantle_iroh_mesh::store_mesh::StoreMeshPeerPolicy::from_fleet_json(&raw)
            .map_err(|err| RunError::Internal(err.to_string()))?;
        (policy, fleet_config.display().to_string())
    } else {
        let policy = mantle_iroh_mesh::store_mesh::StoreMeshPeerPolicy::from_endpoint_ids([secret_key.public()])
            .map_err(|err| RunError::Internal(err.to_string()))?;
        (policy, "self-only (fleet config absent)".to_string())
    };

    let config = mantle_iroh_mesh::UnifiedMeshConfig {
        bind_port,
        store_config: mantle_iroh_mesh::store_mesh::StoreMeshConfig::default(),
    };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|err| RunError::Internal(format!("failed to start tokio runtime: {err}")))?;

    rt.block_on(async move {
        let node = mantle_iroh_mesh::UnifiedMeshNode::bind_with_secret_key(secret_key, config, policy)
            .await
            .map_err(|err| RunError::Internal(err.to_string()))?;

        let endpoint_id = node.endpoint_id().to_string();
        let allowed_peers = node.policy().allowed_peers().len();
        let alpns = [
            std::str::from_utf8(mantle_iroh_mesh::store_mesh::STORE_BLOBS_ALPN).unwrap_or("/onix/store-blobs/1"),
            std::str::from_utf8(mantle_iroh_mesh::store_mesh::STORE_LOOKUP_ALPN).unwrap_or("/onix/store-lookup/1"),
            mantle_iroh_mesh::store_mesh::STORE_HAVE_SCHEMA,
            std::str::from_utf8(mantle_iroh_mesh::eval_cache_mesh::EVAL_CACHE_ALPN).unwrap_or("/onix/eval-cache/1"),
            std::str::from_utf8(mantle_iroh_mesh::remote_build_mesh::REMOTE_BUILD_ALPN)
                .unwrap_or("/onix/mantle-remote-build/1"),
            std::str::from_utf8(mantle_iroh_mesh::rust_cache_mesh::RUST_CACHE_MESH_ALPN)
                .unwrap_or("/onix/rust-cache/1"),
        ];

        if ctx.json {
            let payload = serde_json::json!({
                "status": "listening",
                "endpoint_id": endpoint_id,
                "allowed_peers": allowed_peers,
                "fleet_config": fleet_source,
                "alpns": alpns,
            });
            println!("{}", serde_json::to_string_pretty(&payload).map_err(|err| RunError::Internal(err.to_string()))?);
        } else {
            println!("mantle serve mesh listening");
            println!("  endpoint_id:   {endpoint_id}");
            println!("  fleet_config:  {fleet_source} ({allowed_peers} allowlisted peers)");
            println!("  protocols:     {}", alpns.join(", "));
            println!("  press Ctrl-C or send SIGTERM to stop");
        }

        wait_for_shutdown_signal().await;
        node.shutdown().await;
        Ok(())
    })
}

fn run_ux_share_command(ctx: &RunContext, path: &Path) -> Result<(), RunError> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|err| RunError::Internal(format!("failed to start tokio runtime: {err}")))?;

    rt.block_on(async move {
        let handle = mantle_iroh_mesh::start_sharing_file_ticket(path)
            .await
            .map_err(|err| RunError::Internal(err.to_string()))?;

        if ctx.json {
            let payload = serde_json::json!({
                "ticket": handle.ticket,
                "hash_hex": handle.hash_hex,
                "bytes": handle.bytes,
                "endpoint_id": handle.endpoint_id,
                "path": path,
            });
            println!("{}", serde_json::to_string_pretty(&payload).map_err(|err| RunError::Internal(err.to_string()))?);
        } else {
            println!("{}", handle.ticket);
            eprintln!(
                "sharing {} ({} bytes, blake3:{}) — press Ctrl-C to stop",
                path.display(),
                handle.bytes,
                handle.hash_hex
            );
        }

        wait_for_shutdown_signal().await;
        handle.shutdown().await;
        Ok(())
    })
}

fn parse_pull_byte_range(spec: &str) -> Result<(u64, usize), RunError> {
    let Some((offset_str, len_str)) = spec.split_once(':') else {
        return Err(RunError::Internal(format!(
            "invalid --range '{spec}': expected <offset>:<len> (e.g. 182538240:4096)"
        )));
    };
    if len_str.contains(':') {
        return Err(RunError::Internal(format!("invalid --range '{spec}': expected <offset>:<len>")));
    }
    let offset = offset_str
        .trim()
        .parse::<u64>()
        .map_err(|err| RunError::Internal(format!("invalid --range offset '{offset_str}': {err}")))?;
    let len = len_str
        .trim()
        .parse::<usize>()
        .map_err(|err| RunError::Internal(format!("invalid --range len '{len_str}': {err}")))?;
    if len == 0 {
        return Err(RunError::Internal("invalid --range: length must be greater than 0".to_string()));
    }
    Ok((offset, len))
}

fn median_f64(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let mid = sorted.len() / 2;
    if sorted.len() & 1 == 1 {
        sorted[mid]
    } else {
        (sorted[mid - 1] + sorted[mid]) / 2.0
    }
}

fn write_pull_bytes_atomic(out: &Path, data: &[u8]) -> Result<(), RunError> {
    use std::io::Write as _;
    use std::sync::atomic::AtomicU64;
    use std::sync::atomic::Ordering;

    static PULL_RANGE_NONCE: AtomicU64 = AtomicU64::new(0);

    let parent = out.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)
        .map_err(|err| RunError::Internal(format!("failed to create directory {}: {err}", parent.display())))?;

    let file_name = out.file_name().and_then(|n| n.to_str()).unwrap_or("mantle-pull-range");
    let pid = std::process::id();

    let (temp_path, mut temp_file) = loop {
        let nonce = PULL_RANGE_NONCE.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".{file_name}.mantle-pull-range.{pid}.{nonce}.tmp"));
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&candidate) {
            Ok(file) => break (candidate, file),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(RunError::Internal(format!("failed to create temp file {}: {err}", candidate.display())));
            }
        }
    };

    if let Err(err) = temp_file.write_all(data).and_then(|()| temp_file.sync_all()) {
        drop(temp_file);
        let _ = std::fs::remove_file(&temp_path);
        return Err(RunError::Internal(format!("failed to write temp file {}: {err}", temp_path.display())));
    }
    drop(temp_file);

    if let Err(err) = std::fs::rename(&temp_path, out) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(RunError::Internal(format!(
            "failed to rename {} to {}: {err}",
            temp_path.display(),
            out.display()
        )));
    }
    Ok(())
}

fn run_ux_pull_command(
    ctx: &RunContext,
    ticket: &str,
    out: &Path,
    range: Option<&str>,
    repeats: usize,
) -> Result<(), RunError> {
    if repeats == 0 {
        return Err(RunError::Internal("--repeats must be >= 1".to_string()));
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|err| RunError::Internal(format!("failed to start tokio runtime: {err}")))?;

    if let Some(range_spec) = range {
        use sha2::Digest as _;

        let (offset, len) = parse_pull_byte_range(range_spec)?;
        let parsed_ticket = mantle_iroh_mesh::bao_range_stream::parse_raw_blob_ticket(ticket)
            .map_err(|err| RunError::Internal(err.to_string()))?;

        let (endpoint_bind_ms, samples_ms, last_res) = rt.block_on(async {
            let bind_started = std::time::Instant::now();
            let endpoint = mantle_iroh_mesh::bao_range_stream::bind_range_client_endpoint(true, false)
                .await
                .map_err(|err| RunError::Internal(err.to_string()))?;
            let endpoint_bind_ms = bind_started.elapsed().as_secs_f64() * 1000.0;

            let mut samples_ms = Vec::with_capacity(repeats);
            let mut last_res = None;
            for _ in 0..repeats {
                let sample_started = std::time::Instant::now();
                let res = mantle_iroh_mesh::bao_range_stream::fetch_bao_verified_byte_range_with_endpoint(
                    &endpoint,
                    &parsed_ticket,
                    offset,
                    len,
                )
                .await;
                let elapsed_ms = sample_started.elapsed().as_secs_f64() * 1000.0;
                match res {
                    Ok(fetched) => {
                        samples_ms.push(elapsed_ms);
                        last_res = Some(fetched);
                    }
                    Err(err) => {
                        endpoint.close().await;
                        return Err(RunError::Internal(err.to_string()));
                    }
                }
            }
            endpoint.close().await;

            let last_res = last_res.ok_or_else(|| RunError::Internal("no range fetch samples recorded".to_string()))?;
            Ok::<_, RunError>((endpoint_bind_ms, samples_ms, last_res))
        })?;

        write_pull_bytes_atomic(out, &last_res.bytes)?;

        let cold_fetch_ms = samples_ms[0];
        let warm_samples_ms = if samples_ms.len() > 1 {
            samples_ms[1..].to_vec()
        } else {
            vec![cold_fetch_ms]
        };
        let warm_p50_ms = median_f64(&warm_samples_ms);
        let wire_bytes = last_res.bao_verified_bytes_transferred;
        let blake3_hex = blake3::hash(&last_res.bytes).to_hex().to_string();
        let sha256_hex = data_encoding::HEXLOWER.encode(&sha2::Sha256::digest(&last_res.bytes));

        if ctx.json {
            let payload = serde_json::json!({
                "ticket": ticket,
                "out": out,
                "offset": offset,
                "len": last_res.bytes.len(),
                "wire_bytes": wire_bytes,
                "verified": true,
                "endpoint_bind_ms": endpoint_bind_ms,
                "cold_fetch_ms": cold_fetch_ms,
                "warm_samples_ms": warm_samples_ms,
                "warm_p50_ms": warm_p50_ms,
                "blake3": blake3_hex,
                "sha256": sha256_hex,
            });
            println!("{}", serde_json::to_string_pretty(&payload).map_err(|err| RunError::Internal(err.to_string()))?);
        } else {
            println!(
                "pulled range {}:{} -> {} ({} bytes verified, {} wire bytes, bind={:.2}ms, cold={:.2}ms, warm_p50={:.2}ms, blake3:{})",
                offset,
                last_res.bytes.len(),
                out.display(),
                last_res.bytes.len(),
                wire_bytes,
                endpoint_bind_ms,
                cold_fetch_ms,
                warm_p50_ms,
                blake3_hex
            );
        }
        return Ok(());
    }

    if repeats == 1 {
        let report = rt
            .block_on(mantle_iroh_mesh::pull_blob_ticket_to_file(ticket, out))
            .map_err(|err| RunError::Internal(err.to_string()))?;

        if ctx.json {
            println!("{}", serde_json::to_string_pretty(&report).map_err(|err| RunError::Internal(err.to_string()))?);
        } else {
            println!(
                "pulled {} ({} bytes, blake3:{}) from {}",
                report.out_path.display(),
                report.bytes,
                report.hash_hex,
                report.endpoint_id
            );
        }
        return Ok(());
    }

    let parsed_ticket = mantle_iroh_mesh::bao_range_stream::parse_raw_blob_ticket(ticket)
        .map_err(|err| RunError::Internal(err.to_string()))?;
    let has_direct_addrs = parsed_ticket.addr().ip_addrs().next().is_some();
    let (samples_ms, report) = rt.block_on(async {
        let endpoint = mantle_iroh_mesh::ticket_share::bind_fast_pull_endpoint(!has_direct_addrs)
            .await
            .map_err(|err| RunError::Internal(err.to_string()))?;
        let mut samples_ms = Vec::with_capacity(repeats);
        let mut last_report = None;
        for _ in 0..repeats {
            let started = std::time::Instant::now();
            let res = mantle_iroh_mesh::ticket_share::pull_file_with_endpoint(&endpoint, &parsed_ticket, out)
                .await
                .map_err(|err| RunError::Internal(err.to_string()))?;
            samples_ms.push(started.elapsed().as_secs_f64() * 1000.0);
            last_report = Some(res);
        }
        endpoint.close().await;
        let report = last_report.ok_or_else(|| RunError::Internal("no pull samples recorded".to_string()))?;
        Ok::<_, RunError>((samples_ms, report))
    })?;

    if ctx.json {
        let payload = serde_json::json!({
            "hash_hex": report.hash_hex,
            "bytes": report.bytes,
            "endpoint_id": report.endpoint_id,
            "out_path": report.out_path,
            "samples_ms": samples_ms,
        });
        println!("{}", serde_json::to_string_pretty(&payload).map_err(|err| RunError::Internal(err.to_string()))?);
    } else {
        println!(
            "pulled {} ({} bytes, blake3:{}, {} repeats, p50={:.2}ms) from {}",
            report.out_path.display(),
            report.bytes,
            report.hash_hex,
            repeats,
            median_f64(&samples_ms),
            report.endpoint_id
        );
    }
    Ok(())
}

fn run_ux_elf_command(ctx: &RunContext, action: &ElfAction) -> Result<(), RunError> {
    let store_action = match action {
        ElfAction::Shrinkwrap {
            elf_path,
            store_prefix,
            storeld,
            out_asm,
            out_c_loader,
            arch,
            origin_relative,
            stamp_binary,
        } => {
            if out_asm.is_some() || out_c_loader.is_some() {
                if !*storeld {
                    return Err(RunError::Build("--out-asm / --out-c-loader require --storeld".to_string()));
                }
                let (Some(asm_path), Some(loader_path)) = (out_asm, out_c_loader) else {
                    return Err(RunError::Build("--out-asm and --out-c-loader must be provided together".to_string()));
                };
                let plan = crate::elf_shrinkwrap::inspect_and_plan_shrinkwrap_file(elf_path, store_prefix)?;
                let table = crate::elf_shrinkwrap::build_storeld_table_for_elf64(elf_path, store_prefix)?;
                let opts = crate::storeld_codegen::StoreldEmitOptions {
                    arch: arch.unwrap_or_else(crate::storeld_codegen::host_elf64_arch),
                    origin_relative: *origin_relative,
                    origin_base_dir: elf_path.parent().map(Path::to_path_buf),
                    out_asm: asm_path.clone(),
                    out_c_loader: loader_path.clone(),
                    stamp_binary: stamp_binary.clone(),
                };
                let emit_report = crate::storeld_codegen::emit_storeld_table(&table, &opts)?;
                if ctx.json {
                    let payload = serde_json::json!({
                        "shrinkwrap": plan,
                        "storeld": table,
                        "storeld_emit": emit_report,
                    });
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&payload).map_err(|err| RunError::Internal(err.to_string()))?
                    );
                } else {
                    println!(
                        "elf={} storeld_emit arch={} libraries={} base_slots={} symbols={} asm={} loader={}",
                        plan.elf_path.display(),
                        emit_report.arch.as_str(),
                        emit_report.library_count,
                        emit_report.base_pointer_slots,
                        emit_report.symbol_count,
                        emit_report.out_asm.display(),
                        emit_report.out_c_loader.display(),
                    );
                }
                return Ok(());
            }
            StoreAction::ElfShrinkwrap {
                elf_path: elf_path.clone(),
                store_prefix: store_prefix.clone(),
                storeld: *storeld,
            }
        }
        ElfAction::MakeRelocatable {
            mode,
            dest_store,
            origin_up,
            dir,
            out,
            path,
        } => {
            let relocate_mode = match mode.as_str() {
                "origin" => crate::elf_relocate::RelocateMode::Origin {
                    origin_up_depth: *origin_up,
                },
                "prefix" => crate::elf_relocate::RelocateMode::Prefix {
                    dest_store: dest_store.clone(),
                },
                other => {
                    return Err(RunError::Build(format!(
                        "unsupported --mode '{other}' (expected 'origin' or 'prefix')"
                    )));
                }
            };
            let receipt = crate::elf_relocate::relocate_cli_target(
                path.as_deref(),
                dir.as_deref(),
                out.as_deref(),
                &relocate_mode,
            )?;
            if ctx.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&receipt).map_err(|err| RunError::Internal(err.to_string()))?
                );
            } else {
                println!(
                    "schema={} mode={} processed={} relocated={} skipped_non_elf={} target={}",
                    receipt.schema,
                    receipt.mode,
                    receipt.processed_files,
                    receipt.relocated_files,
                    receipt.skipped_non_elf,
                    receipt.target.display(),
                );
            }
            return Ok(());
        }
        ElfAction::StoreldEmit {
            libs,
            elf_binary,
            store_prefix,
            arch,
            origin_relative,
            origin_base_dir,
            out_asm,
            out_c_loader,
            stamp_binary,
        } => {
            let opts = crate::storeld_codegen::StoreldEmitOptions {
                arch: arch.unwrap_or_else(crate::storeld_codegen::host_elf64_arch),
                origin_relative: *origin_relative,
                origin_base_dir: origin_base_dir.clone(),
                out_asm: out_asm.clone(),
                out_c_loader: out_c_loader.clone(),
                stamp_binary: stamp_binary.clone(),
            };
            let report =
                crate::storeld_codegen::emit_storeld_from_inputs(libs, elf_binary.as_deref(), store_prefix, &opts)?;
            if ctx.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).map_err(|err| RunError::Internal(err.to_string()))?
                );
            } else {
                println!(
                    "schema={} arch={} libraries={} base_slots={} symbols={} got_slots=0 dlsym_calls=0 asm={} loader={}",
                    report.schema,
                    report.arch.as_str(),
                    report.library_count,
                    report.base_pointer_slots,
                    report.symbol_count,
                    report.out_asm.display(),
                    report.out_c_loader.display(),
                );
            }
            return Ok(());
        }
        ElfAction::StoreldBench {
            libs,
            arch,
            store_prefix,
            synthetic_libs,
            symbols_per_lib,
            iterations,
            run_live,
        } => {
            let report = crate::storeld_codegen::run_storeld_bench(
                libs,
                arch.unwrap_or_else(crate::storeld_codegen::host_elf64_arch),
                store_prefix,
                *synthetic_libs,
                *symbols_per_lib,
                *iterations,
                *run_live,
            )?;
            if ctx.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).map_err(|err| RunError::Internal(err.to_string()))?
                );
            } else {
                println!(
                    "schema={} arch={} libraries={} base_slots={} symbols={} codegen_us={}",
                    report.schema,
                    report.arch.as_str(),
                    report.library_count,
                    report.base_pointer_slots,
                    report.symbol_count,
                    report.codegen_elapsed_us,
                );
                if let Some(live) = &report.live_run {
                    println!(
                        "  live iterations={} checksum={} storeld_us={} baseline_us={} speedup={:.2}x",
                        live.iterations,
                        live.storeld_checksum,
                        live.storeld_exec_us,
                        live.baseline_exec_us,
                        live.speedup_ratio,
                    );
                }
            }
            return Ok(());
        }
        ElfAction::StampProvenance {
            elf_path,
            out,
            store_path,
            hw_kind,
            hw_digest,
            signing_key_file,
            origin_relocatable,
        } => {
            use ed25519_dalek::SigningKey;

            use crate::elf_provenance::HwAttestationKind;
            use crate::elf_provenance::StampProvenanceRequest;
            use crate::elf_provenance::stamp_elf_provenance;
            let raw_bytes = std::fs::read(elf_path)
                .map_err(|err| RunError::Internal(format!("failed to read {}: {err}", elf_path.display())))?;
            let hw_attestation_kind = match hw_kind.as_str() {
                "tpm2" => HwAttestationKind::Tpm2,
                "apple_m1n1" => HwAttestationKind::AppleM1n1,
                _ => HwAttestationKind::SoftwareEphemeral,
            };
            let hw_attestation_digest =
                hw_digest.clone().unwrap_or_else(|| blake3::hash(store_path.as_bytes()).to_hex().to_string());
            let signing_key = if let Some(key_path) = signing_key_file {
                let raw = std::fs::read(key_path).map_err(|err| {
                    RunError::Internal(format!("failed to read signing key {}: {err}", key_path.display()))
                })?;
                if raw.len() == 32 {
                    let mut arr = [0u8; 32];
                    arr.copy_from_slice(&raw);
                    SigningKey::from_bytes(&arr)
                } else {
                    let trimmed = std::str::from_utf8(&raw)
                        .map_err(|err| RunError::Internal(format!("signing key utf8 error: {err}")))?
                        .trim();
                    if trimmed.len() != 64 {
                        return Err(RunError::Internal(
                            "signing key file must be 32 raw bytes or 64 hex chars".to_string(),
                        ));
                    }
                    let mut arr = [0u8; 32];
                    for (idx, chunk) in trimmed.as_bytes().chunks_exact(2).enumerate() {
                        let s = std::str::from_utf8(chunk)
                            .map_err(|err| RunError::Internal(format!("signing key hex utf8: {err}")))?;
                        arr[idx] = u8::from_str_radix(s, 16)
                            .map_err(|err| RunError::Internal(format!("signing key hex decode: {err}")))?;
                    }
                    SigningKey::from_bytes(&arr)
                }
            } else {
                let seed = *blake3::hash(format!("mantle-ephemeral-provenance-key:{store_path}").as_bytes()).as_bytes();
                SigningKey::from_bytes(&seed)
            };
            let req = StampProvenanceRequest {
                signing_key: &signing_key,
                hw_attestation_kind,
                hw_attestation_digest: &hw_attestation_digest,
                store_path,
                origin_relocatable: *origin_relocatable,
            };
            let (stamped_bytes, verified) = stamp_elf_provenance(&raw_bytes, &req)
                .map_err(|err| RunError::Internal(format!("stamp-provenance failed: {err}")))?;
            let target_out = out.as_deref().unwrap_or(elf_path.as_path());
            let tmp_out = target_out.with_extension("mantle-prov.tmp");
            std::fs::write(&tmp_out, &stamped_bytes)
                .map_err(|err| RunError::Internal(format!("failed to write {}: {err}", tmp_out.display())))?;
            if let Ok(meta) = std::fs::metadata(elf_path) {
                let _ = std::fs::set_permissions(&tmp_out, meta.permissions());
            }
            std::fs::rename(&tmp_out, target_out)
                .map_err(|err| RunError::Internal(format!("failed to rename {}: {err}", target_out.display())))?;
            if ctx.json {
                let payload = serde_json::json!({
                    "schema": verified.note().schema,
                    "path": target_out.display().to_string(),
                    "arch": verified.arch().as_str(),
                    "code_size_bytes": verified.code_size_bytes(),
                    "stamped_size_bytes": verified.stamped_size_bytes(),
                    "blake3_code_digest": verified.note().blake3_code_digest,
                    "signer_pubkey_hex": verified.note().signer_pubkey_hex,
                    "hw_attestation_kind": verified.note().hw_attestation_kind.as_str(),
                    "hw_attestation_digest": verified.note().hw_attestation_digest,
                    "store_path": verified.note().store_path,
                    "origin_relocatable": verified.note().origin_relocatable,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).map_err(|err| RunError::Internal(err.to_string()))?
                );
            } else {
                println!(
                    "stamped={} arch={} blake3={} signer={} hw={}",
                    target_out.display(),
                    verified.arch().as_str(),
                    verified.note().blake3_code_digest,
                    verified.note().signer_pubkey_hex,
                    verified.note().hw_attestation_kind.as_str(),
                );
            }
            return Ok(());
        }
        ElfAction::VerifyProvenance {
            elf_path,
            trusted_pubkeys,
        } => {
            use ed25519_dalek::VerifyingKey;

            use crate::elf_provenance::verify_elf_provenance;
            let raw_bytes = std::fs::read(elf_path)
                .map_err(|err| RunError::Internal(format!("failed to read {}: {err}", elf_path.display())))?;
            let mut keys = Vec::with_capacity(trusted_pubkeys.len());
            for hex_key in trusted_pubkeys {
                let trimmed = hex_key.trim();
                if trimmed.len() != 64 {
                    return Err(RunError::Internal(format!(
                        "trusted pubkey must be 64 lowercase hex chars, got len={}",
                        trimmed.len()
                    )));
                }
                let mut arr = [0u8; 32];
                for (idx, chunk) in trimmed.as_bytes().chunks_exact(2).enumerate() {
                    let s =
                        std::str::from_utf8(chunk).map_err(|err| RunError::Internal(format!("pubkey utf8: {err}")))?;
                    arr[idx] = u8::from_str_radix(s, 16)
                        .map_err(|err| RunError::Internal(format!("pubkey hex decode: {err}")))?;
                }
                let vk = VerifyingKey::from_bytes(&arr)
                    .map_err(|err| RunError::Internal(format!("invalid Ed25519 verifying key: {err}")))?;
                keys.push(vk);
            }
            let verified = verify_elf_provenance(&raw_bytes, &keys)
                .map_err(|err| RunError::Internal(format!("verify-provenance failed: {err}")))?;
            if ctx.json {
                let payload = serde_json::json!({
                    "verified": true,
                    "schema": verified.note().schema,
                    "arch": verified.arch().as_str(),
                    "blake3_code_digest": verified.note().blake3_code_digest,
                    "signer_pubkey_hex": verified.note().signer_pubkey_hex,
                    "hw_attestation_kind": verified.note().hw_attestation_kind.as_str(),
                    "hw_attestation_digest": verified.note().hw_attestation_digest,
                    "store_path": verified.note().store_path,
                    "origin_relocatable": verified.note().origin_relocatable,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).map_err(|err| RunError::Internal(err.to_string()))?
                );
            } else {
                println!(
                    "verified=true arch={} blake3={} signer={} hw={}",
                    verified.arch().as_str(),
                    verified.note().blake3_code_digest,
                    verified.note().signer_pubkey_hex,
                    verified.note().hw_attestation_kind.as_str(),
                );
            }
            return Ok(());
        }
        ElfAction::MinifyClosure {
            source_dir,
            dest_dir,
            entries,
            source_prefix,
        } => {
            let witness = crate::closure_minify::minify_and_origin_seal(source_dir, dest_dir, entries, source_prefix)?;
            if ctx.json {
                let payload = serde_json::json!({
                    "schema": "mantle.minified-closure-receipt.v1",
                    "dest_dir": witness.dest_closure_dir().display().to_string(),
                    "source_prefix_eliminated": witness.source_prefix(),
                    "relocated_elfs": witness.relocated_elfs().len(),
                    "hardlinked_files": witness.hardlinked_files(),
                    "rewritten_files": witness.rewritten_files(),
                    "pruned_dead_libraries": witness.pruned_dead_libraries().len(),
                    "pruned_dead_files": witness.pruned_dead_files(),
                    "source_bytes": witness.source_bytes(),
                    "minified_bytes": witness.minified_bytes(),
                    "bytes_saved": witness.bytes_saved(),
                    "closure_blake3": witness.closure_blake3_hex(),
                    "storeld_link_plan": witness.storeld_link_plan(),
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).map_err(|err| RunError::Internal(err.to_string()))?
                );
            } else {
                println!(
                    "dest={} relocated_elfs={} pruned_libs={} bytes_saved={} blake3={}",
                    witness.dest_closure_dir().display(),
                    witness.relocated_elfs().len(),
                    witness.pruned_dead_libraries().len(),
                    witness.bytes_saved(),
                    witness.closure_blake3_hex(),
                );
            }
            return Ok(());
        }
        ElfAction::ComposefsEmit {
            source_dir,
            cas_dir,
            out_manifest,
        } => {
            let witness = crate::composefs_store::emit_composefs_manifest(source_dir, cas_dir, out_manifest)?;
            if ctx.json {
                let payload = serde_json::json!({
                    "schema": witness.manifest().schema,
                    "manifest_path": witness.manifest_path().display().to_string(),
                    "manifest_blake3": witness.manifest_blake3(),
                    "erofs_image_blake3": witness.erofs_image_blake3(),
                    "verified_file_count": witness.verified_file_count(),
                    "fsverity_enabled": witness.manifest().fsverity_enabled,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).map_err(|err| RunError::Internal(err.to_string()))?
                );
            } else {
                println!(
                    "manifest={} files={} manifest_blake3={} erofs_blake3={} fsverity={}",
                    witness.manifest_path().display(),
                    witness.verified_file_count(),
                    witness.manifest_blake3(),
                    witness.erofs_image_blake3(),
                    witness.manifest().fsverity_enabled,
                );
            }
            return Ok(());
        }
        ElfAction::ComposefsVerify { manifest, cas_dir } => {
            let witness = crate::composefs_store::verify_composefs_manifest(manifest, cas_dir)?;
            if ctx.json {
                let payload = serde_json::json!({
                    "verified": true,
                    "schema": witness.manifest().schema,
                    "manifest_blake3": witness.manifest_blake3(),
                    "erofs_image_blake3": witness.erofs_image_blake3(),
                    "verified_file_count": witness.verified_file_count(),
                    "fsverity_enabled": witness.manifest().fsverity_enabled,
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&payload).map_err(|err| RunError::Internal(err.to_string()))?
                );
            } else {
                println!(
                    "verified=true files={} manifest_blake3={} erofs_blake3={}",
                    witness.verified_file_count(),
                    witness.manifest_blake3(),
                    witness.erofs_image_blake3(),
                );
            }
            return Ok(());
        }
        ElfAction::Stamp {
            elf_path,
            payload,
            payload_file,
        } => StoreAction::ElfStampProvenance {
            elf_path: elf_path.clone(),
            payload: payload.clone(),
            payload_file: payload_file.clone(),
        },
        ElfAction::Read { elf_path } => StoreAction::ElfReadProvenance {
            elf_path: elf_path.clone(),
        },
        ElfAction::Abi { elf_path } => {
            let surface = crate::macho_pe_abi_cutoff::extract_native_abi_surface(elf_path)?;
            if ctx.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&surface).map_err(|err| RunError::Internal(err.to_string()))?
                );
            } else {
                println!(
                    "format={} file={} soname={} symbols={} abi_digest={}",
                    surface.format.as_str(),
                    elf_path.display(),
                    surface.soname_or_install_name.as_deref().unwrap_or("-"),
                    surface.exported_symbols.len(),
                    surface.abi_digest,
                );
            }
            return Ok(());
        }
        ElfAction::AbiDiff { old_elf, new_elf } => {
            let diff = crate::macho_pe_abi_cutoff::diff_native_abi(old_elf, new_elf)?;
            if ctx.json {
                println!("{}", serde_json::to_string_pretty(&diff).map_err(|err| RunError::Internal(err.to_string()))?);
            } else {
                println!(
                    "format={} abi_identical={} can_skip_downstream_rebuild={} raw_bytes_changed={} added={} removed={} changed={}",
                    diff.format.as_str(),
                    diff.abi_identical,
                    diff.can_skip_downstream_rebuild,
                    diff.raw_bytes_changed,
                    diff.added_symbols.len(),
                    diff.removed_symbols.len(),
                    diff.changed_symbols.len(),
                );
            }
            return Ok(());
        }
        ElfAction::CppBuild { manifest, out_dir } => {
            let report = crate::cpp_abi_pipeline::execute_cpp_abi_manifest_file(manifest, out_dir)?;
            if ctx.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report).map_err(|err| RunError::Internal(err.to_string()))?
                );
            } else {
                println!(
                    "compiled_libs={} linked_bins={} skipped_abi_cutoff={} skipped_unchanged={} elapsed_ms={}",
                    report.compiled_libs,
                    report.linked_bins,
                    report.skipped_downstream_via_abi_cutoff,
                    report.skipped_unchanged,
                    report.elapsed_ms,
                );
            }
            return Ok(());
        }
    };
    store_cmd::cmd_store(
        store_action,
        &ctx.store,
        &ctx.resolved_state_dir,
        ctx.store_backend,
        &ctx.store_prefix,
        &ctx.base_state_dirs,
        ctx.store_source_admission().as_ref(),
        ctx.json,
    )
}

fn run_ux_completions_command(shell: &str) -> Result<(), RunError> {
    let parsed = crate::ux_diagnostics::parse_completion_shell(shell)?;
    print!("{}", crate::ux_diagnostics::render_shell_completions(parsed));
    Ok(())
}

fn run_ux_internal_complete_command(kind: &str, prefix: &str, limit: usize) -> Result<(), RunError> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let system = current_nix_system_string();
    let index_path = crate::nix_index_db::default_nix_index_path(&system);
    let items = crate::ux_diagnostics::complete_dynamic(kind, prefix, &cwd, index_path.as_deref(), limit);
    for item in items {
        println!("{item}");
    }
    Ok(())
}

fn run_ux_query_command(
    ctx: &RunContext,
    expr: &str,
    workspace: Option<&Path>,
    graph_file: Option<&Path>,
    emit_dot: bool,
) -> Result<(), RunError> {
    let graph = match graph_file {
        Some(path) => crate::graph_query_ide::BuildTargetGraph::from_json_file(path)?,
        None => {
            let root = match workspace {
                Some(dir) => dir.to_path_buf(),
                None => std::env::current_dir()
                    .map_err(|err| RunError::Internal(format!("resolving current directory: {err}")))?,
            };
            crate::graph_query_ide::BuildTargetGraph::from_cargo_workspace(&root)?
        }
    };
    let result = crate::graph_query_ide::eval_graph_query(&graph, expr)?;
    if ctx.json {
        let json = serde_json::to_string_pretty(&result)
            .map_err(|err| RunError::Internal(format!("serializing query result: {err}")))?;
        println!("{json}");
    } else if emit_dot {
        print!("{}", crate::graph_query_ide::render_query_dot(&graph, &result));
    } else {
        print!("{}", crate::graph_query_ide::render_query_text(&result));
    }
    Ok(())
}

fn run_ux_ide_command(ctx: &RunContext, action: &IdeAction) -> Result<(), RunError> {
    match action {
        IdeAction::RustProject { workspace, out } => {
            let root = match workspace {
                Some(dir) => dir.clone(),
                None => std::env::current_dir()
                    .map_err(|err| RunError::Internal(format!("resolving current directory: {err}")))?,
            };
            let project = crate::graph_query_ide::generate_rust_project_json(&root)?;
            let rendered = serde_json::to_string_pretty(&project)
                .map_err(|err| RunError::Internal(format!("serializing rust-project.json: {err}")))?;
            if let Some(path) = out {
                if let Some(parent) = path.parent()
                    && !parent.as_os_str().is_empty()
                {
                    std::fs::create_dir_all(parent).map_err(|err| {
                        RunError::Internal(format!("creating parent directory {}: {err}", parent.display()))
                    })?;
                }
                std::fs::write(path, format!("{rendered}\n"))
                    .map_err(|err| RunError::Internal(format!("writing {}: {err}", path.display())))?;
                if ctx.json {
                    let crate_count = project.get("crates").and_then(|v| v.as_array()).map_or(0, Vec::len);
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&serde_json::json!({
                            "out": path,
                            "crates": crate_count,
                        }))
                        .map_err(|err| RunError::Internal(err.to_string()))?
                    );
                } else {
                    let crate_count = project.get("crates").and_then(|v| v.as_array()).map_or(0, Vec::len);
                    println!("wrote {} ({crate_count} crate(s))", path.display());
                }
            } else {
                println!("{rendered}");
            }
            Ok(())
        }
        IdeAction::CargoGraph { workspace } => {
            let root = match workspace {
                Some(dir) => dir.clone(),
                None => std::env::current_dir()
                    .map_err(|err| RunError::Internal(format!("resolving current directory: {err}")))?,
            };
            let reg_dirs = crate::cargo_lock_lowering::discover_default_registry_dirs();
            let graph = crate::cargo_lock_lowering::lower_cargo_lock_workspace(&root, &reg_dirs)?;
            if ctx.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&graph)
                        .map_err(|err| RunError::Internal(format!("serializing cargo graph: {err}")))?
                );
            } else {
                println!(
                    "cargo-graph {}: lockfile=v{} workspace_crates={} external_crates={} proc_macros={} build_scripts={} edges={}",
                    graph.workspace_root.display(),
                    graph.lockfile_version,
                    graph.workspace_crates,
                    graph.external_crates,
                    graph.proc_macros,
                    graph.build_scripts,
                    graph.total_edges,
                );
            }
            Ok(())
        }
        IdeAction::CargoBuild { workspace, out_dir } => {
            let root = match workspace {
                Some(dir) => dir.clone(),
                None => std::env::current_dir()
                    .map_err(|err| RunError::Internal(format!("resolving current directory: {err}")))?,
            };
            let reg_dirs = crate::cargo_lock_lowering::discover_default_registry_dirs();
            let report = crate::cargo_full_executor::execute_cargo_lock_workspace_build(&root, out_dir, &reg_dirs)?;
            if ctx.json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&report)
                        .map_err(|err| RunError::Internal(format!("serializing cargo build report: {err}")))?
                );
            } else {
                println!(
                    "cargo-build {}: build_scripts={} proc_macros={} external_crates={} workspace_libs={} bins={} cas_hits={} elapsed_ms={}",
                    root.display(),
                    report.executed_build_scripts,
                    report.compiled_proc_macros,
                    report.compiled_external_crates,
                    report.compiled_workspace_libs,
                    report.linked_bins,
                    report.cas_hits,
                    report.elapsed_ms,
                );
            }
            Ok(())
        }
    }
}

fn run_ux_daemon_client_command(
    ctx: &RunContext,
    socket: Option<&Path>,
    action: &DaemonAction,
) -> Result<(), RunError> {
    let socket_path = socket.map(Path::to_path_buf).unwrap_or_else(|| ctx.resolved_state_dir.join("mantled.sock"));
    let req = match action {
        DaemonAction::Status => crate::mantled_daemon::MantledRequest::Ping,
        DaemonAction::Stop => crate::mantled_daemon::MantledRequest::Shutdown,
        DaemonAction::Query { expr, workspace } => {
            let root = match workspace {
                Some(dir) => dir.clone(),
                None => std::env::current_dir()
                    .map_err(|err| RunError::Internal(format!("resolving current directory: {err}")))?,
            };
            crate::mantled_daemon::MantledRequest::Query {
                workspace: root,
                expr: expr.clone(),
            }
        }
        DaemonAction::Build {
            workspace,
            out,
            trace_out,
            full_link,
            stamp_provenance,
        } => {
            let root = match workspace {
                Some(dir) => dir.clone(),
                None => std::env::current_dir()
                    .map_err(|err| RunError::Internal(format!("resolving current directory: {err}")))?,
            };
            crate::mantled_daemon::MantledRequest::BuildWorkspace {
                workspace: root,
                out_dir: out.clone(),
                trace_out: trace_out.clone(),
                full_link: *full_link,
                stamp_provenance: *stamp_provenance,
            }
        }
        DaemonAction::CppBuild { manifest, out_dir } => crate::mantled_daemon::MantledRequest::BuildCppAbi {
            manifest: manifest.clone(),
            out_dir: out_dir.clone(),
        },
        DaemonAction::CargoBuild { workspace, out_dir } => {
            let root = match workspace {
                Some(dir) => dir.clone(),
                None => std::env::current_dir()
                    .map_err(|err| RunError::Internal(format!("resolving current directory: {err}")))?,
            };
            crate::mantled_daemon::MantledRequest::BuildCargoFull {
                workspace: root,
                out_dir: out_dir.clone(),
            }
        }
    };

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| RunError::Internal(format!("creating daemon client runtime: {err}")))?;
    let resp = rt.block_on(crate::mantled_daemon::mantled_rpc_call(&socket_path, &req))?;
    if ctx.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&resp)
                .map_err(|err| RunError::Internal(format!("serializing mantled response: {err}")))?
        );
        if let crate::mantled_daemon::MantledResponse::Error { message } = resp {
            return Err(RunError::Internal(message));
        }
    } else {
        match resp {
            crate::mantled_daemon::MantledResponse::Pong {
                version,
                pid,
                dice_epoch,
                watched_dirs,
                fleet_peers,
                sandbox_hash,
                signing_pubkey_hex,
            } => {
                println!(
                    "mantled v{version} pid={pid} epoch={dice_epoch} watched={} fleet_peers={} pubkey={} sandbox={sandbox_hash}",
                    watched_dirs.len(),
                    fleet_peers.len(),
                    &signing_pubkey_hex[..signing_pubkey_hex.len().min(16)],
                );
            }
            crate::mantled_daemon::MantledResponse::BuildWorkspace {
                crate_count,
                compiled_rmeta,
                compiled_rlibs,
                linked_bins,
                skipped_downstream_via_early_cutoff,
                stamped_binaries,
                elapsed_ms,
                ..
            } => {
                println!(
                    "mantled build: crates={crate_count} rmeta={compiled_rmeta} rlibs={compiled_rlibs} bins={linked_bins} early_cutoff_skips={skipped_downstream_via_early_cutoff} stamped={} ({elapsed_ms} ms)",
                    stamped_binaries.len(),
                );
            }
            crate::mantled_daemon::MantledResponse::QueryResult { targets, .. } => {
                for t in targets {
                    println!("{t}");
                }
            }
            crate::mantled_daemon::MantledResponse::ShutdownAck => {
                println!("mantled stopped cleanly");
            }
            crate::mantled_daemon::MantledResponse::Error { message } => {
                return Err(RunError::Internal(message));
            }
            other => {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&other).map_err(|err| RunError::Internal(err.to_string()))?
                );
            }
        }
    }
    Ok(())
}

fn run_ux_test_cached_command(
    ctx: &RunContext,
    name: Option<&str>,
    cache_dir: Option<&Path>,
    replay_dir: Option<&Path>,
    shards: usize,
    retries: u32,
    command: &[String],
) -> Result<(), RunError> {
    let cwd =
        std::env::current_dir().map_err(|err| RunError::Internal(format!("resolving current directory: {err}")))?;
    let exe_str = command
        .first()
        .ok_or_else(|| RunError::Build("test-cached requires a test command after `--`".to_string()))?;
    let test_name = name
        .map(ToString::to_string)
        .unwrap_or_else(|| Path::new(exe_str).file_name().and_then(|n| n.to_str()).unwrap_or("test").to_string());
    let bin_bytes = std::fs::read(exe_str).unwrap_or_else(|_| command.join("\0").into_bytes());
    let test_binary_blake3 = format!("blake3:{}", blake3::hash(&bin_bytes).to_hex());
    let sandbox_profile =
        crate::sandbox_profile_hash::detect_current_sandbox_profile(&ctx.store_prefix, "host", "inherited", &[]);
    let sandbox_profile_hash = crate::sandbox_profile_hash::compute_sandbox_profile_hash(&sandbox_profile);
    let cas_cmd = crate::cas_test_runner::CasTestCommand {
        test_name,
        argv: command.to_vec(),
        cwd,
        test_binary_blake3,
        env: std::collections::BTreeMap::new(),
    };
    let config = crate::cas_test_runner::CasTestRunConfig {
        cache_dir: cache_dir.map(Path::to_path_buf).unwrap_or_else(|| ctx.resolved_state_dir.join("cas-test-cache")),
        shards: shards.max(1),
        max_flake_retries: retries,
        sandbox_profile_hash,
        replay_bundle_dir: replay_dir
            .map(Path::to_path_buf)
            .unwrap_or_else(|| ctx.resolved_state_dir.join("flake-replays")),
    };
    let report = crate::cas_test_runner::run_cas_sharded_test_commands(&[cas_cmd], &config)?;
    if ctx.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report)
                .map_err(|err| RunError::Internal(format!("serializing cas test report: {err}")))?
        );
    } else {
        println!(
            "test-cached: passed={}/{} cache_hits={} executed={} flaky_recovered={} ({} ms)",
            report.passed, report.total, report.cache_hits, report.executed, report.flaky_recovered, report.elapsed_ms,
        );
        for bundle in &report.replay_bundles {
            println!("  replay bundle: {}", bundle.display());
        }
    }
    if report.failed > 0 {
        return Err(RunError::Build(format!(
            "{} cached test(s) failed ({} replay bundle(s) written)",
            report.failed,
            report.replay_bundles.len()
        )));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn run_ux_mount_virtual_command(
    ctx: &RunContext,
    manifest_path: &Path,
    mountpoint: &Path,
    cache_dir: Option<&Path>,
    threads: usize,
) -> Result<(), RunError> {
    use std::io::Write as _;

    let raw = std::fs::read(manifest_path)
        .map_err(|err| RunError::Internal(format!("reading virtual manifest {}: {err}", manifest_path.display())))?;
    let manifest: crate::zero_mat_fuse::VirtualOutputManifest = serde_json::from_slice(&raw)
        .map_err(|err| RunError::Internal(format!("parsing virtual manifest {}: {err}", manifest_path.display())))?;
    let effective_cache =
        cache_dir.map(Path::to_path_buf).unwrap_or_else(|| ctx.resolved_state_dir.join("zero-mat-cache"));
    let fetcher = std::sync::Arc::new(crate::zero_mat_fuse::IrohTicketBaoFetcher::new(effective_cache)?);
    std::fs::create_dir_all(mountpoint)
        .map_err(|err| RunError::Build(format!("creating virtual mountpoint {}: {err}", mountpoint.display())))?;
    let handle = crate::zero_mat_fuse::mount_zero_mat_fuse(manifest, fetcher, mountpoint, threads.max(1))?;

    if ctx.json {
        let metrics = handle.metrics();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "mountpoint": handle.mountpoint(),
                "files_exposed": metrics.files_exposed,
                "files_faulted": metrics.files_faulted,
                "threads": threads.max(1),
            }))
            .map_err(|err| RunError::Internal(err.to_string()))?
        );
    } else {
        println!(
            "mounted zero-materialization FUSE 3 tree at {} ({} virtual file(s), 0 bytes faulted)",
            handle.mountpoint().display(),
            handle.metrics().files_exposed,
        );
    }
    let _ = std::io::stdout().flush();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| RunError::Internal(format!("creating signal runtime: {err}")))?;
    rt.block_on(async {
        #[cfg(unix)]
        {
            if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = term.recv() => {}
                }
            } else {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    });
    handle.unmount()?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn run_ux_mount_virtual_command(
    _ctx: &RunContext,
    _manifest_path: &Path,
    _mountpoint: &Path,
    _cache_dir: Option<&Path>,
    _threads: usize,
) -> Result<(), RunError> {
    Err(RunError::Build("mount virtual requires Linux FUSE 3 support".to_string()))
}

#[cfg(target_os = "linux")]
fn run_ux_mount_bao_range_command(
    ctx: &RunContext,
    manifest_path: &Path,
    mountpoint: &Path,
    threads: usize,
) -> Result<(), RunError> {
    use std::io::Write as _;

    let raw = std::fs::read(manifest_path)
        .map_err(|err| RunError::Internal(format!("reading bao-range manifest {}: {err}", manifest_path.display())))?;
    let manifest: crate::bao_range_fuse::BaoRangeManifest = serde_json::from_slice(&raw)
        .map_err(|err| RunError::Internal(format!("parsing bao-range manifest {}: {err}", manifest_path.display())))?;
    std::fs::create_dir_all(mountpoint)
        .map_err(|err| RunError::Build(format!("creating bao-range mountpoint {}: {err}", mountpoint.display())))?;
    let handle = crate::bao_range_fuse::mount_bao_range_fuse(manifest, mountpoint, threads.max(1))?;

    if ctx.json {
        let metrics = handle.metrics();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "mountpoint": handle.mountpoint(),
                "files_exposed": metrics.files_exposed,
                "chunk_faults": metrics.chunk_faults,
                "bao_bytes_transferred": metrics.bao_bytes_transferred,
                "total_virtual_bytes": metrics.total_virtual_bytes,
                "threads": threads.max(1),
            }))
            .map_err(|err| RunError::Internal(err.to_string()))?
        );
    } else {
        let metrics = handle.metrics();
        println!(
            "mounted 16 KiB Bao range-streaming FUSE 3 tree at {} ({} file(s), {} virtual bytes, 0 bytes fetched)",
            handle.mountpoint().display(),
            metrics.files_exposed,
            metrics.total_virtual_bytes,
        );
    }
    let _ = std::io::stdout().flush();

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| RunError::Internal(format!("creating signal runtime: {err}")))?;
    rt.block_on(wait_for_shutdown_signal());
    handle.unmount()?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn run_ux_mount_bao_range_command(
    _ctx: &RunContext,
    _manifest_path: &Path,
    _mountpoint: &Path,
    _threads: usize,
) -> Result<(), RunError> {
    Err(RunError::Build("mount bao-range requires Linux FUSE 3 support".to_string()))
}

fn run_ux_serve_daemon(ctx: &RunContext, socket: Option<&Path>, emit_systemd_user: bool) -> Result<(), RunError> {
    use std::io::Write as _;

    let socket_path = socket.map(Path::to_path_buf).unwrap_or_else(|| ctx.resolved_state_dir.join("mantled.sock"));
    if emit_systemd_user {
        let mantle_bin = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("mantle"));
        print!("{}", crate::mantled_daemon::render_mantled_systemd_unit(&mantle_bin, &socket_path));
        return Ok(());
    }
    let mut config = crate::mantled_daemon::MantledConfig::new(socket_path.clone());
    config.store_prefix = ctx.store_prefix.clone();
    config.snapshot_path = Some(ctx.resolved_state_dir.join("mantled-snapshot.json"));
    if let Some(summary) = mantle_iroh_mesh::load_iroh_fleet_summary(Path::new(
        mantle_iroh_mesh::store_mesh::DEFAULT_IROH_FLEET_CONFIG_PATH,
    )) {
        config.fleet_peers = summary.peers.into_iter().map(|p| p.host).collect();
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_all()
        .build()
        .map_err(|err| RunError::Internal(format!("failed to start tokio runtime: {err}")))?;

    rt.block_on(async move {
        let handle = crate::mantled_daemon::start_mantled_daemon(config).await?;
        if ctx.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "socket": handle.socket_path(),
                    "pid": std::process::id(),
                    "store_prefix": ctx.store_prefix,
                }))
                .map_err(|err| RunError::Internal(err.to_string()))?
            );
        } else {
            println!(
                "mantled listening on {} (pid={}, live DICE + inotify + Cargo .rmeta pipelining)",
                handle.socket_path().display(),
                std::process::id(),
            );
        }
        let _ = std::io::stdout().flush();
        handle.wait_or_shutdown(wait_for_shutdown_signal()).await?;
        Ok(())
    })
}

fn run_ux_verify_command(
    ctx: &RunContext,
    binary: &Path,
    trusted_pubkeys: &[String],
    min_quorum: usize,
    expected_sandbox_hash: Option<&str>,
    expected_source_blake3: Option<&str>,
) -> Result<(), RunError> {
    use std::io::IsTerminal as _;

    let header_bytes = {
        use std::io::Read as _;
        let mut f = std::fs::File::open(binary)
            .map_err(|err| RunError::Internal(format!("opening {}: {err}", binary.display())))?;
        let mut buf = vec![0u8; 4096];
        let n = f.read(&mut buf).map_err(|err| RunError::Internal(format!("reading {}: {err}", binary.display())))?;
        buf.truncate(n);
        buf
    };
    let header = mantle_platform::inspect_binary_header(&header_bytes);

    if header.format != mantle_platform::BinaryFormat::Elf64 {
        if ctx.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "binary": binary,
                    "header": header,
                    "verified": false,
                    "note": "inline .note.mantle.provenance verification currently supports ELF64 binaries",
                }))
                .map_err(|err| RunError::Internal(err.to_string()))?
            );
        } else {
            println!(
                "binary={} format={:?} arch={} bits={}",
                binary.display(),
                header.format,
                header.arch_hint.as_deref().unwrap_or("unknown"),
                header.pointer_width_bits.map_or_else(|| "?".to_string(), |b| b.to_string()),
            );
        }
        return Ok(());
    }

    let policy = crate::binary_provenance_verify::BinaryVerifyPolicy {
        trusted_pubkeys_hex: trusted_pubkeys.to_vec(),
        min_quorum,
        expected_sandbox_hash: expected_sandbox_hash.map(ToString::to_string),
        expected_source_blake3: expected_source_blake3.map(ToString::to_string),
    };
    let report = crate::binary_provenance_verify::verify_elf_provenance_offline(binary, &policy)?;
    if ctx.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "header": header,
                "verification": report,
            }))
            .map_err(|err| RunError::Internal(err.to_string()))?
        );
    } else {
        println!(
            "binary={} format={:?} arch={}",
            binary.display(),
            header.format,
            header.arch_hint.as_deref().unwrap_or("unknown"),
        );
        print!(
            "{}",
            crate::binary_provenance_verify::render_binary_verify_report(&report, std::io::stdout().is_terminal())
        );
    }
    if !report.verified && !trusted_pubkeys.is_empty() {
        return Err(RunError::Build(format!(
            "binary provenance verification failed for {}: {}",
            binary.display(),
            report.failure_reasons.join("; ")
        )));
    }
    Ok(())
}

fn run_ux_debug_command(
    ctx: &RunContext,
    bundle: &Path,
    work_dir: Option<&Path>,
    run_probe: bool,
    command: &[String],
) -> Result<(), RunError> {
    use std::io::IsTerminal as _;

    let spec = crate::debug_sandbox::load_debug_sandbox_spec(bundle)?;
    let target_dir = match work_dir {
        Some(dir) => dir.to_path_buf(),
        None => std::env::temp_dir().join(format!("mantle-debug-{}", std::process::id())),
    };
    if run_probe || !command.is_empty() {
        let override_cmd = if command.is_empty() { None } else { Some(command) };
        let outcome =
            crate::debug_sandbox::run_debug_sandbox_probe(&spec, &target_dir, &ctx.store_prefix, override_cmd)?;
        if ctx.json {
            println!("{}", serde_json::to_string_pretty(&outcome).map_err(|err| RunError::Internal(err.to_string()))?);
        } else {
            print!(
                "{}",
                crate::debug_sandbox::render_debug_session_plan(&outcome.plan, std::io::stdout().is_terminal())
            );
            println!("probe exit_code={}", outcome.exit_code);
            if !outcome.stdout.is_empty() {
                print!("{}", outcome.stdout);
            }
            if !outcome.stderr.is_empty() {
                eprint!("{}", outcome.stderr);
            }
        }
    } else {
        let plan = crate::debug_sandbox::prepare_debug_sandbox_session(&spec, &target_dir, &ctx.store_prefix)?;
        if ctx.json {
            println!("{}", serde_json::to_string_pretty(&plan).map_err(|err| RunError::Internal(err.to_string()))?);
        } else {
            print!("{}", crate::debug_sandbox::render_debug_session_plan(&plan, std::io::stdout().is_terminal()));
        }
    }
    Ok(())
}

fn run_ux_platform_command(
    ctx: &RunContext,
    audit_crate: Option<&Path>,
    service_manifest: Option<&str>,
) -> Result<(), RunError> {
    if let Some(kind_str) = service_manifest {
        let kind = match kind_str.to_ascii_lowercase().as_str() {
            "systemd" => mantle_platform::ServiceManagerKind::SystemdUser,
            "launchd" => mantle_platform::ServiceManagerKind::LaunchdUser,
            "windows" => mantle_platform::ServiceManagerKind::WindowsService,
            "foreground" => mantle_platform::ServiceManagerKind::Foreground,
            other => {
                return Err(RunError::Build(format!(
                    "unknown service manifest target `{other}` (expected: systemd, launchd, windows, foreground)"
                )));
            }
        };
        let mantle_bin = std::env::current_exe()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "mantle".to_string());
        print!("{}", mantle_platform::render_service_manifest(kind, "mantled", &mantle_bin, &["serve", "daemon"]));
        return Ok(());
    }

    if let Some(src_dir) = audit_crate {
        let report =
            mantle_platform::audit_crate_source_tree(src_dir).map_err(|err| RunError::Internal(err.to_string()))?;
        if ctx.json {
            println!("{}", serde_json::to_string_pretty(&report).map_err(|err| RunError::Internal(err.to_string()))?);
        } else {
            println!(
                "portability audit {}: passed={} files_scanned={} violations={}",
                report.root_dir.display(),
                report.passed,
                report.files_scanned,
                report.violations.len(),
            );
            for v in &report.violations {
                println!("  {}:{} [{}] {}", v.file.display(), v.line, v.rule, v.snippet);
            }
        }
        if !report.passed {
            return Err(RunError::Build(format!(
                "portability audit found {} un-gated OS-specific violation(s) under {}",
                report.violations.len(),
                report.root_dir.display()
            )));
        }
        return Ok(());
    }

    let profile = mantle_platform::detect_host_platform_profile();
    let iroh_peers_available = mantle_iroh_mesh::load_iroh_fleet_summary(Path::new(
        mantle_iroh_mesh::store_mesh::DEFAULT_IROH_FLEET_CONFIG_PATH,
    ))
    .is_some_and(|s| s.peer_count > 0);
    let linux_route = mantle_platform::route_build_execution(
        &profile,
        mantle_platform::TargetOs::Linux,
        profile.arch.clone(),
        iroh_peers_available,
    );
    if ctx.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "profile": profile,
                "sandbox_tag": profile.platform_sandbox_tag(),
                "iroh_peers_available": iroh_peers_available,
                "linux_build_route": linux_route,
            }))
            .map_err(|err| RunError::Internal(err.to_string()))?
        );
    } else {
        println!(
            "platform={} sandbox_backend={:?} mount_backend={:?} watcher={:?} service_mgr={:?} case_sensitive={} linux_route={:?}",
            profile.platform_sandbox_tag(),
            profile.sandbox_backend,
            profile.mount_backend,
            profile.watcher_backend,
            profile.service_manager,
            profile.case_sensitive_fs,
            linux_route,
        );
    }
    Ok(())
}

fn run_ux_plumbing_command() -> Result<(), RunError> {
    println!(
        "Mantle Plumbing & Advanced Commands (all remain directly callable as `mantle <cmd>`):\n\
         \n\
         Compatibility & Migration:\n\
         \x20 compat              Drop-in zero-Nix shims (`devenv`, `nix`, `nix-shell`, `nix-store`, `install`)\n\
         \x20 develop             Compatibility alias for `mantle shell`\n\
         \x20 direnv              Sub-5ms direnv export cache & zero-direnv shell hooks\n\
         \x20 migrate-flake       Convert `flake.nix` / `devenv.nix` devShell into `crunch.ncl`\n\
         \x20 nix-index           Offline binary-to-nixpkgs index (`locate`, `build`, `sync`, `hook`)\n\
         \x20 nixpkgs-index       Persistent nixpkgs package catalog sync\n\
         \n\
         Rust & Evaluation:\n\
         \x20 eval                Evaluate a `.ncl` file and print derivation JSON\n\
         \x20 eval-daemon         Persistent incremental Nickel 1.18 eval daemon\n\
         \x20 export              Export Nickel data with deterministic receipt\n\
         \x20 rust-cache          Daemon-backed & fleet P2P Rust compiler cache\n\
         \x20 rust-plan           Capture Cargo unit graph as a normalized Rust plan\n\
         \x20 cargo-build-bundle  Export, verify, or replay an immutable Cargo build bundle\n\
         \n\
         Project Inputs, Provenance & Supply Chain:\n\
         \x20 check / show / refresh / list-stale / upgrade / filegen / import / refactor / dependents\n\
         \x20 artifact / attest / receipt / release / source / catalog / mantlepkgs / wasm-component\n\
         \n\
         Bootstrap & Self-Hosting:\n\
         \x20 bootstrap / bootstrap-pin / self-build / stage0-inventory / nix-free-demo / foreign-import / transcript"
    );
    Ok(())
}

fn dispatch_command(args: &Args, ctx: &RunContext) -> Result<(), RunError> {
    debug_assert!(ctx.store_prefix.starts_with('/'));
    debug_assert_eq!(ctx.json, args.json);
    match &args.command {
        Command::Doctor { .. }
        | Command::OperatorContract { .. }
        | Command::Graph { .. }
        | Command::Why { .. }
        | Command::Dependents { .. }
        | Command::Refactor { .. }
        | Command::Transcript { .. }
        | Command::Stage0Inventory { .. }
        | Command::NixFreeDemo { .. }
        | Command::ForeignImport { .. }
        | Command::Mantlepkgs { .. }
        | Command::AspenMesh { .. } => dispatch_graph_or_adapter_command(args, ctx),
        _ => dispatch_execution_or_store_command(args, ctx),
    }
}

type SharedDaemonPublisher =
    Arc<std::sync::Mutex<Option<(remote_build::live_state::daemon::ReadinessPublisher, bool)>>>;

fn run_rust_cache_serve(ctx: &RunContext, policy: &Path, receipt_dir: &Path, is_once: bool) -> Result<(), RunError> {
    debug_assert!(ctx.store_backend.profile().rust_unit_cache);
    debug_assert!(!policy.as_os_str().is_empty());
    let gate = rust_plan_execution::RustOperationGate::plan(
        mantle_application_contract::rust_operations::RustOperation::ServeCache,
    )?;
    let options = crunch_rustc_wrapper::DaemonOptions {
        policy_path: policy.to_path_buf(),
        backend: ctx.store_backend,
        state_dir: ctx.resolved_state_dir.clone(),
        store_output_dir: ctx.store.clone(),
        receipt_dir: receipt_dir.to_path_buf(),
        run_once: is_once,
    };
    let socket = build_cmd::configured_live_socket()?;
    let publisher: SharedDaemonPublisher = Arc::new(std::sync::Mutex::new(None));
    let listener_seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let response_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed_listener = Arc::clone(&listener_seen);
    let observed_response = Arc::clone(&response_count);
    let started = Arc::clone(&publisher);
    let response = Arc::clone(&publisher);
    let result = crunch_rustc_wrapper::run_daemon_with_response_observer(
        options,
        Arc::new(move || {
            observed_listener.store(true, std::sync::atomic::Ordering::Relaxed);
            let Some(socket) = socket.as_ref() else {
                return;
            };
            let Ok(nonce) = unix_time_now_s() else {
                return;
            };
            let id = format!("rust-cache-{}-{nonce}", std::process::id());
            if let Ok(reporter) = remote_build::live_state::daemon::ReadinessPublisher::start_service(
                socket,
                id,
                crunch_service_readiness_core::RestartPolicy::Never,
            ) {
                *started.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((reporter, false));
            }
        }),
        Arc::new(move || {
            observed_response.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut guard = response.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((reporter, acknowledged)) = guard.as_mut()
                && !*acknowledged
                && reporter.ready_after_successful_request().is_ok()
            {
                *acknowledged = true;
            }
        }),
    )
    .map_err(|error| RunError::Internal(format!("serving Rust compiler cache requests: {error}")));
    let classification = match &result {
        Ok(()) => gate.classify(&mantle_application_contract::rust_operations::RustEvidence::Daemon {
            listener_started: listener_seen.load(std::sync::atomic::Ordering::Relaxed),
            responses_flushed: response_count.load(std::sync::atomic::Ordering::Relaxed),
        }),
        Err(_) => gate.classify(&mantle_application_contract::rust_operations::RustEvidence::Failed),
    };
    if let Some((mut reporter, _)) = publisher.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
        && let Err(error) = reporter.exited(result.is_ok() && classification.is_ok())
    {
        tracing::warn!(%error, "reporting rust cache daemon exit failed");
    }
    result?;
    classification
}

fn run_rust_cache_command(ctx: &RunContext, action: &RustCacheAction) -> Result<(), RunError> {
    debug_assert!(ctx.store_prefix.starts_with('/'));
    if !ctx.store_backend.profile().rust_unit_cache {
        return Err(RunError::Build(format!("{}-rust-cache-unsupported", ctx.store_backend.as_str())));
    }
    debug_assert!(ctx.store_backend.profile().rust_unit_cache);
    match action {
        RustCacheAction::Serve {
            policy,
            receipt_dir,
            once,
        } => run_rust_cache_serve(ctx, policy, receipt_dir, *once),
        RustCacheAction::CasServe {
            bind,
            store,
            iroh_bind,
            iroh_secret_key,
            peers,
            host,
        } => crate::rust_cache_cas_cmd::run_rust_cache_cas_serve(crate::rust_cache_cas_cmd::CasServeInput {
            bind: *bind,
            store,
            iroh_bind: *iroh_bind,
            iroh_secret_key: iroh_secret_key.as_deref(),
            peers: peers.as_deref(),
            host: host.as_deref(),
        }),
        RustCacheAction::CasFetch {
            peers,
            host,
            object,
            out,
            capability,
        } => crate::rust_cache_cas_cmd::run_rust_cache_cas_fetch(crate::rust_cache_cas_cmd::CasFetchInput {
            peers,
            host,
            object,
            out,
            capability: capability.as_deref(),
        }),
        RustCacheAction::CasPullThrough {
            store_hash,
            peers,
            host,
            upstream,
            out,
            skip_local_store,
        } => {
            let summary = crate::nix_accel_cmd::pull_through_nix_cache_to_aspen(
                store_hash,
                upstream,
                peers,
                host,
                out.as_deref(),
                *skip_local_store,
                None,
            )?;
            let line = serde_json::to_string(&summary)
                .map_err(|err| RunError::Internal(format!("serializing cas-pull-through summary: {err}")))?;
            println!("{line}");
            Ok(())
        }
        RustCacheAction::RustcWrap {
            peers,
            host,
            skip_local_cache,
            command,
        } => {
            let cwd = current_dir_or_error()?;
            let Some((rustc_bin, rest)) = command.split_first() else {
                return Err(RunError::Internal("rustc-wrap requires compiler binary".to_string()));
            };
            let res = crate::nix_accel_cmd::run_rustc_fleet_wrap(
                &cwd,
                rustc_bin,
                rest,
                peers.as_deref(),
                host.as_deref(),
                None,
                *skip_local_cache,
            )?;
            use std::io::Write as _;
            let _ = std::io::stdout().write_all(&res.stdout);
            let _ = std::io::stderr().write_all(&res.stderr);
            exit_if_nonzero(res.exit_code)
        }
        RustCacheAction::CasPush {
            peers,
            host,
            file,
            peer,
            capability,
        } => crate::rust_cache_cas_cmd::run_rust_cache_cas_push(crate::rust_cache_cas_cmd::CasPushInput {
            peers,
            host,
            file,
            peer: peer.as_deref(),
            capability: capability.as_deref(),
        }),
        RustCacheAction::CasPushStore {
            to,
            peers,
            host,
            peer,
            capability,
            trust_unsigned,
            paths,
        } => crate::rust_cache_cas_cmd::run_rust_cache_cas_push_store(crate::rust_cache_cas_cmd::CasStorePushInput {
            store: crate::rust_cache_cas_cmd::CasStoreContext {
                output_dir: &ctx.store,
                state_dir: &ctx.resolved_state_dir,
                backend: ctx.store_backend,
                store_dir: &ctx.store_prefix,
                base_state_dirs: &ctx.base_state_dirs,
            },
            to: to.as_deref(),
            peers: peers.as_deref(),
            host: host.as_deref(),
            peer: peer.as_deref(),
            capability: capability.as_deref(),
            is_trust_unsigned: *trust_unsigned,
            paths,
        }),
        RustCacheAction::CasPullStore {
            from,
            peers,
            host,
            object,
            capability,
            trusted_public_keys,
            trust_unsigned,
            no_materialize,
        } => crate::rust_cache_cas_cmd::run_rust_cache_cas_pull_store(crate::rust_cache_cas_cmd::CasStorePullInput {
            store: crate::rust_cache_cas_cmd::CasStoreContext {
                output_dir: &ctx.store,
                state_dir: &ctx.resolved_state_dir,
                backend: ctx.store_backend,
                store_dir: &ctx.store_prefix,
                base_state_dirs: &ctx.base_state_dirs,
            },
            from: from.as_deref(),
            peers: peers.as_deref(),
            host: host.as_deref(),
            object,
            capability: capability.as_deref(),
            explicit_trusted_public_keys: trusted_public_keys,
            is_trust_unsigned: *trust_unsigned,
            is_materialize: !*no_materialize,
        }),
        RustCacheAction::Activate {
            format,
            peers,
            no_early_cutoff,
            no_canonical_elf,
            quorum_peers,
        } => {
            let wrapper_bin = crate::rust_cache_fleet::resolve_rustc_wrapper_bin()
                .unwrap_or_else(|| PathBuf::from(crate::rust_cache_fleet::RUSTC_WRAPPER_BIN_NAME));
            let cfg = crate::rust_cache_fleet::RustCacheFleetConfig {
                wrapper_bin,
                state_dir: ctx.resolved_state_dir.join("rust-cache"),
                peers: peers.clone(),
                enable_early_cutoff: !*no_early_cutoff,
                enable_canonical_elf: !*no_canonical_elf,
                quorum_peers: *quorum_peers,
            };
            let rendered = crate::rust_cache_fleet::render_rust_cache_activation_env(&cfg, format)?;
            if rendered.ends_with('\n') {
                print!("{rendered}");
            } else {
                println!("{rendered}");
            }
            Ok(())
        }
        RustCacheAction::FleetStatus { peers } => {
            let state_dir = ctx.resolved_state_dir.join("rust-cache");
            let status = crate::rust_cache_fleet::inspect_rust_cache_fleet_status(&state_dir, peers);
            if ctx.json {
                println!("{}", status.to_json_pretty()?);
            } else {
                print!("{}", status.format_human_table());
            }
            Ok(())
        }
        RustCacheAction::MeshProbe {
            peers,
            host,
            timeout_ms,
            out,
        } => crate::aspen_mesh_cmd::run_mesh_probe(crate::aspen_mesh_cmd::MeshProbeRequest {
            peers_path: peers,
            local_host: host,
            timeout_ms: *timeout_ms,
            out: out.as_deref(),
            is_json: ctx.json,
        })
        .map(|_| ()),
        RustCacheAction::AbiCutoff { key, file, salt } => {
            let summary = crate::build_singularity_cmd::run_abi_cutoff_check(key, file, salt, None)?;
            let line = serde_json::to_string(&summary)
                .map_err(|err| RunError::Internal(format!("serializing abi-cutoff summary: {err}")))?;
            println!("{line}");
            Ok(())
        }
        RustCacheAction::Materialize {
            src,
            dst,
            immutable,
            deferred,
        } => {
            let summary = crate::build_singularity_cmd::materialize_tree_zero_copy(src, dst, *immutable, *deferred)?;
            let line = serde_json::to_string(&summary)
                .map_err(|err| RunError::Internal(format!("serializing materialize summary: {err}")))?;
            println!("{line}");
            Ok(())
        }
        RustCacheAction::CdcSync { file, key, peers, host } => {
            let summary = crate::fleet_exec_cmd::run_cdc_delta_sync(file, key, peers, host, None)?;
            let line = serde_json::to_string(&summary)
                .map_err(|err| RunError::Internal(format!("serializing cdc-sync summary: {err}")))?;
            println!("{line}");
            Ok(())
        }
        RustCacheAction::CdcHydrate { key, out, peers, host } => {
            let summary = crate::fleet_exec_cmd::run_cdc_delta_hydrate(key, out, peers, host, None)?;
            let line = serde_json::to_string(&summary)
                .map_err(|err| RunError::Internal(format!("serializing cdc-hydrate summary: {err}")))?;
            println!("{line}");
            Ok(())
        }
        RustCacheAction::FleetBuild {
            workspace,
            out_dir,
            rustc,
            peers,
            host,
            skip_local_cache,
            abi_cutoff,
            pipelined,
            no_sandbox,
            remote_exec,
        } => {
            let summary = crate::fleet_exec_cmd::run_fleet_workspace_build(crate::fleet_exec_cmd::FleetBuildOptions {
                workspace_dir: workspace,
                rustc_bin: rustc,
                peers: peers.as_deref(),
                host: host.as_deref(),
                existing_session: None,
                skip_local_cache: *skip_local_cache,
                abi_cutoff: *abi_cutoff,
                pipelined: *pipelined,
                out_dir,
                hermetic_sandbox: !*no_sandbox,
                remote_exec: *remote_exec,
            })?;
            let line = serde_json::to_string(&summary)
                .map_err(|err| RunError::Internal(format!("serializing fleet-build summary: {err}")))?;
            println!("{line}");
            Ok(())
        }
        RustCacheAction::ReproVerify {
            workspace,
            out_dir,
            rustc,
            no_sandbox,
            peers,
            host,
        } => {
            let summary = crate::fleet_exec_cmd::run_repro_verify(
                workspace,
                rustc.as_deref().unwrap_or("rustc"),
                out_dir,
                !*no_sandbox,
                peers.as_deref(),
                host.as_deref(),
                None,
            )?;
            let line = serde_json::to_string(&summary)
                .map_err(|err| RunError::Internal(format!("serializing repro-verify summary: {err}")))?;
            println!("{line}");
            Ok(())
        }
        RustCacheAction::CargoAccel {
            workspace,
            peers,
            host,
            skip_local_cache,
            cargo_args,
        } => {
            let mantle_bin = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("mantle"));
            let summary = crate::fleet_exec_cmd::run_cargo_accel(
                workspace,
                cargo_args,
                peers.as_deref(),
                host.as_deref(),
                *skip_local_cache,
                &mantle_bin,
            )?;
            let line = serde_json::to_string(&summary)
                .map_err(|err| RunError::Internal(format!("serializing cargo-accel summary: {err}")))?;
            println!("{line}");
            exit_if_nonzero(summary.exit_code)
        }
        RustCacheAction::BuildScriptPe { action } => match action {
            BuildScriptPeAction::Capture {
                crate_name,
                crate_version,
                manifest_dir,
                build_script_bin,
                target,
                host,
                profile,
                opt_level,
                features,
                out_dir,
                cas_dir,
                entry_out,
                peers,
                peer_host,
            } => crate::rust_cache_build_script_pe_cmd::run_build_script_capture(
                crate::rust_cache_build_script_pe_cmd::BuildScriptCaptureRequest {
                    crate_name,
                    crate_version,
                    manifest_dir,
                    build_script_bin,
                    target_triple: target,
                    host_triple: host,
                    profile,
                    opt_level,
                    features,
                    out_dir,
                    cas_dir,
                    entry_out,
                    peers_path: peers.as_deref(),
                    peer_host: peer_host.as_deref(),
                    is_json: ctx.json,
                },
            ),
            BuildScriptPeAction::Replay {
                entry,
                manifest_dir,
                out_dir,
                cas_dir,
                peers,
                peer_host,
                emit_stdout,
            } => crate::rust_cache_build_script_pe_cmd::run_build_script_replay(
                crate::rust_cache_build_script_pe_cmd::BuildScriptReplayRequest {
                    entry_path: entry,
                    manifest_dir,
                    out_dir,
                    cas_dir,
                    peers_path: peers.as_deref(),
                    peer_host: peer_host.as_deref(),
                    emit_stdout: *emit_stdout,
                    is_json: ctx.json,
                },
            ),
            BuildScriptPeAction::Verify {
                crate_name,
                crate_version,
                manifest_dir,
                build_script_bin,
                target,
                host,
                profile,
                opt_level,
                features,
                cas_dir,
                witness_out,
            } => {
                let _ = crate::rust_cache_build_script_pe_cmd::run_build_script_verify(
                    crate::rust_cache_build_script_pe_cmd::BuildScriptVerifyRequest {
                        crate_name,
                        crate_version,
                        manifest_dir,
                        build_script_bin,
                        target_triple: target,
                        host_triple: host,
                        profile,
                        opt_level,
                        features,
                        cas_dir,
                        witness_out: witness_out.as_deref(),
                        is_json: ctx.json,
                    },
                )?;
                Ok(())
            }
        },
    }
}

pub(crate) fn run_remote_live_command(ctx: &RunContext, action: RemoteLiveAction) -> Result<(), RunError> {
    match action {
        RemoteLiveAction::Serve { socket } => {
            let state_dir = ctx.resolved_state_dir.clone();
            let runtime = tokio::runtime::Runtime::new()
                .map_err(|error| RunError::Internal(format!("creating live daemon runtime: {error}")))?;
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let server_stop = Arc::clone(&stop);
            runtime.block_on(async move {
                let mut termination = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                    .map_err(|error| {
                        RunError::Internal(format!("registering live daemon termination signal: {error}"))
                    })?;
                let mut server = tokio::task::spawn_blocking(move || {
                    remote_build::live_state::daemon::serve_with_state(&socket, &state_dir, &server_stop)
                });
                let completed = tokio::select! {
                    result = &mut server => Some(result),
                    _ = tokio::signal::ctrl_c() => None,
                    _ = termination.recv() => None,
                };
                let result = match completed {
                    Some(result) => result,
                    None => {
                        stop.store(true, std::sync::atomic::Ordering::Release);
                        server.await
                    }
                };
                result
                    .map_err(|error| RunError::Internal(format!("joining live daemon: {error}")))?
                    .map_err(|error| RunError::Internal(format!("serving live build state: {error}")))
            })
        }
        RemoteLiveAction::Subscribe {
            socket,
            owner_run_ids,
            job_ids,
            kinds,
        } => {
            let filter = remote_build::live_state::daemon::LiveFilter {
                owner_run_ids,
                job_ids,
                kinds,
            };
            remote_build::live_state::daemon::subscribe(&socket, filter, &mut std::io::stdout().lock())
                .map_err(|error| RunError::Internal(format!("subscribing to live build state: {error}")))
        }
    }
}

fn run_remote_command(ctx: &RunContext, action: RemoteAction) -> Result<(), RunError> {
    match action {
        RemoteAction::Debug {
            action:
                RemoteFailureDebugAction::Replay {
                    bundle,
                    builder,
                    ticket_fd,
                    builder_program,
                    builder_args,
                    trusted_builder_keys,
                    remote_build_time_secs,
                    remote_secret_manifest,
                    remote_secret_profile,
                    remote_secret_provider,
                },
        } => cmd_remote_failure_debug_replay(
            RemoteFailureReplayCommandInput {
                bundle_selector: &bundle,
                builder: &builder,
                ticket_fd,
                builder_program: builder_program.as_deref(),
                builder_args: &builder_args,
                trusted_builder_keys: &trusted_builder_keys,
                secret_request: remote_service_secrets::RemoteServiceSecretRequest {
                    manifest_path: remote_secret_manifest,
                    profile: remote_secret_profile,
                    provider: remote_secret_provider,
                },
                build_time_limit_secs: remote_build_time_secs,
            },
            ctx,
        ),
        other => remote_build::cmd_remote(other, ctx, ctx.remote_binding_config.as_deref()),
    }
}

fn run_wasm_component_command(ctx: &RunContext, action: &WasmComponentAction) -> Result<(), RunError> {
    command_input::admit_component_action(action)?;
    match action {
        WasmComponentAction::Build {
            request,
            out,
            import_paths,
            scratch_parent,
        } => wasm_component_cmd::cmd_wasm_component_build(wasm_component_cmd::WasmComponentBuildOptions {
            request_path: request,
            import_paths,
            output_dir: out,
            scratch_parent: scratch_parent.as_deref(),
            json: ctx.json,
        }),
    }
}

fn run_filegen_command(ctx: &RunContext, action: FilegenCommandAction) -> Result<(), RunError> {
    command_input::admit_filegen_action(&action)?;
    let root = current_dir_or_error()?;
    debug_assert!(root.is_absolute());
    debug_assert!(ctx.store_prefix.starts_with('/'));
    match action {
        FilegenCommandAction::Plan { manifest, plan_out } => {
            filegen_cmd::cmd_filegen_plan(filegen_cmd::FilegenPlanOptions {
                root: &root,
                manifest: &manifest,
                plan_out: plan_out.as_deref(),
                json: ctx.json,
            })
        }
        FilegenCommandAction::Apply { manifest, plan } => {
            filegen_cmd::cmd_filegen_apply(filegen_cmd::FilegenApplyOptions {
                root: &root,
                manifest: &manifest,
                reviewed_plan: &plan,
                json: ctx.json,
            })
        }
    }
}

fn run_import_command(ctx: &RunContext, action: ImportAction) -> Result<(), RunError> {
    match action {
        ImportAction::Pins { action } => run_pin_import_command(ctx, action),
        ImportAction::Cargo {
            plan,
            apply,
            package,
            binary,
            project_file,
            inputs_file,
            target,
            profile,
            acquisition,
        } => {
            if plan && apply {
                return Err(RunError::Internal("cargo import accepts either --plan or --apply, not both".to_string()));
            }
            let root = current_dir_or_error()?;
            let acquired = match cargo_import_cli::prepare(&root, ctx, &acquisition)? {
                cargo_import_cli::Acquisition::Inspected => return Ok(()),
                cargo_import_cli::Acquisition::Import(vendor) => vendor,
            };
            cargo_import::run_cargo_import(cargo_import::CargoImportShellOptions {
                root: &root,
                selected_package: package.as_deref(),
                selected_binary: binary.as_deref(),
                project_file: &project_file,
                inputs_file: &inputs_file,
                target_triple: &target,
                profile: &profile,
                apply,
                acquired_vendor: acquired.as_ref(),
                json: ctx.json,
            })
        }
    }
}

fn run_pin_import_command(ctx: &RunContext, action: PinImportAction) -> Result<(), RunError> {
    let root = current_dir_or_error()?;
    debug_assert!(root.is_absolute());
    debug_assert!(ctx.store_prefix.starts_with('/'));
    match action {
        PinImportAction::Plan {
            importer,
            pins_file,
            project_file,
            lock_file,
            inputs_file,
        } => pin_import::run_pin_import(pin_import::PinImportShellOptions {
            root: &root,
            importer: importer.as_str(),
            pins_file: &pins_file,
            project_file: &project_file,
            lock_file: &lock_file,
            inputs_file: &inputs_file,
            apply: false,
            json: ctx.json,
        }),
        PinImportAction::Apply {
            importer,
            pins_file,
            project_file,
            lock_file,
            inputs_file,
        } => pin_import::run_pin_import(pin_import::PinImportShellOptions {
            root: &root,
            importer: importer.as_str(),
            pins_file: &pins_file,
            project_file: &project_file,
            lock_file: &lock_file,
            inputs_file: &inputs_file,
            apply: true,
            json: ctx.json,
        }),
    }
}

fn run_refactor_command(ctx: &RunContext, action: RefactorAction) -> Result<(), RunError> {
    match action {
        RefactorAction::List => {
            let session = structured_refactor::crunch_to_mantle_session();
            if ctx.json {
                let rendered =
                    serde_json::to_string_pretty(&vec![session]).map_err(|err| RunError::Internal(err.to_string()))?;
                println!("{rendered}");
            } else {
                println!("{} — {}", session.id, session.risk_summary);
            }
            Ok(())
        }
        RefactorAction::Plan {
            session,
            root,
            store_prefixes,
        } => {
            let root = match root {
                Some(root) => root,
                None => current_dir_or_error()?,
            };
            let plan = plan_refactor_session(&session, &root, &store_prefixes)?;
            presentation::refactor::print_refactor_plan(&plan, ctx.output_format())?;
            Ok(())
        }
        RefactorAction::Check {
            session,
            root,
            store_prefixes,
        } => {
            let root = match root {
                Some(root) => root,
                None => current_dir_or_error()?,
            };
            let plan = plan_refactor_session(&session, &root, &store_prefixes)?;
            presentation::refactor::print_refactor_plan(&plan, ctx.output_format())?;
            if plan.has_conflicts() {
                return Err(RunError::Reported(1));
            }
            Ok(())
        }
        RefactorAction::Apply {
            session,
            root,
            store_prefixes,
        } => {
            let session = session.ok_or_else(|| {
                RunError::Internal(
                    structured_refactor::RefactorError::MissingExplicitSession {
                        available: vec![structured_refactor::CRUNCH_TO_MANTLE_SESSION_ID],
                    }
                    .to_string(),
                )
            })?;
            let root = match root {
                Some(root) => root,
                None => current_dir_or_error()?,
            };
            match session.as_str() {
                structured_refactor::CRUNCH_TO_MANTLE_SESSION_ID => {
                    let plan = structured_refactor::apply_crunch_to_mantle(&root, &store_prefixes)
                        .map_err(|err| RunError::Internal(err.to_string()))?;
                    presentation::refactor::print_refactor_plan(&plan, ctx.output_format())
                }
                _ => Err(RunError::Internal(structured_refactor::RefactorError::UnknownSession(session).to_string())),
            }
        }
    }
}

fn plan_refactor_session(
    session: &str,
    root: &Path,
    store_prefixes: &[String],
) -> Result<structured_refactor::RefactorPlan, RunError> {
    match session {
        structured_refactor::CRUNCH_TO_MANTLE_SESSION_ID => {
            structured_refactor::plan_crunch_to_mantle(root, store_prefixes)
                .map_err(|error| RunError::Internal(error.to_string()))
        }
        _ => Err(RunError::Internal(
            structured_refactor::RefactorError::UnknownSession(session.to_string()).to_string(),
        )),
    }
}

fn run_transcript_command(action: TranscriptAction, ctx: &RunContext) -> Result<(), RunError> {
    match action {
        TranscriptAction::Run {
            transcript,
            output,
            mantle_bin,
            allow_in_place,
        } => transcript_cmd::cmd_transcript_run(transcript_cmd::TranscriptRunOptions {
            transcript,
            output,
            mantle_bin,
            allow_in_place,
            backend: ctx.store_backend,
            state_dir: &ctx.resolved_state_dir,
        }),
    }
}

fn run_doctor_command(
    ctx: &RunContext,
    profile: DoctorProfile,
    readiness_socket: Option<&Path>,
    repair: bool,
) -> Result<(), RunError> {
    let stale_fuse_repair =
        repair.then(|| crate::stale_fuse_reaper::reap_stale_sandbox_mounts(&ctx.resolved_state_dir));
    let mut doctor_result = operator_diagnostics::collect_doctor_report(operator_diagnostics::DoctorRequest {
        profile,
        store_dir: &ctx.store,
        state_dir: &ctx.resolved_state_dir,
    })
    .map_err(|error| RunError::Internal(format!("{}: {}", error.code, error.detail)))?;
    if let Some(repair_report) = stale_fuse_repair {
        if !repair_report.failed_unmounts.is_empty() {
            doctor_result.ok = false;
        }
        doctor_result.stale_fuse_repair = Some(repair_report);
    }
    let readiness = readiness_socket.map(remote_build::operation::query_readiness).transpose()?;
    let rendered_readiness = readiness
        .map(|report| serde_json::to_string(&report))
        .transpose()
        .map_err(|error| RunError::Internal(format!("rendering live service readiness: {error}")))?;
    presentation::diagnostics::emit_doctor_report(&doctor_result, ctx.output_format())?;
    if let Some(rendered) = rendered_readiness {
        eprintln!("{rendered}");
    }
    doctor_report_result(doctor_result.ok)
}

fn doctor_report_result(is_ok: bool) -> Result<(), RunError> {
    if is_ok { Ok(()) } else { Err(RunError::Reported(3)) }
}

fn run_stage0_inventory_command(ctx: &RunContext, output: &Path) -> Result<(), RunError> {
    let (output_path, inventory, risks) = bootstrap_operation::generate_inventory(output)?;
    let inventory_digest_blake3 = protected_exec::stage0_inventory_digest_blake3(&inventory);
    debug_assert!(output_path.is_absolute());
    debug_assert_eq!(inventory_digest_blake3.len(), blake3::OUT_LEN.saturating_mul(HEX_CHARS_PER_BYTE));
    if ctx.json {
        let risk_json = risks
            .iter()
            .map(|risk| {
                serde_json::json!({
                    "entry_id": risk.entry_id,
                    "path": risk.executable_path,
                    "risk": risk.risk.to_string(),
                })
            })
            .collect::<Vec<_>>();
        let rendered = serde_json::json!({
            "schema": "crunch-stage0-inventory-preflight-v1",
            "inventory_path": output_path,
            "inventory_digest_blake3": inventory_digest_blake3,
            "executable_entries": inventory.executable_entries.len(),
            "source_entries": inventory.source_entries.len(),
            "closure_risks": risk_json,
            "seed_input_policy": "explicit CRUNCH_STAGE0_SEED_* paths only; no PATH or /nix/store discovery",
        });
        println!("{}", serde_json::to_string_pretty(&rendered).map_err(|err| RunError::Internal(err.to_string()))?);
        return Ok(());
    }
    println!("stage0 inventory written: {}", output_path.display());
    println!("stage0 inventory digest: {inventory_digest_blake3}");
    println!("seed input policy: explicit CRUNCH_STAGE0_SEED_* paths only; no PATH or /nix/store discovery");
    println!("executable seed entries: {}", inventory.executable_entries.len());
    println!("source seed entries: {}", inventory.source_entries.len());
    for risk in risks {
        println!("seed closure risk: id={} path={} risk={}", risk.entry_id, risk.executable_path.display(), risk.risk,);
    }
    Ok(())
}

struct EvalCommandInput<'a> {
    file: &'a Path,
    import_paths: &'a [PathBuf],
    budget_policy: Option<&'a Path>,
    budget_report: Option<&'a Path>,
    roots: &'a [String],
    is_all_roots: bool,
    eval_cache_dir: Option<&'a Path>,
}

fn run_eval(input: EvalCommandInput<'_>) -> Result<(), RunError> {
    evaluation_cmd::run(&evaluation_cmd::EvalRunRequest {
        file: input.file,
        import_paths: input.import_paths,
        budget_policy: input.budget_policy,
        budget_report: input.budget_report,
        roots: input.roots,
        is_all_roots: input.is_all_roots,
        eval_cache_dir: input.eval_cache_dir,
    })
}

#[derive(Debug, Clone, Copy)]
struct NickelExportCommandInput<'a> {
    file: &'a Path,
    deps: &'a [PathBuf],
    import_paths: &'a [PathBuf],
    format: &'a str,
    out: Option<&'a Path>,
    evaluator_id: &'a str,
    evaluator_version: &'a str,
}

fn run_nickel_export_from_command(ctx: &RunContext, command: &Command) -> Result<(), RunError> {
    debug_assert!(ctx.store_prefix.starts_with('/'));
    debug_assert!(!ctx.resolved_state_dir.as_os_str().is_empty());
    let Command::Export {
        file,
        deps,
        import_paths,
        format,
        out,
        evaluator_id,
        evaluator_version,
    } = command
    else {
        return Err(RunError::Internal("Nickel export helper requires an export command".to_string()));
    };
    run_nickel_export_command(ctx, NickelExportCommandInput {
        file,
        deps,
        import_paths,
        format,
        out: out.as_deref(),
        evaluator_id,
        evaluator_version,
    })
}

fn run_nickel_export_command(ctx: &RunContext, input: NickelExportCommandInput<'_>) -> Result<(), RunError> {
    let root = current_dir_or_error()?;
    nickel_export::cmd_nickel_export(nickel_export::NickelExportOptions {
        root: &root,
        file: input.file,
        deps: input.deps,
        import_paths: input.import_paths,
        format: input.format,
        out: input.out,
        evaluator_id: input.evaluator_id,
        evaluator_version: input.evaluator_version,
        json: ctx.json,
    })
}

#[derive(Debug, Clone)]
struct BuildCommandInput<'a> {
    file: Option<&'a Path>,
    import_paths: &'a [PathBuf],
    fix: bool,
    fix_hashes: bool,
    plan: bool,
    watch: bool,
    incremental: bool,
    offline_source_preflight: bool,
    interchange_dir: Option<&'a Path>,
    offline_source_manifest: Option<&'a Path>,
    offline_source_manifest_blake3: Option<&'a str>,
    causal_trace: bool,
    compile_driver_runtime: Option<&'a Path>,
    rust_wait_diagnostics: Option<&'a Path>,
    rust_wait_wrapper: Option<&'a Path>,
    output_mode: BuildOutputMode,
    jobs: Option<u32>,
    substituters: &'a str,
    no_substitute: bool,
    signing_key: Option<&'a Path>,
    trusted_public_keys: &'a [String],
    trust_unsigned: bool,
    hermeticity: HermeticitySelection,
    remote_builder: Option<&'a str>,
    remote_ticket_fd: Option<i32>,
    remote_builder_program: Option<&'a Path>,
    remote_builder_args: &'a [String],
    trusted_builder_keys: &'a [String],
    remote_resource_requirements: Option<&'a Path>,
    remote_secret_request: remote_service_secrets::RemoteServiceSecretRequest,
    remote_build_time_secs: u64,
    remote_delta: bool,
    remote_observability_config: Option<&'a Path>,
    builder_pool: Option<&'a str>,
    builder_config: Option<&'a Path>,
    builder_ticket_fds: &'a [String],
    p2p_offload: p2p_pool_offload::P2pOffloadMode,
    p2p_pool_socket: &'a Path,
}

struct ParsedBuildRemoteFlags<'a> {
    offline_source_manifest: Option<&'a Path>,
    offline_source_manifest_blake3: Option<&'a str>,
    compile_driver_runtime: Option<&'a Path>,
    rust_wait_diagnostics: Option<&'a Path>,
    rust_wait_wrapper: Option<&'a Path>,
    remote_builder: Option<&'a str>,
    remote_ticket_fd: Option<i32>,
    remote_builder_program: Option<&'a Path>,
    remote_builder_args: &'a [String],
    trusted_builder_keys: &'a [String],
    remote_resource_requirements: Option<&'a Path>,
    remote_secret_request: remote_service_secrets::RemoteServiceSecretRequest,
    remote_build_time_secs: u64,
    remote_delta: bool,
    remote_observability_config: Option<&'a Path>,
    builder_pool: Option<&'a str>,
    builder_config: Option<&'a Path>,
    builder_ticket_fds: &'a [String],
}

fn parse_build_remote_flags(command: &Command) -> Result<ParsedBuildRemoteFlags<'_>, RunError> {
    let Command::Build {
        offline_source_manifest,
        offline_source_manifest_blake3,
        compile_driver_runtime,
        rust_wait_diagnostics,
        rust_wait_wrapper,
        builder,
        ticket_fd,
        builder_program,
        builder_args,
        trusted_builder_keys,
        remote_resource_requirements,
        remote_secret_manifest,
        remote_secret_profile,
        remote_secret_provider,
        remote_build_time_secs,
        remote_delta,
        remote_observability_config,
        builder_pool,
        builder_config,
        builder_ticket_fds,
        ..
    } = command
    else {
        return Err(RunError::Internal("build helper requires a build command".to_string()));
    };
    if remote_secret_manifest.as_os_str().is_empty() {
        return Err(RunError::Build("--remote-secret-manifest must not be empty".to_string()));
    }
    if remote_secret_profile.is_empty() {
        return Err(RunError::Build("--remote-secret-profile must not be empty".to_string()));
    }
    if remote_secret_provider.is_empty() {
        return Err(RunError::Build("--remote-secret-provider must not be empty".to_string()));
    }
    let parsed = ParsedBuildRemoteFlags {
        offline_source_manifest: offline_source_manifest.as_deref(),
        offline_source_manifest_blake3: offline_source_manifest_blake3.as_deref(),
        compile_driver_runtime: compile_driver_runtime.as_deref(),
        rust_wait_diagnostics: rust_wait_diagnostics.as_deref(),
        rust_wait_wrapper: rust_wait_wrapper.as_deref(),
        remote_builder: builder.as_deref(),
        remote_ticket_fd: *ticket_fd,
        remote_builder_program: builder_program.as_deref(),
        remote_builder_args: builder_args,
        trusted_builder_keys,
        remote_resource_requirements: remote_resource_requirements.as_deref(),
        remote_secret_request: remote_service_secrets::RemoteServiceSecretRequest {
            manifest_path: remote_secret_manifest.clone(),
            profile: remote_secret_profile.clone(),
            provider: remote_secret_provider.clone(),
        },
        remote_build_time_secs: *remote_build_time_secs,
        remote_delta: *remote_delta,
        remote_observability_config: remote_observability_config.as_deref(),
        builder_pool: builder_pool.as_deref(),
        builder_config: builder_config.as_deref(),
        builder_ticket_fds,
    };
    debug_assert!(!parsed.remote_secret_request.manifest_path.as_os_str().is_empty());
    debug_assert!(!parsed.remote_secret_request.profile.is_empty());
    debug_assert!(!parsed.remote_secret_request.provider.is_empty());
    Ok(parsed)
}

struct ParsedBuildTrustFlags<'a> {
    signing_key: Option<&'a Path>,
    trusted_public_keys: &'a [String],
    trust_unsigned: bool,
    hermeticity: HermeticitySelection,
}

fn parse_build_trust_flags(command: &Command) -> Result<ParsedBuildTrustFlags<'_>, RunError> {
    let Command::Build {
        signing_key,
        trusted_public_keys,
        trust_unsigned,
        strict_hermetic,
        impure,
        ..
    } = command
    else {
        return Err(RunError::Internal("build helper requires a build command".to_string()));
    };
    let parsed = ParsedBuildTrustFlags {
        signing_key: signing_key.as_deref(),
        trusted_public_keys,
        trust_unsigned: *trust_unsigned,
        hermeticity: HermeticitySelection {
            strict_hermetic: *strict_hermetic,
            impure: *impure,
        },
    };
    debug_assert!(matches!(command, Command::Build { .. }));
    debug_assert_eq!(parsed.trust_unsigned, *trust_unsigned);
    Ok(parsed)
}

fn build_command_input<'a>(ctx: &'a RunContext, command: &'a Command) -> Result<BuildCommandInput<'a>, RunError> {
    debug_assert!(ctx.store_prefix.starts_with('/'));
    debug_assert!(!ctx.resolved_state_dir.as_os_str().is_empty());
    let remote = parse_build_remote_flags(command)?;
    let trust = parse_build_trust_flags(command)?;
    let Command::Build {
        file,
        import_paths,
        fix,
        fix_hashes,
        plan,
        watch,
        incremental,
        offline_source_preflight,
        interchange_dir,
        causal_trace,
        evaluation_stream,
        jobs,
        substituters,
        no_substitute,
        p2p_offload,
        p2p_pool_socket,
        ..
    } = command
    else {
        return Err(RunError::Internal("build helper requires a build command".to_string()));
    };
    let output_mode = if *evaluation_stream {
        BuildOutputMode::EvaluationStream
    } else {
        ctx.output_mode()
    };
    Ok(BuildCommandInput {
        file: file.as_deref(),
        import_paths,
        fix: *fix,
        fix_hashes: *fix_hashes,
        plan: *plan,
        watch: *watch,
        incremental: *incremental,
        offline_source_preflight: *offline_source_preflight,
        offline_source_manifest: remote.offline_source_manifest,
        offline_source_manifest_blake3: remote.offline_source_manifest_blake3,
        interchange_dir: interchange_dir.as_deref(),
        causal_trace: *causal_trace,
        compile_driver_runtime: remote.compile_driver_runtime,
        rust_wait_diagnostics: remote.rust_wait_diagnostics,
        rust_wait_wrapper: remote.rust_wait_wrapper,
        output_mode,
        jobs: *jobs,
        substituters,
        no_substitute: *no_substitute,
        signing_key: trust.signing_key,
        trusted_public_keys: trust.trusted_public_keys,
        trust_unsigned: trust.trust_unsigned,
        hermeticity: trust.hermeticity,
        remote_builder: remote.remote_builder,
        remote_ticket_fd: remote.remote_ticket_fd,
        remote_builder_program: remote.remote_builder_program,
        remote_builder_args: remote.remote_builder_args,
        trusted_builder_keys: remote.trusted_builder_keys,
        remote_resource_requirements: remote.remote_resource_requirements,
        remote_secret_request: remote.remote_secret_request,
        remote_build_time_secs: remote.remote_build_time_secs,
        remote_delta: remote.remote_delta,
        remote_observability_config: remote.remote_observability_config,
        builder_pool: remote.builder_pool,
        builder_config: remote.builder_config,
        builder_ticket_fds: remote.builder_ticket_fds,
        p2p_offload: *p2p_offload,
        p2p_pool_socket: p2p_pool_socket.as_path(),
    })
}

fn run_build_from_command(ctx: &RunContext, command: &Command) -> Result<(), RunError> {
    debug_assert!(ctx.store_prefix.starts_with('/'));
    debug_assert!(!ctx.store.as_os_str().is_empty());
    let input = build_command_input(ctx, command)?;
    run_build_command(ctx, input)
}

fn select_hermeticity_mode(selection: HermeticitySelection) -> Result<crunch_pipeline::HermeticityMode, RunError> {
    match (selection.strict_hermetic, selection.impure) {
        (true, true) => Err(RunError::Internal("--strict-hermetic and --impure are mutually exclusive".to_string())),
        (true, false) => Ok(crunch_pipeline::HermeticityMode::Strict),
        (false, true) => Ok(crunch_pipeline::HermeticityMode::Impure),
        (false, false) => Ok(crunch_pipeline::HermeticityMode::Practical),
    }
}

struct PreparedBuildCommand<'a> {
    ctx: &'a RunContext,
    target: project_build::BuildTarget,
    import_path_args: &'a [PathBuf],
    fix: bool,
    fix_hashes: bool,
    watch: bool,
    incremental: bool,
    plan: bool,
    offline_source_preflight: bool,
    offline_source_manifest: Option<&'a Path>,
    offline_source_manifest_blake3: Option<&'a str>,
    interchange_dir: Option<&'a Path>,
    causal_trace: bool,
    compile_driver_runtime: Option<crunch_build::compile_driver::CompileDriverRuntime>,
    rust_wait_runtime: Option<crunch_rustc_wrapper::waits::RuntimeOptions>,
    output_mode: BuildOutputMode,
    max_jobs: u32,
    substituter_urls: Vec<String>,
    signing_key: Option<&'a Path>,
    parsed_trusted: Option<Vec<nix_compat::narinfo::VerifyingKey>>,
    trust_unsigned: bool,
    hermeticity_mode: crunch_pipeline::HermeticityMode,
    remote_plan_facts: Option<realization_routing::RemoteBuilderPlanFacts>,
    remote_selection: Option<RemoteBuildSelection>,
    pool_executor_factory: Option<std::sync::Arc<dyn crunch_pipeline::PoolExecutorFactory>>,
    p2p_offload: p2p_pool_offload::P2pOffloadMode,
    p2p_pool_socket: &'a Path,
}

fn validate_watch_build_input(input: &BuildCommandInput<'_>) -> Result<(), RunError> {
    if !input.watch {
        return Ok(());
    }
    debug_assert!(input.watch);
    let has_remote_builder_option = input.builder_pool.is_some()
        || input.remote_builder.is_some()
        || input.remote_ticket_fd.is_some()
        || input.remote_builder_program.is_some();
    let has_remote_auth_option = !input.remote_builder_args.is_empty()
        || !input.trusted_builder_keys.is_empty()
        || input.remote_observability_config.is_some()
        || input.remote_delta;
    let has_custom_remote_secret = input.remote_build_time_secs != remote_build::DEFAULT_TICKET_BUILD_TIME_SECS
        || input.remote_secret_request.manifest_path != Path::new("secretspec.toml")
        || input.remote_secret_request.profile != remote_service_secrets::REMOTE_SECRET_PRODUCTION_PROFILE
        || input.remote_secret_request.provider != remote_service_secrets::REMOTE_SYSTEMD_CREDENTIAL_PROVIDER;
    if has_remote_builder_option || has_remote_auth_option || has_custom_remote_secret {
        return Err(RunError::Build(
            "--watch requires local execution; remote builder options are unsupported".to_string(),
        ));
    }
    if input.hermeticity.impure {
        return Err(RunError::Build("--watch cannot use --impure host execution".to_string()));
    }
    let is_watch_mode_disallowed = input.fix
        || input.fix_hashes
        || input.plan
        || input.offline_source_preflight
        || input.interchange_dir.is_some();
    if is_watch_mode_disallowed || input.causal_trace || input.output_mode != BuildOutputMode::Human {
        return Err(RunError::Build("--watch supports only human, local file builds without --fix, --plan, source preflight, interchange, or causal trace".to_string()));
    }
    if !matches!(project_build::parse_build_target(input.file), project_build::BuildTarget::File(_)) {
        return Err(RunError::Build("--watch requires an explicit file-backed Nickel target".to_string()));
    }
    debug_assert_eq!(input.output_mode, BuildOutputMode::Human);
    Ok(())
}

fn validate_pool_build_input(
    input: &BuildCommandInput<'_>,
    resource_requirements: Option<&remote_build::RemoteResourceRequirements>,
) -> Result<(), RunError> {
    if input.builder_pool.is_some() {
        if input.hermeticity.impure {
            return Err(RunError::Build(
                "--builder-pool requires native immutable execution; --impure is unsupported".to_string(),
            ));
        }
        if input.output_mode == BuildOutputMode::EvaluationStream {
            return Err(RunError::Build("--builder-pool does not support --evaluation-stream".to_string()));
        }
    }
    if resource_requirements.is_some() && input.remote_builder.is_none() && input.builder_pool.is_none() {
        return Err(RunError::Build("--remote-resource-requirements requires --builder or --builder-pool".to_string()));
    }
    Ok(())
}

fn resolve_pool_executor_factory(
    ctx: &RunContext,
    input: &BuildCommandInput<'_>,
    resource_requirements: Option<remote_build::RemoteResourceRequirements>,
) -> Result<Option<std::sync::Arc<dyn crunch_pipeline::PoolExecutorFactory>>, RunError> {
    debug_assert!(ctx.store_prefix.starts_with('/'));
    if input.plan {
        if let (Some(pool_id), Some(farm_path)) = (input.builder_pool, input.builder_config) {
            let bindings = ctx.required_remote_binding()?;
            crate::remote_build::pool_factory::plan_pool_selection(farm_path, pool_id, bindings)?;
        }
        return Ok(None);
    }
    debug_assert!(!input.plan);
    match (input.builder_pool, input.builder_config) {
        (Some(pool_id), Some(farm_path)) => {
            let bindings = ctx.required_remote_binding()?;
            let factory = crate::remote_build::pool_factory::plan_pool_factory(
                crate::remote_build::pool_factory::PoolFactoryInput {
                    farm_path,
                    pool_id,
                    bindings,
                    ticket_fds: input.builder_ticket_fds,
                    store_prefix: &ctx.store_prefix,
                    state_dir: &ctx.resolved_state_dir,
                    now_unix_s: unix_time_now_s()?,
                    build_time_limit_secs: input.remote_build_time_secs,
                    preferences: vec![
                        crunch_remote_core::resource::PlacementPreference::ResourceFit,
                        crunch_remote_core::resource::PlacementPreference::LocalityTransfer,
                    ],
                    resource_requirements,
                },
            )?;
            Ok(Some(std::sync::Arc::new(factory) as std::sync::Arc<dyn crunch_pipeline::PoolExecutorFactory>))
        }
        (None, None) => Ok(None),
        _ => Err(RunError::Build("--builder-pool requires --builder-config and --builder-ticket-fd".to_string())),
    }
}

fn run_build_command<'a>(ctx: &'a RunContext, input: BuildCommandInput<'a>) -> Result<(), RunError> {
    debug_assert!(ctx.store_prefix.starts_with('/'));
    debug_assert!(!ctx.store.as_os_str().is_empty());
    validate_watch_build_input(&input)?;
    let resource_requirements = input
        .remote_resource_requirements
        .map(crate::remote_build::demand::load_declared_requirements)
        .transpose()
        .map_err(RunError::Internal)?;
    validate_pool_build_input(&input, resource_requirements.as_ref())?;
    build_application::preflight_backend(
        ctx.store_backend,
        &ctx.resolved_state_dir,
        &ctx.store_prefix,
        &ctx.base_state_dirs,
        ctx.store_source_admission().as_deref(),
    )?;
    let pool_executor_factory = resolve_pool_executor_factory(ctx, &input, resource_requirements)?;
    let mut prepared = prepare_build_command(ctx, input)?;
    prepared.pool_executor_factory = pool_executor_factory;
    prepared.rust_wait_runtime = prepared.rust_wait_runtime.take().and_then(|runtime| {
        match crunch_rustc_wrapper::observed_process::private_dir(&runtime.directory) {
            Ok(()) => Some(runtime),
            Err(error) => {
                tracing::warn!(%error, "Rust wait root unavailable; ordinary build is unchanged and old sidecars are not reused");
                None
            }
        }
    });
    let result = match &prepared.target {
        project_build::BuildTarget::File(path) => run_file_build_target(&prepared, path),
        project_build::BuildTarget::ProjectDefault | project_build::BuildTarget::Selector(_) => {
            run_project_build_target(&prepared)
        }
    };
    if let Some(runtime) = &prepared.rust_wait_runtime {
        finish_rust_wait_selection(runtime, &result);
    }
    result
}

fn finish_rust_wait_selection(runtime: &crunch_rustc_wrapper::waits::RuntimeOptions, result: &Result<(), RunError>) {
    debug_assert!(!runtime.directory.as_os_str().is_empty());
    let is_published = fs::read_dir(&runtime.directory).ok().is_some_and(|entries| {
        entries
            .take(crunch_rustc_wrapper::waits::MAX_UNITS.saturating_add(1))
            .filter_map(Result::ok)
            .any(|entry| {
                entry.file_type().is_ok_and(|kind| kind.is_dir())
                    && fs::symlink_metadata(entry.path().join("rust-waits.json"))
                        .is_ok_and(|metadata| metadata.is_file())
            })
    });
    if is_published {
        return;
    }
    debug_assert!(!is_published);
    let observation = (|| -> Result<(), std::io::Error> {
        use rand::RngCore as _;
        let root = tempfile::Builder::new().prefix("unavailable-").tempdir_in(&runtime.directory)?;
        let mut nonce = [0u8; 32];
        rand::thread_rng().fill_bytes(&mut nonce);
        let invocation = crunch_rustc_wrapper::waits::Digest::from_slice(&nonce);
        let mut collector =
            crunch_rustc_wrapper::waits::NativeWaitCollector::start(root.path(), invocation.clone(), invocation)?;
        collector.observation_lost();
        let outcome = match result {
            Ok(()) => crunch_rustc_wrapper::waits::RunOutcome::Success,
            Err(RunError::Build(_)) => crunch_rustc_wrapper::waits::RunOutcome::Rejected,
            Err(_) => crunch_rustc_wrapper::waits::RunOutcome::Infrastructure,
        };
        let wait_result = collector.finish(outcome);
        let retained = root.keep();
        tracing::warn!(directory = %retained.display(), "No current Rust process observation was available; cache reuse and unsupported roots do not mint compiler attempts");
        if wait_result.publication_error.is_some() {
            return Err(std::io::Error::other("unavailable Rust wait report publication failed"));
        }
        Ok(())
    })();
    if let Err(error) = observation {
        tracing::warn!(%error, "Rust wait diagnostics unavailable; ordinary build outcome is unchanged");
    }
}

fn validate_offline_vendor_build_input(ctx: &RunContext, input: &BuildCommandInput<'_>) -> Result<(), RunError> {
    if input.compile_driver_runtime.is_some()
        && (input.plan
            || input.watch
            || input.remote_builder.is_some()
            || input.hermeticity.strict_hermetic
            || input.offline_source_manifest.is_some())
    {
        return Err(RunError::Build(
            "--compile-driver-runtime requires local non-proof execution without --plan or --watch".into(),
        ));
    }
    if input.offline_source_manifest.is_some() != input.offline_source_manifest_blake3.is_some() {
        return Err(RunError::Internal(
            "offline vendor cache requires both manifest path and out-of-band BLAKE3".to_string(),
        ));
    }
    debug_assert_eq!(input.offline_source_manifest.is_some(), input.offline_source_manifest_blake3.is_some());
    if input.offline_source_manifest.is_none() {
        return Ok(());
    }
    debug_assert!(input.offline_source_manifest.is_some());
    let has_forbidden_offline_flag = !input.no_substitute
        || !input.hermeticity.strict_hermetic
        || input.trust_unsigned
        || input.signing_key.is_none()
        || input.trusted_public_keys.is_empty()
        || !ctx.base_state_dirs.is_empty()
        || input.fix
        || input.fix_hashes
        || input.plan
        || input.watch
        || input.remote_builder.is_some()
        || input.output_mode == BuildOutputMode::EvaluationStream;
    if has_forbidden_offline_flag {
        return Err(RunError::Internal(
            "offline vendor cache requires a local strict no-substitute build without unsigned state overlays, explicit signing and trusted public keys, and no unsigned escape hatch"
                .to_string(),
        ));
    }
    Ok(())
}

fn prepare_remote_build_selection_for_command(
    ctx: &RunContext,
    input: &BuildCommandInput<'_>,
) -> Result<(Option<realization_routing::RemoteBuilderPlanFacts>, Option<RemoteBuildSelection>), RunError> {
    debug_assert!(ctx.store_prefix.starts_with('/'));
    let remote_plan_facts =
        remote_plan_facts_for_cli(input.remote_builder, input.remote_ticket_fd.is_some(), input.trusted_builder_keys)?;
    let requirements = input
        .remote_resource_requirements
        .map(remote_build::demand::load_declared_requirements)
        .transpose()
        .map_err(RunError::Internal)?;
    let mut remote_selection = if input.plan && requirements.is_none() {
        None
    } else {
        remote_build_selection(
            RemoteBuildSelectionInput {
                builder: input.remote_builder,
                ticket_fd: input.remote_ticket_fd,
                builder_program: input.remote_builder_program,
                builder_args: input.remote_builder_args,
                trusted_builder_keys: input.trusted_builder_keys,
                secret_request: &input.remote_secret_request,
                build_time_limit_secs: input.remote_build_time_secs,
                remote_delta: input.remote_delta,
                observability_config_path: input.remote_observability_config,
            },
            ctx,
            None,
        )?
    };
    if let Some(selection) = remote_selection.as_mut() {
        selection.resource_requirements = requirements;
    }
    if remote_selection.is_some() && (input.fix || input.fix_hashes) {
        return Err(RunError::Internal("remote build dispatch does not support --fix or --fix-hashes yet".to_string()));
    }
    debug_assert!(remote_selection.is_none() || (!input.fix && !input.fix_hashes));
    Ok((remote_plan_facts, remote_selection))
}

fn prepare_build_command<'a>(
    ctx: &'a RunContext,
    input: BuildCommandInput<'a>,
) -> Result<PreparedBuildCommand<'a>, RunError> {
    debug_assert!(ctx.store_prefix.starts_with('/'));
    validate_offline_vendor_build_input(ctx, &input)?;
    let compile_driver_runtime =
        input.compile_driver_runtime.map(build_application::read_compile_driver_runtime).transpose()?;
    let rust_wait_runtime = input.rust_wait_diagnostics.map(|directory| crunch_rustc_wrapper::waits::RuntimeOptions {
        directory: directory.to_path_buf(),
        wrapper: input.rust_wait_wrapper.map(Path::to_path_buf),
        native_units: input
            .rust_wait_wrapper
            .is_none()
            .then(|| std::sync::Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::new()))),
    });
    let substituter_urls = if input.no_substitute {
        Vec::new()
    } else {
        cache_substitution::split_substituter_urls(input.substituters)
    };
    debug_assert!(!input.no_substitute || substituter_urls.is_empty());
    debug_assert!(substituter_urls.iter().all(|url| !url.is_empty() && url.trim() == url.as_str()));
    let (remote_plan_facts, remote_selection) = prepare_remote_build_selection_for_command(ctx, &input)?;
    Ok(PreparedBuildCommand {
        ctx,
        target: project_build::parse_build_target(input.file),
        import_path_args: input.import_paths,
        fix: input.fix,
        fix_hashes: input.fix_hashes,
        watch: input.watch,
        incremental: input.incremental,
        plan: input.plan,
        offline_source_preflight: input.offline_source_preflight,
        offline_source_manifest: input.offline_source_manifest,
        offline_source_manifest_blake3: input.offline_source_manifest_blake3,
        interchange_dir: input.interchange_dir,
        causal_trace: input.causal_trace,
        compile_driver_runtime,
        rust_wait_runtime,
        output_mode: input.output_mode,
        max_jobs: crunch_pipeline::resolve_max_jobs(input.jobs),
        substituter_urls,
        signing_key: input.signing_key,
        parsed_trusted: trusted_keys::parse_trusted_public_keys(input.trusted_public_keys)?,
        trust_unsigned: input.trust_unsigned,
        hermeticity_mode: select_hermeticity_mode(input.hermeticity)?,
        remote_plan_facts,
        remote_selection,
        pool_executor_factory: None,
        p2p_offload: input.p2p_offload,
        p2p_pool_socket: input.p2p_pool_socket,
    })
}

fn signed_offline_vendor_overrides(
    prepared: &PreparedBuildCommand<'_>,
) -> Result<Vec<crunch_build::FetchSourceOverride>, RunError> {
    let (Some(path), Some(digest)) = (prepared.offline_source_manifest, prepared.offline_source_manifest_blake3) else {
        return Ok(Vec::new());
    };
    source_bundle::offline_vendor_cache_overrides(
        path,
        digest,
        &prepared.ctx.resolved_state_dir,
        &prepared.ctx.store,
        &prepared.ctx.store_prefix,
        prepared.ctx.store_backend,
        prepared.parsed_trusted.as_deref().unwrap_or(&[]),
    )
}

fn run_file_build_target(prepared: &PreparedBuildCommand<'_>, path: &Path) -> Result<(), RunError> {
    debug_assert!(prepared.ctx.store_prefix.starts_with('/'));
    debug_assert!(!path.as_os_str().is_empty());
    let nickel_search_dirs = build_import_paths(prepared.import_path_args)?;
    let trust = source_bundle::SourceStoreTrust {
        output_dir: &prepared.ctx.store,
        backend: prepared.ctx.store_backend,
        trusted_keys: prepared.parsed_trusted.as_deref().unwrap_or(&[]),
    };
    let source_preflight = run_offline_source_preflight_if_requested(OfflineSourcePreflightRequest {
        enabled: prepared.offline_source_preflight,
        file: path,
        import_entries: &nickel_search_dirs,
        state_dir: &prepared.ctx.resolved_state_dir,
        store_prefix: &prepared.ctx.store_prefix,
        trust: Some(&trust),
        output_mode: prepared.output_mode,
    })?;
    let source_fetch_plan =
        if prepared.offline_source_preflight && !prepared.plan && prepared.remote_selection.is_none() {
            Some(source_bundle::source_fetch_override_plan_for_file(
                path,
                &nickel_search_dirs,
                &prepared.ctx.resolved_state_dir,
                &prepared.ctx.store_prefix,
                Some(&trust),
            )?)
        } else {
            None
        };
    if prepared.plan {
        return run_file_build_plan(prepared, path, &nickel_search_dirs, source_preflight.as_ref());
    }
    if let Some(selection) = &prepared.remote_selection {
        return run_remote_build_command(RemoteBuildCommandRequest {
            selection,
            source: RemoteBuildSource::File(path),
            import_entries: &nickel_search_dirs,
            ctx: prepared.ctx,
        });
    }
    if prepared.p2p_offload != p2p_pool_offload::P2pOffloadMode::Never
        && !prepared.watch
        && !prepared.fix
        && !prepared.fix_hashes
        && prepared.pool_executor_factory.is_none()
        && let Some(report) = p2p_pool_offload::try_p2p_pool_offload(
            prepared.p2p_offload,
            prepared.p2p_pool_socket,
            path,
            &prepared.ctx.store,
        )?
    {
        return p2p_pool_offload::emit_p2p_offload_report(&report, prepared.output_mode);
    }
    run_local_file_build(prepared, path, &nickel_search_dirs, source_fetch_plan.as_ref())
}

fn run_file_build_plan(
    prepared: &PreparedBuildCommand<'_>,
    path: &Path,
    import_entries: &[OsString],
    source_preflight: Option<&source_bundle::SourceOfflinePreflightReport>,
) -> Result<(), RunError> {
    build_plan::cmd_build_plan(build_plan::BuildPlanConfig {
        file: path,
        import_paths: import_entries,
        output_dir: &prepared.ctx.store,
        state_dir: &prepared.ctx.resolved_state_dir,
        backend: prepared.ctx.store_backend,
        base_state_dirs: &prepared.ctx.base_state_dirs,
        source_admission: prepared.ctx.store_source_admission().as_ref(),
        store_dir: &prepared.ctx.store_prefix,
        substituter_urls: &prepared.substituter_urls,
        signing_key_path: prepared.signing_key,
        trusted_public_keys: prepared.parsed_trusted.as_deref(),
        trust_unsigned: prepared.trust_unsigned,
        hermeticity_mode: prepared.hermeticity_mode,
        remote_builder: prepared.remote_plan_facts.as_ref(),
        remote_placement: prepared.remote_selection.as_ref(),
        source_preflight,
        output_mode: prepared.output_mode,
    })
}

fn local_watch_build_config<'a>(
    prepared: &'a PreparedBuildCommand<'a>,
    path: &'a Path,
    import_entries: &'a [OsString],
) -> build_cmd::LocalBuildCommandConfig<'a> {
    build_cmd::LocalBuildCommandConfig {
        file: path,
        import_paths: import_entries,
        output_dir: &prepared.ctx.store,
        state_dir: &prepared.ctx.resolved_state_dir,
        store_dir: &prepared.ctx.store_prefix,
        backend: prepared.ctx.store_backend,
        verbose: prepared.ctx.verbose,
        max_jobs: prepared.max_jobs,
        substituter_urls: &prepared.substituter_urls,
        signing_key_path: prepared.signing_key,
        trusted_public_keys: prepared.parsed_trusted.as_deref(),
        trust_unsigned: prepared.trust_unsigned,
        hermeticity_mode: prepared.hermeticity_mode,
        base_state_dirs: prepared.ctx.base_state_dirs.clone(),
        source_admission: prepared.ctx.store_source_admission(),
    }
}

fn run_local_file_build(
    prepared: &PreparedBuildCommand<'_>,
    path: &Path,
    import_entries: &[OsString],
    source_fetch_plan: Option<&source_bundle::SourceFetchOverridePlan>,
) -> Result<(), RunError> {
    mark_test_local_route_entry()?;
    debug_assert!(prepared.max_jobs > 0);
    debug_assert!(prepared.ctx.store_prefix.starts_with('/'));
    debug_assert!(!path.as_os_str().is_empty());
    if prepared.watch {
        return build_cmd::cmd_build_watch(
            local_watch_build_config(prepared, path, import_entries),
            prepared.incremental,
        );
    }
    let source_overrides = source_bundle::merge_source_fetch_overrides(
        source_fetch_plan.map(|plan| plan.overrides.clone()).unwrap_or_default(),
        signed_offline_vendor_overrides(prepared)?,
    )?;
    let fix_hashes_source = prepared.fix_hashes.then_some(path);
    if !source_overrides.is_empty() || fix_hashes_source.is_some() {
        return build_cmd::cmd_build_with_source_fetch_overrides_and_fix_hashes(
            path,
            import_entries,
            &prepared.ctx.store,
            &prepared.ctx.resolved_state_dir,
            &prepared.ctx.resolved_log_dir,
            &prepared.ctx.store_prefix,
            prepared.ctx.store_backend,
            prepared.ctx.verbose,
            prepared.fix,
            fix_hashes_source,
            prepared.max_jobs,
            &prepared.substituter_urls,
            prepared.signing_key,
            prepared.parsed_trusted.as_deref(),
            prepared.trust_unsigned,
            prepared.hermeticity_mode,
            prepared.output_mode,
            prepared.interchange_dir,
            prepared.causal_trace,
            source_overrides,
            prepared.ctx.base_state_dirs.clone(),
            None,
            prepared.compile_driver_runtime.clone(),
            prepared.rust_wait_runtime.clone(),
            prepared.ctx.store_source_admission(),
            prepared.pool_executor_factory.clone(),
        );
    }
    build_cmd::cmd_build(
        path,
        import_entries,
        &prepared.ctx.store,
        &prepared.ctx.resolved_state_dir,
        &prepared.ctx.resolved_log_dir,
        &prepared.ctx.store_prefix,
        prepared.ctx.store_backend,
        prepared.ctx.verbose,
        prepared.fix,
        prepared.max_jobs,
        &prepared.substituter_urls,
        prepared.signing_key,
        prepared.parsed_trusted.as_deref(),
        prepared.trust_unsigned,
        prepared.hermeticity_mode,
        prepared.output_mode,
        prepared.interchange_dir,
        prepared.causal_trace,
        prepared.compile_driver_runtime.clone(),
        prepared.rust_wait_runtime.clone(),
        prepared.ctx.store_source_admission(),
        prepared.pool_executor_factory.clone(),
    )
}

fn run_project_build_target(prepared: &PreparedBuildCommand<'_>) -> Result<(), RunError> {
    debug_assert!(prepared.ctx.store_prefix.starts_with('/'));
    debug_assert!(!matches!(prepared.target, project_build::BuildTarget::File(_)));
    if prepared.p2p_offload == p2p_pool_offload::P2pOffloadMode::Always && !prepared.plan {
        return Err(RunError::Build("--p2p-offload=always requires an explicit .ncl file target".to_string()));
    }
    let cwd = current_dir_or_error()?;
    let resolved = build_application::resolve_project_target(&prepared.target, &cwd, prepared.import_path_args)?;
    let expr = project_build::generate_extraction_expr(&resolved.root_file, &resolved.target);
    let root_registration = build_application::project_output_root_registration(&resolved)?;
    let mut nickel_search_dirs = build_import_paths(&[])?;
    nickel_search_dirs.extend(resolved.import_paths);
    let trust = source_bundle::SourceStoreTrust {
        output_dir: &prepared.ctx.store,
        backend: prepared.ctx.store_backend,
        trusted_keys: prepared.parsed_trusted.as_deref().unwrap_or(&[]),
    };
    let source_preflight = run_offline_source_preflight_for_expr_if_requested(OfflineExprPreflightRequest {
        enabled: prepared.offline_source_preflight,
        expr: &expr,
        import_entries: &nickel_search_dirs,
        state_dir: &prepared.ctx.resolved_state_dir,
        store_prefix: &prepared.ctx.store_prefix,
        trust: Some(&trust),
        output_mode: prepared.output_mode,
    })?;
    let source_fetch_plan = source_fetch_override_plan_for_expr_if_requested(ExprFetchOverridePlanRequest {
        is_enabled: prepared.offline_source_preflight && !prepared.plan && prepared.remote_selection.is_none(),
        expr: &expr,
        import_paths: &nickel_search_dirs,
        state_dir: &prepared.ctx.resolved_state_dir,
        store_prefix: &prepared.ctx.store_prefix,
        trust: Some(&trust),
    })?;
    if prepared.plan {
        return build_plan_from_expr(InlineBuildPlanRequest {
            expr: &expr,
            import_entries: &nickel_search_dirs,
            prepared,
            source_preflight: source_preflight.as_ref(),
        });
    }
    if let Some(selection) = &prepared.remote_selection {
        return run_remote_build_command(RemoteBuildCommandRequest {
            selection,
            source: RemoteBuildSource::Expr(&expr),
            import_entries: &nickel_search_dirs,
            ctx: prepared.ctx,
        });
    }
    let source_overrides = source_bundle::merge_source_fetch_overrides(
        source_fetch_plan.as_ref().map(|plan| plan.overrides.clone()).unwrap_or_default(),
        signed_offline_vendor_overrides(prepared)?,
    )?;
    build_from_expr(InlineBuildRequest {
        expr: &expr,
        import_entries: &nickel_search_dirs,
        prepared,
        source_fetch_overrides: source_overrides,
        root_registration,
        fix_hashes_source: prepared.fix_hashes.then_some(resolved.root_file.as_path()),
    })
}

#[derive(Clone)]
pub(crate) struct RemoteBuildSelection {
    pub(crate) options: remote_build::RemoteClientBuildOptions,
    pub(crate) endpoint_binding_config: std::sync::Arc<remote_build::endpoint_config::RemoteEndpointBindingConfig>,
    pub(crate) worker_generation: u64,
    pub(crate) worker_concurrency: u32,
    pub(crate) resource_inventory: Option<crunch_build::distributed::RemoteWorkerResourceInventory>,
    pub(crate) resource_requirements: Option<remote_build::RemoteResourceRequirements>,
    pub(crate) telemetry: remote_telemetry_export::RemoteTelemetryExportConfig,
    pub(crate) failure_debug: crunch_build::distributed::RemoteFailureDebugPolicy,
    pub(crate) trace_context: Option<remote_trace_context::RemoteTraceContext>,
    pub(crate) trace_health: remote_trace_context::RemoteTraceContextHealth,
}

fn remote_plan_facts_for_cli(
    builder: Option<&str>,
    is_ticket_fd_present: bool,
    trusted_builder_keys: &[String],
) -> Result<Option<realization_routing::RemoteBuilderPlanFacts>, RunError> {
    let trusted_output_key_count = u32::try_from(trusted_builder_keys.len()).map_err(|_| {
        RunError::Internal(format!(
            "trusted remote builder key count does not fit in u32: {}",
            trusted_builder_keys.len()
        ))
    })?;
    Ok(realization_routing::RemoteBuilderPlanFacts::cli_configured(
        builder,
        is_ticket_fd_present,
        trusted_output_key_count,
    ))
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct RemoteBuildSelectionInput<'a> {
    pub(crate) builder: Option<&'a str>,
    pub(crate) ticket_fd: Option<i32>,
    pub(crate) builder_program: Option<&'a Path>,
    pub(crate) builder_args: &'a [String],
    pub(crate) trusted_builder_keys: &'a [String],
    pub(crate) secret_request: &'a remote_service_secrets::RemoteServiceSecretRequest,
    pub(crate) build_time_limit_secs: u64,
    pub(crate) remote_delta: bool,
    pub(crate) observability_config_path: Option<&'a Path>,
}

impl RemoteBuildSelectionInput<'_> {
    fn is_disabled(self) -> bool {
        [
            self.builder.is_none(),
            self.ticket_fd.is_none(),
            self.builder_program.is_none(),
            self.builder_args.is_empty(),
        ]
        .into_iter()
        .all(|is_absent| is_absent)
    }
}

struct RemoteSelectionAssemblyInput<'a> {
    input: RemoteBuildSelectionInput<'a>,
    ctx: &'a RunContext,
    builder: &'a str,
    endpoint_binding_config: std::sync::Arc<remote_build::endpoint_config::RemoteEndpointBindingConfig>,
    endpoint_binding: crunch_remote_core::endpoint::EndpointBinding,
    ticket: remote_build::RemoteTicketCredential,
}

fn assemble_remote_build_selection(
    assembly: RemoteSelectionAssemblyInput<'_>,
) -> Result<RemoteBuildSelection, RunError> {
    let RemoteSelectionAssemblyInput {
        input,
        ctx,
        builder,
        endpoint_binding_config,
        endpoint_binding,
        ticket,
    } = assembly;
    debug_assert!(!builder.is_empty());
    debug_assert!(ctx.store_prefix.starts_with('/'));
    let (program, args) =
        remote_stdio_builder_command(builder, input.builder_program, input.builder_args, input.secret_request, ctx)?;
    let trusted_output_keys =
        remote_trusted_builder_keys(input.trusted_builder_keys, input.builder_program, input.secret_request)?;
    let transfer_capabilities = if input.remote_delta {
        remote_build::RemoteTransferCapabilities::delta_and_full().with_streaming()
    } else {
        remote_build::RemoteTransferCapabilities::full_only().with_streaming()
    };
    let farm_config = input
        .observability_config_path
        .map(remote_farm_config::load_remote_build_farm_config)
        .transpose()
        .map_err(RunError::Internal)?
        .unwrap_or_default();
    let selected_profile = select_remote_builder_profile(&farm_config, builder)?;
    let worker_generation = selected_profile
        .as_ref()
        .map_or(crunch_remote_core::attempt::RemoteFenceGeneration::INITIAL.get(), |profile| {
            profile.worker_generation
        });
    let worker_concurrency = selected_profile
        .as_ref()
        .map_or(remote_build::DEFAULT_REMOTE_CONCURRENCY, |profile| profile.max_concurrency);
    let resource_inventory = selected_profile.and_then(|profile| profile.resource_inventory);
    let headers = ambient_env::read_ambient_trace_headers();
    let (trace_context, trace_health) = remote_trace_context::accept_remote_trace_context(
        farm_config.trace_context.enabled,
        headers.traceparent.as_deref(),
        headers.tracestate.as_deref(),
    );
    let options = remote_build::RemoteClientBuildOptions {
        store_prefix: ctx.store_prefix.clone(),
        endpoint_binding: Some(endpoint_binding),
        ticket,
        builder: remote_build::RemoteStdioBuilderCommand {
            endpoint_id: builder.to_string(),
            program,
            args,
        },
        trusted_output_keys,
        now_unix_s: remote_build::remote_cli_now_unix_s(builder).map_err(RunError::Internal)?,
        build_time_limit_secs: input.build_time_limit_secs,
        client_endpoint: None,
        transfer_capabilities,
    };
    Ok(RemoteBuildSelection {
        options,
        endpoint_binding_config,
        worker_generation,
        worker_concurrency,
        resource_inventory,
        resource_requirements: None,
        telemetry: farm_config.telemetry,
        failure_debug: farm_config.failure_debug,
        trace_context,
        trace_health,
    })
}

pub(crate) fn remote_build_selection(
    input: RemoteBuildSelectionInput<'_>,
    ctx: &RunContext,
    override_binding: Option<std::sync::Arc<remote_build::endpoint_config::RemoteEndpointBindingConfig>>,
) -> Result<Option<RemoteBuildSelection>, RunError> {
    debug_assert!(ctx.store_prefix.starts_with('/'));
    debug_assert!(!ctx.resolved_state_dir.as_os_str().is_empty());
    if input.is_disabled() {
        return Ok(None);
    }
    let builder = input
        .builder
        .ok_or_else(|| RunError::Internal("remote build dispatch requires --builder".to_string()))?;
    if builder.is_empty() {
        return Err(RunError::Internal("remote builder identity must not be empty".to_string()));
    }
    let endpoint_binding_config = override_binding
        .or_else(|| ctx.remote_endpoint_admission.clone())
        .ok_or_else(|| RunError::Internal("remote-production-endpoint-binding-config-required".into()))?;
    let endpoint_binding = endpoint_binding_config.verify_build(unix_time_now_s()?, &ctx.store_prefix)?;
    if endpoint_binding.spec.name != builder {
        return Err(RunError::Internal("remote-production-endpoint-binding-mismatch".into()));
    }
    let ticket_fd = input
        .ticket_fd
        .ok_or_else(|| RunError::Internal("remote build dispatch requires --ticket-fd".to_string()))?;
    let ticket = remote_build::read_remote_ticket_credential_from_owned_fd(ticket_fd).map_err(RunError::Internal)?;
    let selection = assemble_remote_build_selection(RemoteSelectionAssemblyInput {
        input,
        ctx,
        builder,
        endpoint_binding_config,
        endpoint_binding,
        ticket,
    })?;
    Ok(Some(selection))
}

fn select_remote_builder_profile(
    farm_config: &remote_farm_config::RemoteBuildFarmConfig,
    builder: &str,
) -> Result<Option<remote_farm_config::RemoteCapabilityProfile>, RunError> {
    let mut matching_profiles = farm_config
        .pools
        .iter()
        .flat_map(|pool| pool.endpoints.iter())
        .filter(|endpoint| endpoint.endpoint_id == builder)
        .map(|endpoint| endpoint.profile.clone());
    let selected = matching_profiles.next();
    if matching_profiles.next().is_some() {
        return Err(RunError::Internal(format!("remote builder {builder:?} has ambiguous capability profiles")));
    }
    Ok(selected)
}

fn remote_stdio_builder_command(
    builder: &str,
    builder_program: Option<&Path>,
    builder_args: &[String],
    secret_request: &remote_service_secrets::RemoteServiceSecretRequest,
    ctx: &RunContext,
) -> Result<(PathBuf, Vec<String>), RunError> {
    if builder.is_empty() {
        return Err(RunError::Internal("remote builder identity must not be empty".to_string()));
    }
    debug_assert!(!builder.is_empty());
    debug_assert!(ctx.store_prefix.starts_with('/'));
    if let Some(program) = builder_program {
        return Ok((program.to_path_buf(), builder_args.to_vec()));
    }
    if !builder_args.is_empty() {
        return Err(RunError::Internal(
            "--builder-arg requires --builder-program; default local builder args are generated automatically"
                .to_string(),
        ));
    }
    let program = host_environment::current_executable()?;
    let worker_root = local_remote_worker_root(ctx, builder);
    let worker_state_dir = worker_root.join("state");
    let worker_store_dir = worker_root.join("store");
    let mut args = vec![
        "--state-dir".to_string(),
        ctx.resolved_state_dir.display().to_string(),
        "--store".to_string(),
        worker_store_dir.display().to_string(),
        "--store-prefix".to_string(),
        ctx.store_prefix.clone(),
        "--store-backend".to_string(),
        ctx.store_backend.as_str().to_string(),
        "remote".to_string(),
        "serve".to_string(),
        "--endpoint-id".to_string(),
        builder.to_string(),
        "--binding".to_string(),
        "stdio-once".to_string(),
        "--executor".to_string(),
        "local-build".to_string(),
        "--execution-state-dir".to_string(),
        worker_state_dir.display().to_string(),
        "--secret-manifest".to_string(),
        secret_request.manifest_path.display().to_string(),
        "--secret-profile".to_string(),
        secret_request.profile.clone(),
        "--secret-provider".to_string(),
        secret_request.provider.clone(),
    ];
    // The generated local receiver independently loads the operator's binding
    // file at startup; without it, a `local-build` receiver fails closed.
    if let Some(binding_config) = ctx.remote_binding_config.as_deref() {
        args.extend([
            "--remote-binding-config".to_string(),
            binding_config.display().to_string(),
        ]);
    }
    Ok((program, args))
}

fn local_remote_worker_root(ctx: &RunContext, builder: &str) -> PathBuf {
    let identity = blake3::hash(builder.as_bytes()).to_hex().to_string();
    ctx.resolved_state_dir.join("remote-workers").join(identity)
}

fn remote_trusted_builder_keys(
    trusted_builder_keys: &[String],
    builder_program: Option<&Path>,
    secret_request: &remote_service_secrets::RemoteServiceSecretRequest,
) -> Result<Vec<String>, RunError> {
    if !trusted_builder_keys.is_empty() {
        return Ok(trusted_builder_keys.to_vec());
    }
    if builder_program.is_some() {
        return Err(RunError::Internal(
            "remote build dispatch with --builder-program requires --trusted-builder-key".to_string(),
        ));
    }
    let service_keys = remote_service_secrets::resolve_remote_service_keys_bounded(secret_request)?;
    Ok(vec![service_keys.result_signing_key.verifying_key.name().to_string()])
}

enum RemoteBuildSource<'a> {
    File(&'a Path),
    Expr(&'a str),
}

struct RemoteBuildCommandRequest<'a> {
    selection: &'a RemoteBuildSelection,
    source: RemoteBuildSource<'a>,
    import_entries: &'a [OsString],
    ctx: &'a RunContext,
}

fn run_remote_build_command(request: RemoteBuildCommandRequest<'_>) -> Result<(), RunError> {
    let operation_plan = remote_build::operation::plan(remote_build::operation::RemoteOperation::Build)?;
    debug_assert!(request.ctx.store_prefix.starts_with('/'));
    debug_assert!(!request.ctx.store.as_os_str().is_empty());
    let expression_file;
    let file = match request.source {
        RemoteBuildSource::File(file) => file,
        RemoteBuildSource::Expr(expr) => {
            expression_file = expression_scratch::InlineRoot::stage(expr)?;
            expression_file.path()
        }
    };
    let inputs = evaluate_remote_client_derivation_inputs(file, request.import_entries, &request.ctx.store_prefix)?;
    validate_portable_remote_inputs(request.selection, &inputs, &request.ctx.store_prefix)?;
    let expected_outputs = inputs.iter().map(|input| input.nix_derivation.outputs.len()).sum();
    let build_outcome = run_remote_build_dispatches(RemoteDispatchBatchInput {
        selection: request.selection,
        inputs,
        output_dir: &request.ctx.store,
        state_dir: &request.ctx.resolved_state_dir,
        store_prefix: &request.ctx.store_prefix,
        backend: request.ctx.store_backend,
    })?;
    classify_remote_build_imports(&build_outcome, &operation_plan, expected_outputs)?;
    presentation::remote_client::print_remote_client_build_report(
        &build_outcome,
        file,
        &request.ctx.store,
        &request.ctx.resolved_state_dir,
        request.ctx.output_mode(),
    )
}

fn client_platform_label() -> &'static str {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        return "aarch64-darwin";
    }
    if cfg!(all(target_os = "macos", target_arch = "x86_64")) {
        return "x86_64-darwin";
    }
    if cfg!(all(target_os = "linux", target_arch = "aarch64")) {
        return "aarch64-linux";
    }
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        return "x86_64-linux";
    }
    "other"
}

fn validate_portable_remote_inputs(
    selection: &RemoteBuildSelection,
    inputs: &[remote_build::RemoteClientDerivationInput],
    store_prefix: &str,
) -> Result<(), RunError> {
    let trusted_builder_key_count = u32::try_from(selection.options.trusted_output_keys.len())
        .map_err(|_| RunError::Internal("trusted remote builder key count exceeds u32".to_string()))?;
    for input in inputs {
        mantle_portable_client_core::plan_portable_build(mantle_portable_client_core::PortableBuildFacts {
            client_platform: client_platform_label(),
            target_platform: &input.crunch_derivation.system,
            store_prefix,
            remote_capability_id: Some(&selection.options.builder.endpoint_id),
            trusted_builder_key_count,
            payload_kinds: &mantle_portable_client_core::FRONTEND_PAYLOAD_KINDS,
        })
        .map_err(|blocker| RunError::Internal(format!("{}: {}", blocker.code, blocker.detail)))?;
    }
    Ok(())
}

fn evaluate_remote_client_derivation_inputs(
    file: &Path,
    import_paths: &[OsString],
    store_prefix: &str,
) -> Result<Vec<remote_build::RemoteClientDerivationInput>, RunError> {
    if !store_prefix.starts_with('/') {
        return Err(RunError::Internal("remote build store prefix must be absolute".to_string()));
    }
    debug_assert!(store_prefix.starts_with('/'));
    debug_assert!(!store_prefix.is_empty());
    let mut session = crunch_eval::session::EvaluationSession::open_file(file, import_paths)
        .map_err(|err| RunError::Eval(format!("{err}")))?;
    let derivations = session
        .force_all_roots::<crunch_glue::CrunchDerivation>()
        .map_err(|err| RunError::Eval(format!("{err}")))?;
    let derivation_count = derivations.len();
    let mut cache = crunch_glue::ConversionCache::new(store_prefix);
    let mut inputs = Vec::with_capacity(derivation_count);
    for (label, crunch_derivation) in derivations {
        let (drv_path, nix_derivation) = crunch_glue::convert(&crunch_derivation, &mut cache)
            .map_err(|err| RunError::Build(format!("{label}: {err}")))?;
        inputs.push(remote_build::RemoteClientDerivationInput {
            label,
            drv_path,
            crunch_derivation,
            nix_derivation,
        });
    }
    debug_assert_eq!(inputs.len(), derivation_count);
    Ok(inputs)
}

struct RemoteDispatchBatchInput<'a> {
    selection: &'a RemoteBuildSelection,
    inputs: Vec<remote_build::RemoteClientDerivationInput>,
    output_dir: &'a Path,
    state_dir: &'a Path,
    store_prefix: &'a str,
    backend: crunch_store::StoreBackend,
}

fn run_remote_build_dispatches(
    batch: RemoteDispatchBatchInput<'_>,
) -> Result<remote_build::RemoteClientBuildReport, RunError> {
    let rt = tokio::runtime::Runtime::new().map_err(|err| RunError::Internal(format!("tokio runtime: {err}")))?;
    rt.block_on(run_remote_build_dispatches_async(batch))
}

#[derive(Debug, Clone)]
struct RemoteFailureReplayCommandInput<'a> {
    bundle_selector: &'a str,
    builder: &'a str,
    ticket_fd: i32,
    builder_program: Option<&'a Path>,
    builder_args: &'a [String],
    trusted_builder_keys: &'a [String],
    secret_request: remote_service_secrets::RemoteServiceSecretRequest,
    build_time_limit_secs: u64,
}

fn build_remote_failure_replay_options(
    input: &RemoteFailureReplayCommandInput<'_>,
    ctx: &RunContext,
    request_id: &str,
    now_unix_s: u64,
) -> Result<remote_build::RemoteClientBuildOptions, RunError> {
    debug_assert!(!input.builder.is_empty());
    debug_assert!(ctx.store_prefix.starts_with('/'));
    let parsed_ticket =
        remote_build::read_remote_ticket_credential_from_owned_fd(input.ticket_fd).map_err(RunError::Internal)?;
    let (program, args) = remote_stdio_builder_command(
        input.builder,
        input.builder_program,
        input.builder_args,
        &input.secret_request,
        ctx,
    )?;
    let trusted_output_keys =
        remote_trusted_builder_keys(input.trusted_builder_keys, input.builder_program, &input.secret_request)?;
    let binding_config = ctx.required_remote_binding()?;
    let binding_now = remote_build::remote_cli_now_unix_s(request_id).map_err(RunError::Internal)?;
    let endpoint_binding = binding_config.verify_build(binding_now, &ctx.store_prefix)?;
    if endpoint_binding.spec.name != input.builder {
        return Err(RunError::Internal("remote-production-endpoint-binding-mismatch".into()));
    }
    let _endpoint_admission = binding_config.admit_build(&endpoint_binding, binding_now, &ctx.store_prefix)?;
    Ok(remote_build::RemoteClientBuildOptions {
        store_prefix: ctx.store_prefix.clone(),
        endpoint_binding: Some(endpoint_binding),
        ticket: parsed_ticket,
        builder: remote_build::RemoteStdioBuilderCommand {
            endpoint_id: input.builder.to_string(),
            program,
            args,
        },
        trusted_output_keys,
        now_unix_s,
        build_time_limit_secs: input.build_time_limit_secs,
        client_endpoint: None,
        transfer_capabilities: remote_build::RemoteTransferCapabilities::full_only().with_streaming(),
    })
}

fn cmd_remote_failure_debug_replay(
    input: RemoteFailureReplayCommandInput<'_>,
    ctx: &RunContext,
) -> Result<(), RunError> {
    let operation_plan = remote_build::operation::plan(remote_build::operation::RemoteOperation::Replay)?;
    if input.bundle_selector.is_empty() {
        return Err(RunError::Internal("remote failure replay bundle selector must not be empty".to_string()));
    }
    if input.builder.is_empty() {
        return Err(RunError::Internal("remote failure replay builder must not be empty".to_string()));
    }
    debug_assert!(!input.bundle_selector.is_empty());
    debug_assert!(!input.builder.is_empty());
    let bundle_dir = remote_failure_debug::resolve_bundle_selector(&ctx.resolved_state_dir, input.bundle_selector)?;
    let (bundle, policy) =
        remote_failure_debug::load_and_validate_remote_failure_debug_bundle(&bundle_dir).map_err(RunError::Internal)?;
    let now_unix_s = remote_build::remote_cli_now_unix_s(bundle.bundle_blake3.as_str()).map_err(RunError::Internal)?;
    let _lease = remote_failure_debug::acquire_remote_failure_debug_lease(
        &bundle_dir,
        now_unix_s,
        REMOTE_FAILURE_REPLAY_LEASE_SECS,
    )
    .map_err(RunError::Internal)?;
    let mut request =
        remote_failure_debug::load_remote_failure_replay_request(&bundle_dir).map_err(RunError::Internal)?;
    request.failure_replay = Some(remote_build::RemoteFailureReplayBinding {
        source_bundle_blake3: bundle.bundle_blake3.clone(),
        execution_blake3: remote_failure_replay_identity::new_identity(&bundle.bundle_blake3)?,
    });
    let options = build_remote_failure_replay_options(&input, ctx, &request.request_id, now_unix_s)?;
    let rt = tokio::runtime::Runtime::new()
        .map_err(|error| RunError::Internal(format!("remote failure replay tokio runtime: {error}")))?;
    let result = rt.block_on(run_remote_failure_debug_replay_async(
        RemoteFailureReplayExecutionInput {
            bundle,
            policy,
            request,
            options,
            output_dir: &ctx.store,
            state_dir: &ctx.resolved_state_dir,
            store_prefix: &ctx.store_prefix,
            backend: ctx.store_backend,
        },
        &operation_plan,
    ))?;
    presentation::reports::emit_remote_failure_replay_result(&result, ctx.output_format())
}

struct RemoteFailureReplayExecutionInput<'a> {
    bundle: crunch_build::distributed::RemoteFailureDebugBundle,
    policy: crunch_build::distributed::RemoteFailureDebugPolicy,
    request: remote_build::ConcreteBuildRequest,
    options: remote_build::RemoteClientBuildOptions,
    output_dir: &'a Path,
    state_dir: &'a Path,
    store_prefix: &'a str,
    backend: crunch_store::StoreBackend,
}

struct RemoteFailureReplayRuntime {
    store: crunch_store::StoreHandle,
    coordinator: remote_build::RemoteCoordinatorState,
    dispatch: remote_build::RemoteClientDispatchPlan,
    attempt: remote_build::RemoteProductionAttemptBinding,
    replay_request: remote_build::ConcreteBuildRequest,
    now_unix_s: u64,
}

struct CompletedRemoteFailureReplay {
    admission: remote_build::RemoteOutputAdmissionReport,
    output_admission: remote_build::RemoteOutputImportReport,
}

async fn run_remote_failure_debug_replay_async(
    input: RemoteFailureReplayExecutionInput<'_>,
    operation_plan: &remote_build::operation::RemoteOperationPlan,
) -> Result<serde_json::Value, RunError> {
    debug_assert!(input.store_prefix.starts_with('/'));
    debug_assert!(!input.state_dir.as_os_str().is_empty());
    if input.request.store_prefix != input.store_prefix {
        return Err(RunError::Internal("remote failure replay store-prefix mismatch".to_string()));
    }
    crunch_store::StoreConfig::new(
        input.backend,
        input.state_dir.to_path_buf(),
        input.output_dir.to_path_buf(),
        input.store_prefix.to_string(),
    )
    .preflight_backend_identity()
    .map_err(|error| RunError::Internal(format!("opening replay store: {error}")))?;
    let state_dir = input.state_dir;
    let coordinator_guard =
        remote_build::RemoteCoordinatorMutationGuard::acquire_wait(state_dir).map_err(RunError::Internal)?;
    let bundle = input.bundle.clone();
    let mut runtime = prepare_remote_failure_replay_runtime(input).await?;
    drop(coordinator_guard);
    execute_remote_failure_replay(&mut runtime, operation_plan, bundle, state_dir).await
}

async fn open_remote_failure_replay_store(
    input: &RemoteFailureReplayExecutionInput<'_>,
) -> Result<crunch_store::StoreHandle, RunError> {
    debug_assert!(input.store_prefix.starts_with('/'));
    debug_assert!(!input.state_dir.as_os_str().is_empty());
    crunch_store::StoreHandle::open(crunch_store::StoreConfig {
        backend: input.backend,
        state_dir: input.state_dir.to_path_buf(),
        output_dir: input.output_dir.to_path_buf(),
        remote_cache_urls: Vec::new(),
        fallback_mode: crunch_store::StoreFallbackMode::Practical,
        store_dir: input.store_prefix.to_string(),
        base_state_dirs: Vec::new(),
        source_admission: None,
    })
    .await
    .map_err(|error| RunError::Internal(format!("opening replay store: {error}")))
}

async fn prepare_remote_failure_replay_runtime(
    input: RemoteFailureReplayExecutionInput<'_>,
) -> Result<RemoteFailureReplayRuntime, RunError> {
    debug_assert!(input.store_prefix.starts_with('/'));
    debug_assert_eq!(input.request.store_prefix, input.store_prefix);
    let store = open_remote_failure_replay_store(&input).await?;
    let mut coordinator = remote_build::load_coordinator_state(input.state_dir)?;
    let mut dispatch =
        remote_build::plan_remote_stdio_replay_dispatch(input.request, &input.options).map_err(RunError::Internal)?;
    let replay_worker = coordinator
        .workers
        .get(&input.options.builder.endpoint_id)
        .cloned()
        .ok_or_else(|| RunError::Internal("remote failure replay worker registration missing".to_string()))?;
    let attempt = remote_build::admit_remote_production_dispatch(
        &mut coordinator,
        &dispatch.client.request,
        &input.options.builder.endpoint_id,
        replay_worker.worker_generation,
        replay_worker.concurrency,
        replay_worker.resource_inventory,
        &dispatch.client.trusted_output_keys,
        input.options.now_unix_s,
    )
    .map_err(|error| {
        publish_unplaced_remote_demand(&mut coordinator, &dispatch.client.request.request_id);
        RunError::Internal(format!("remote failure replay assignment: {error}"))
    })?;
    if let Err(error) = remote_build::bind_remote_production_dispatch(
        &mut dispatch,
        attempt.clone(),
        standard_remote_transfer_policy(),
        input.policy,
        input.state_dir,
    ) {
        return Err(fail_remote_failure_replay(
            &mut coordinator,
            &attempt,
            input.options.now_unix_s,
            format!("remote failure replay dispatch binding: {error}"),
        ));
    }
    let replay_request = dispatch.client.request.clone();
    if let Err(error) = remote_build::prepare_remote_production_input_transfer(
        &store.owned_transfer_objects(),
        &mut dispatch.command,
        &replay_request,
        input.state_dir,
    )
    .await
    {
        return Err(fail_remote_failure_replay(
            &mut coordinator,
            &attempt,
            input.options.now_unix_s,
            format!("remote failure replay input transfer: {error}"),
        ));
    }
    Ok(RemoteFailureReplayRuntime {
        store,
        coordinator,
        dispatch,
        attempt,
        replay_request,
        now_unix_s: input.options.now_unix_s,
    })
}

async fn admit_and_import_replay_outputs(
    runtime: &mut RemoteFailureReplayRuntime,
    session: &mut crunch_remote_core::effect::EffectSession<'_>,
    transcript: &remote_build::RemoteStdioTranscript,
) -> Result<CompletedRemoteFailureReplay, RunError> {
    debug_assert_eq!(runtime.dispatch.client.request.request_id, runtime.replay_request.request_id);
    debug_assert!(!runtime.dispatch.client.trusted_output_keys.is_empty());
    let admission = remote_build::admit_fenced_remote_stdio_output(
        &mut runtime.coordinator,
        &runtime.attempt,
        true,
        &runtime.replay_request,
        &runtime.dispatch.client.trusted_output_keys,
        transcript,
        runtime.now_unix_s,
    )
    .map_err(|error| {
        fail_remote_failure_replay(
            &mut runtime.coordinator,
            &runtime.attempt,
            runtime.now_unix_s,
            format!("remote failure replay output admission: {error}"),
        )
    })?;
    let output_admission = remote_build::import_admitted_remote_stdio_outputs(
        session,
        &mut runtime.store,
        &runtime.replay_request,
        &admission,
        transcript,
        true,
        Some(crunch_store::GcRootSource::Build),
    )
    .await
    .map_err(|error| {
        fail_remote_failure_replay(
            &mut runtime.coordinator,
            &runtime.attempt,
            runtime.now_unix_s,
            format!("remote failure replay output import: {error}"),
        )
    })?;
    Ok(CompletedRemoteFailureReplay {
        admission,
        output_admission,
    })
}

async fn execute_remote_failure_replay(
    runtime: &mut RemoteFailureReplayRuntime,
    operation_plan: &remote_build::operation::RemoteOperationPlan,
    bundle: crunch_build::distributed::RemoteFailureDebugBundle,
    state_dir: &Path,
) -> Result<serde_json::Value, RunError> {
    debug_assert_eq!(runtime.dispatch.client.request.request_id, runtime.replay_request.request_id);
    debug_assert!(!runtime.dispatch.client.trusted_output_keys.is_empty());
    let replay_request_id = runtime.replay_request.request_id.clone();
    let replay_job_id = runtime.attempt.job_id.clone();
    let replay_attempt_id = runtime.attempt.attempt_id.clone();
    let mut session = crunch_remote_core::effect::EffectSession::for_actor_attempt(
        &replay_request_id,
        crunch_remote_core::effect::RemoteEffectBinding {
            job_id: &replay_job_id,
            attempt_id: &replay_attempt_id,
            fence_generation: runtime.attempt.fence_generation,
        },
        crunch_remote_core::effect::EffectActor::Client,
    )
    .map_err(|reason| RunError::Internal(format!("remote replay effect identity: {reason:?}")))?;
    // Receiver execution and cancellation use the same durable coordinator.
    // Release the preparation transaction before transport, then reload under
    // a fresh transaction before recording either success or failure.
    let transcript = remote_build::run_stdio_remote_child(&runtime.dispatch.command, &replay_request_id, &mut session);
    let _coordinator_guard =
        remote_build::RemoteCoordinatorMutationGuard::acquire_wait(state_dir).map_err(RunError::Internal)?;
    runtime.coordinator = remote_build::load_coordinator_state(state_dir)?;
    let transcript = transcript.map_err(|error| {
        fail_remote_failure_replay(
            &mut runtime.coordinator,
            &runtime.attempt,
            runtime.now_unix_s,
            format!("remote failure replay child: {error}"),
        )
    })?;
    let completed = admit_and_import_replay_outputs(runtime, &mut session, &transcript).await?;
    remote_build::operation::classify(operation_plan, remote_build::operation::RemoteOperationFacts::Outputs {
        expected: runtime.replay_request.expected_outputs.len(),
        admitted: completed.output_admission.outputs.len(),
        unevidenced: completed
            .output_admission
            .outputs
            .iter()
            .filter(|output| !is_evidenced_remote_output(output))
            .count(),
    })?;
    complete_remote_failure_replay_attempt(runtime, &completed.admission)?;
    complete_remote_failure_replay_report(bundle, runtime, completed)
}

fn complete_remote_failure_replay_attempt(
    runtime: &mut RemoteFailureReplayRuntime,
    admission: &remote_build::RemoteOutputAdmissionReport,
) -> Result<(), RunError> {
    debug_assert_eq!(admission.request_id, runtime.replay_request.request_id);
    debug_assert!(!admission.output_digest_blake3.is_empty());
    if let Err(error) = remote_build::complete_remote_production_attempt(
        &mut runtime.coordinator,
        &runtime.attempt,
        &admission.output_digest_blake3,
        runtime.now_unix_s.saturating_add(1),
    ) {
        return Err(fail_remote_failure_replay(
            &mut runtime.coordinator,
            &runtime.attempt,
            runtime.now_unix_s,
            format!("remote failure replay completion: {error}"),
        ));
    }
    Ok(())
}

fn complete_remote_failure_replay_report(
    bundle: crunch_build::distributed::RemoteFailureDebugBundle,
    runtime: &mut RemoteFailureReplayRuntime,
    completed: CompletedRemoteFailureReplay,
) -> Result<serde_json::Value, RunError> {
    debug_assert_eq!(completed.admission.request_id, runtime.replay_request.request_id);
    debug_assert!(!completed.output_admission.outputs.is_empty());
    let comparison = compare_completed_remote_failure_replay(&bundle, &completed.admission)?;
    let attempt_identity = format!(
        "{}:{}:{}",
        runtime.attempt.job_id.as_str(),
        runtime.attempt.attempt_id.as_str(),
        runtime.attempt.fence_generation.get()
    );
    let status = remote_build::RemoteFailureDebugStatus {
        bundle_ref: format!("remote-failure-debug:{}", bundle.bundle_blake3.as_str()),
        capture_outcome_code: bundle.capture_outcome_code.clone(),
        cleanup_status_code: bundle.cleanup_status_code.clone(),
        immutable_log_available: bundle.immutable_log.is_some(),
        non_claim: crunch_build::distributed::REMOTE_FAILURE_DEBUG_NON_CLAIM.to_string(),
        worker_bundle_ref: None,
        replay_attempt_identity: Some(attempt_identity.clone()),
        replay_comparison_class: Some(format!("{:?}", comparison.class).to_ascii_lowercase()),
    };
    remote_build::record_remote_failure_debug_status(&mut runtime.coordinator, &runtime.attempt, status)
        .map_err(RunError::Internal)?;
    Ok(serde_json::json!({
        "schema": "mantle-remote-failure-replay-report-v1",
        "source_bundle_blake3": bundle.bundle_blake3,
        "replay_attempt_identity": attempt_identity,
        "admitted_output_digest_blake3": completed.admission.output_digest_blake3,
        "admitted_output_count": completed.output_admission.outputs.len(),
        "comparison": comparison,
        "original_result_immutable": true,
        "ordinary_output_admission_applied": true,
        "non_claim": crunch_build::distributed::REMOTE_FAILURE_DEBUG_NON_CLAIM,
    }))
}

fn fail_remote_failure_replay(
    coordinator: &mut remote_build::RemoteCoordinatorState,
    attempt: &remote_build::RemoteProductionAttemptBinding,
    now_unix_s: u64,
    reason: String,
) -> RunError {
    match remote_build::fail_remote_production_attempt(coordinator, attempt, now_unix_s.saturating_add(1)) {
        Ok(()) => RunError::Internal(reason),
        Err(failure_error) => RunError::Internal(format!(
            "{reason}; remote failure replay failure-state persistence degraded: {failure_error}"
        )),
    }
}

fn compare_completed_remote_failure_replay(
    bundle: &crunch_build::distributed::RemoteFailureDebugBundle,
    admission: &remote_build::RemoteOutputAdmissionReport,
) -> Result<crunch_build::distributed::RemoteFailureReplayComparison, RunError> {
    debug_assert!(!bundle.bundle_blake3.as_str().is_empty());
    debug_assert!(!admission.output_digest_blake3.is_empty());
    let original_log = bundle
        .immutable_log
        .as_ref()
        .and_then(|log| log.head_record_blake3.as_ref())
        .map(|digest| crunch_build::distributed::RemoteFailureDebugDigest::new(digest.as_str().to_string()))
        .transpose()
        .map_err(|reason| RunError::Internal(reason.as_str().to_string()))?;
    let replay_output =
        crunch_build::distributed::RemoteFailureDebugDigest::new(admission.output_digest_blake3.clone())
            .map_err(|reason| RunError::Internal(reason.as_str().to_string()))?;
    crunch_build::distributed::compare_remote_failure_replay(
        &crunch_build::distributed::RemoteFailureExecutionSummary {
            failure_phase: Some(bundle.failure_phase),
            failure_reason_code: Some(bundle.failure_reason_code.clone()),
            exit_status_class: "failure".to_string(),
            admitted_output_digests: Vec::new(),
            log_head_blake3: original_log,
            captured_manifest_blake3: bundle
                .captured_artifact_manifest_ref
                .as_ref()
                .map(|reference| reference.digest_blake3.clone()),
        },
        &crunch_build::distributed::RemoteFailureExecutionSummary {
            failure_phase: None,
            failure_reason_code: None,
            exit_status_class: "success".to_string(),
            admitted_output_digests: vec![replay_output],
            log_head_blake3: None,
            captured_manifest_blake3: None,
        },
    )
    .map_err(|reason| RunError::Internal(reason.as_str().to_string()))
}

#[allow(dead_code)]
#[derive(Debug)]
struct RemoteFailureObservabilityOutcome {
    immutable_log: Result<remote_build::RemoteAttemptLogControlSummary, String>,
    exporters: remote_telemetry_export::RemoteTelemetryExportReport,
    failure_debug: Option<Result<remote_failure_debug::RemoteFailureDebugPublishOutcome, String>>,
    attempt_failure: Option<Result<(), String>>,
    worker_debug: Option<remote_failure_debug::RemoteWorkerFailureDebugReport>,
}

struct RemoteFailureDebugEmissionContext<'a> {
    policy: &'a crunch_build::distributed::RemoteFailureDebugPolicy,
    request: &'a remote_build::ConcreteBuildRequest,
    route_class: &'a str,
    created_unix_s: u64,
    worker_debug: Option<remote_failure_debug::RemoteWorkerFailureDebugReport>,
}

fn remote_protocol_failure_fact(reason: &str) -> remote_build::RemoteProductionTelemetryFact {
    if reason.contains(crunch_remote_core::attempt::RemoteAttemptReasonCode::StaleReportRejected.as_str()) {
        return remote_build::RemoteProductionTelemetryFact::StaleFenceRejected;
    }
    if reason.contains(REMOTE_TRANSFER_INTERRUPTION_REASON_FRAGMENT) {
        return remote_build::RemoteProductionTelemetryFact::TransferCutoff { accepted: false };
    }
    remote_build::RemoteProductionTelemetryFact::ExecutionFailed
}

struct RemoteFailureObservabilityInput<'a> {
    export_config: &'a remote_telemetry_export::RemoteTelemetryExportConfig,
    telemetry_policy: crunch_build::distributed::RemoteTelemetryPolicy,
    state_dir: &'a Path,
    coordinator: &'a mut remote_build::RemoteCoordinatorState,
    attempt: &'a remote_build::RemoteProductionAttemptBinding,
    telemetry: &'a mut crunch_build::distributed::RemoteTelemetryBuffer,
    fact: remote_build::RemoteProductionTelemetryFact,
    debug_context: Option<RemoteFailureDebugEmissionContext<'a>>,
}

struct FailureImmutableLogInput<'a> {
    request_id: &'a str,
    binding: crunch_remote_core::effect::RemoteEffectBinding<'a>,
    state_dir: &'a Path,
    coordinator: &'a mut remote_build::RemoteCoordinatorState,
    attempt: &'a remote_build::RemoteProductionAttemptBinding,
    telemetry: &'a crunch_build::distributed::RemoteTelemetryBuffer,
    fact: remote_build::RemoteProductionTelemetryFact,
}

fn append_failure_immutable_log(
    input: FailureImmutableLogInput<'_>,
) -> Result<remote_build::RemoteAttemptLogControlSummary, String> {
    debug_assert!(!input.request_id.is_empty());
    debug_assert!(!input.state_dir.as_os_str().is_empty());
    let mut log_session = crunch_remote_core::effect::EffectSession::for_actor_attempt(
        input.request_id,
        input.binding,
        crunch_remote_core::effect::EffectActor::FailureObservability,
    )
    .map_err(|reason| format!("validated remote failure observability identity: {reason:?}"))?;
    if input.fact == remote_build::RemoteProductionTelemetryFact::StaleFenceRejected {
        remote_build::append_remote_rejected_production_observability_log(
            &mut log_session,
            input.request_id,
            input.state_dir,
            input.attempt,
            input.telemetry,
        )
    } else {
        remote_build::append_remote_production_observability_log(
            &mut log_session,
            input.request_id,
            input.coordinator,
            input.attempt,
            input.telemetry,
        )
    }
}

fn export_failure_telemetry(
    request_id: &str,
    binding: crunch_remote_core::effect::RemoteEffectBinding<'_>,
    export_config: &remote_telemetry_export::RemoteTelemetryExportConfig,
    telemetry: &crunch_build::distributed::RemoteTelemetryBuffer,
) -> remote_telemetry_export::RemoteTelemetryExportReport {
    debug_assert!(!request_id.is_empty());
    let delivery_state = match crunch_remote_core::effect::EffectSession::for_actor_attempt(
        request_id,
        binding,
        crunch_remote_core::effect::EffectActor::TelemetryExport,
    ) {
        Ok(mut telemetry_sender) => remote_build::export_remote_production_telemetry(
            &mut telemetry_sender,
            request_id,
            export_config,
            &telemetry.events,
        ),
        Err(reason) => {
            let reason_code = format!("effect-identity-unavailable:{reason:?}");
            let failed_health = remote_telemetry_export::RemoteTelemetryAdapterHealth {
                status: remote_telemetry_export::RemoteTelemetryAdapterStatus::Failed,
                reason_code,
            };
            remote_telemetry_export::RemoteTelemetryExportReport {
                schema: "mantle-remote-telemetry-export-v1".to_string(),
                events_received: telemetry.accepted_events,
                metrics_admitted: 0,
                metrics_rejected: 0,
                events_dropped: telemetry.accepted_events,
                intake: failed_health.clone(),
                prometheus: failed_health.clone(),
                otlp: failed_health,
                non_claim: remote_build::REMOTE_OBSERVABILITY_NON_CLAIM.to_string(),
            }
        }
    };
    debug_assert!(!delivery_state.schema.is_empty());
    delivery_state
}

struct FailureDebugStatusPublishInput<'a> {
    state_dir: &'a Path,
    coordinator: &'a mut remote_build::RemoteCoordinatorState,
    attempt: &'a remote_build::RemoteProductionAttemptBinding,
    immutable_log: Option<remote_build::RemoteAttemptLogControlSummary>,
    fact: remote_build::RemoteProductionTelemetryFact,
    context: RemoteFailureDebugEmissionContext<'a>,
}

fn publish_failure_debug_status(
    input: FailureDebugStatusPublishInput<'_>,
) -> Result<remote_failure_debug::RemoteFailureDebugPublishOutcome, String> {
    let FailureDebugStatusPublishInput {
        state_dir,
        coordinator,
        attempt,
        immutable_log,
        fact,
        context,
    } = input;
    debug_assert!(!state_dir.as_os_str().is_empty());
    debug_assert!(!attempt.attempt_id.as_str().is_empty());
    let worker_debug = context.worker_debug.clone();
    let result = publish_remote_failure_debug_observability(state_dir, attempt, immutable_log, fact, context);
    if let Ok(outcome) = &result {
        let status = remote_build::RemoteFailureDebugStatus {
            bundle_ref: outcome.bundle_ref.clone(),
            capture_outcome_code: worker_debug
                .as_ref()
                .map_or_else(|| outcome.capture_outcome_code.clone(), |worker| worker.capture_outcome_code.clone()),
            cleanup_status_code: worker_debug
                .as_ref()
                .map_or_else(|| outcome.cleanup_status_code.clone(), |worker| worker.cleanup_status_code.clone()),
            immutable_log_available: outcome.immutable_log_available,
            non_claim: outcome.non_claim.clone(),
            worker_bundle_ref: worker_debug.as_ref().map(|worker| worker.bundle_ref.clone()),
            replay_attempt_identity: None,
            replay_comparison_class: None,
        };
        let _diagnostic_status = remote_build::record_remote_failure_debug_status(coordinator, attempt, status);
    }
    result
}

fn record_remote_failure_observability(
    input: RemoteFailureObservabilityInput<'_>,
) -> RemoteFailureObservabilityOutcome {
    let RemoteFailureObservabilityInput {
        export_config,
        telemetry_policy,
        state_dir,
        coordinator,
        attempt,
        telemetry,
        fact,
        debug_context,
    } = input;
    assert!(matches!(
        fact,
        remote_build::RemoteProductionTelemetryFact::StaleFenceRejected
            | remote_build::RemoteProductionTelemetryFact::ExecutionFailed
            | remote_build::RemoteProductionTelemetryFact::OutputRejected
            | remote_build::RemoteProductionTelemetryFact::TransferCutoff { accepted: false }
    ));
    let accepted_events_before = telemetry.accepted_events;
    *telemetry = remote_build::record_remote_production_telemetry(telemetry, fact, telemetry_policy);
    let request_id = debug_context
        .as_ref()
        .map_or(attempt.attempt_id.as_str(), |context| context.request.request_id.as_str());
    let binding = crunch_remote_core::effect::RemoteEffectBinding {
        job_id: &attempt.job_id,
        attempt_id: &attempt.attempt_id,
        fence_generation: attempt.fence_generation,
    };
    let immutable_log = append_failure_immutable_log(FailureImmutableLogInput {
        request_id,
        binding,
        state_dir,
        coordinator,
        attempt,
        telemetry,
        fact,
    });
    let telemetry_delivery = export_failure_telemetry(request_id, binding, export_config, telemetry);
    let worker_debug = debug_context.as_ref().and_then(|context| context.worker_debug.clone());
    let failure_debug = debug_context.map(|context| {
        publish_failure_debug_status(FailureDebugStatusPublishInput {
            state_dir,
            coordinator,
            attempt,
            immutable_log: immutable_log.as_ref().ok().cloned(),
            fact,
            context,
        })
    });
    let attempt_failure = fail_remote_attempt_after_observability(coordinator, attempt, telemetry, fact);
    debug_assert!(telemetry.accepted_events >= accepted_events_before);
    RemoteFailureObservabilityOutcome {
        immutable_log,
        exporters: telemetry_delivery,
        failure_debug,
        attempt_failure,
        worker_debug,
    }
}

fn fail_remote_attempt_after_observability(
    coordinator: &mut remote_build::RemoteCoordinatorState,
    attempt: &remote_build::RemoteProductionAttemptBinding,
    telemetry: &crunch_build::distributed::RemoteTelemetryBuffer,
    fact: remote_build::RemoteProductionTelemetryFact,
) -> Option<Result<(), String>> {
    debug_assert!(!attempt.job_id.as_str().is_empty());
    debug_assert!(!attempt.attempt_id.as_str().is_empty());
    if matches!(
        fact,
        remote_build::RemoteProductionTelemetryFact::StaleFenceRejected
            | remote_build::RemoteProductionTelemetryFact::TransferCutoff { accepted: false }
    ) {
        return None;
    }
    let fail = if fact == remote_build::RemoteProductionTelemetryFact::OutputRejected {
        remote_build::fail_remote_production_attempt_terminal
    } else {
        remote_build::fail_remote_production_attempt
    };
    Some(fail(coordinator, attempt, telemetry.accepted_events.saturating_add(1)))
}

fn annotate_remote_failure_error(error: RunError, observability: &RemoteFailureObservabilityOutcome) -> RunError {
    debug_assert!(!observability.exporters.schema.is_empty());
    debug_assert!(observability.exporters.events_received >= observability.exporters.events_dropped);
    let Some(Ok(debug)) = observability.failure_debug.as_ref() else {
        return error;
    };
    let worker = observability
        .worker_debug
        .as_ref()
        .map_or_else(String::new, remote_failure_debug::RemoteWorkerFailureDebugReport::render_fields);
    RunError::Internal(format!(
        "{error}; bundle_ref={}; capture_outcome={}; cleanup_status={}; immutable_log_available={}; non_claim={}{}",
        debug.bundle_ref,
        debug.capture_outcome_code,
        debug.cleanup_status_code,
        debug.immutable_log_available,
        debug.non_claim,
        worker,
    ))
}

fn publish_remote_failure_debug_observability(
    state_dir: &Path,
    attempt: &remote_build::RemoteProductionAttemptBinding,
    immutable_log: Option<remote_build::RemoteAttemptLogControlSummary>,
    fact: remote_build::RemoteProductionTelemetryFact,
    context: RemoteFailureDebugEmissionContext<'_>,
) -> Result<remote_failure_debug::RemoteFailureDebugPublishOutcome, String> {
    debug_assert!(!context.route_class.is_empty());
    debug_assert!(context.created_unix_s > 0);
    let (failure_phase, failure_reason_code, transfer_status_class, admission_status_class) =
        remote_failure_debug_fact_classes(fact);
    remote_failure_debug::publish_remote_failure_debug_bundle(remote_failure_debug::RemoteFailureDebugPublishRequest {
        state_dir,
        capture_root: None,
        facts: remote_failure_debug::RemoteFailureDebugSourceFacts {
            request: context.request.clone(),
            attempt: attempt.clone(),
            immutable_log,
            route_class: context.route_class.to_string(),
            worker_capability_classes: vec!["fenced-output-admission".to_string(), "framed-stdio".to_string()],
            sandbox_policy_class: "remote-builder-policy".to_string(),
            network_policy_class: "remote-builder-policy".to_string(),
            transfer_status_class: transfer_status_class.to_string(),
            admission_status_class: admission_status_class.to_string(),
            workspace_mode: crunch_build::distributed::RemoteFailureWorkspaceMode::Ephemeral,
            failure_phase,
            failure_reason_code: failure_reason_code.to_string(),
            cleanup_status_code: "cleanup-not-observed".to_string(),
            created_unix_s: context.created_unix_s,
        },
        policy: context.policy.clone(),
    })
}

pub(crate) fn standard_remote_transfer_policy() -> crunch_build::distributed::RemoteTransferPolicy {
    crunch_build::distributed::RemoteTransferPolicy {
        chunk_bytes_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_CHUNK_BYTES,
        in_flight_bytes_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_IN_FLIGHT_BYTES,
        in_flight_chunks_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_IN_FLIGHT_CHUNKS,
        buffered_chunks_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_BUFFERED_CHUNKS,
        artifact_count_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_ARTIFACTS,
        chunk_count_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_CHUNKS,
        total_bytes_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_TOTAL_BYTES,
        checkpoint_bytes_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_CHECKPOINT_BYTES,
        idle_progress_steps_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_IDLE_PROGRESS_STEPS,
        replay_rounds_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_REPLAY_ROUNDS,
        control_bytes_max: crunch_build::distributed::DEFAULT_REMOTE_TRANSFER_CONTROL_BYTES,
    }
}

fn standard_scheduling_policy() -> crunch_build::scheduling::SchedulingPolicy {
    crunch_build::scheduling::SchedulingPolicy {
        schema: crunch_build::scheduling::SCHEDULING_POLICY_SCHEMA.to_string(),
        policy_id: crunch_build::scheduling::DEFAULT_SCHEDULING_POLICY_ID.to_string(),
        preference_order: vec![
            crunch_build::scheduling::PreferenceField::KnownGraph,
            crunch_build::scheduling::PreferenceField::ResourceFit,
            crunch_build::scheduling::PreferenceField::LocalityTransfer,
        ],
        aged_after_epochs: crunch_build::scheduling::DEFAULT_AGED_AFTER_EPOCHS,
        protected_after_epochs: crunch_build::scheduling::DEFAULT_PROTECTED_AFTER_EPOCHS,
    }
}

pub(crate) fn empty_remote_telemetry_buffer() -> crunch_build::distributed::RemoteTelemetryBuffer {
    crunch_build::distributed::RemoteTelemetryBuffer {
        events: Vec::new(),
        accepted_events: 0,
        dropped_events: 0,
        last_drop_reason: None,
    }
}

fn remote_failure_debug_fact_classes(
    fact: remote_build::RemoteProductionTelemetryFact,
) -> (crunch_build::distributed::RemoteFailureDebugPhase, &'static str, &'static str, &'static str) {
    use crunch_build::distributed::RemoteFailureDebugPhase;
    match fact {
        remote_build::RemoteProductionTelemetryFact::StaleFenceRejected => {
            (RemoteFailureDebugPhase::OutputAdmission, "stale-fence-rejected", "not-available", "rejected")
        }
        remote_build::RemoteProductionTelemetryFact::ExecutionFailed => {
            (RemoteFailureDebugPhase::Execution, "execution-failed", "complete", "not-admitted")
        }
        remote_build::RemoteProductionTelemetryFact::OutputRejected => {
            (RemoteFailureDebugPhase::OutputAdmission, "output-rejected", "complete", "rejected")
        }
        remote_build::RemoteProductionTelemetryFact::TransferCutoff { accepted: false } => {
            (RemoteFailureDebugPhase::InputTransfer, "transfer-cutoff", "interrupted", "not-available")
        }
        _ => (RemoteFailureDebugPhase::Route, "unsupported-failure-fact", "not-available", "not-available"),
    }
}

pub(crate) struct PreparedRemoteDispatch {
    pub(crate) plan: remote_build::RemoteClientDispatchPlan,
    pub(crate) attempt: remote_build::RemoteProductionAttemptBinding,
    pub(crate) telemetry: crunch_build::distributed::RemoteTelemetryBuffer,
    pub(crate) telemetry_policy: crunch_build::distributed::RemoteTelemetryPolicy,
    pub(crate) request: remote_build::ConcreteBuildRequest,
    pub(crate) _endpoint_admission: remote_build::endpoint::EndpointAdmissionGuard,
}

pub(crate) struct RemoteDispatchPreparationInput<'a> {
    pub(crate) selection: &'a RemoteBuildSelection,
    pub(crate) state_dir: &'a Path,
    pub(crate) coordinator: &'a mut remote_build::RemoteCoordinatorState,
    pub(crate) input: remote_build::RemoteClientDerivationInput,
    pub(crate) priority_competing_goal_count: Option<u32>,
    pub(crate) resource_requirements: Option<&'a remote_build::RemoteResourceRequirements>,
}

pub(crate) struct RemoteDispatchExecutionInput<'a> {
    pub(crate) selection: &'a RemoteBuildSelection,
    pub(crate) state_dir: &'a Path,
    pub(crate) store: &'a mut crunch_store::StoreHandle,
    pub(crate) coordinator: &'a mut remote_build::RemoteCoordinatorState,
    pub(crate) prepared: &'a mut PreparedRemoteDispatch,
}

struct RemoteLiveBuildObservation {
    owner_run_id: String,
    owned_jobs: std::collections::BTreeSet<crunch_remote_core::attempt::RemoteJobId>,
    owned_requests: std::collections::BTreeSet<String>,
    present_workers: std::collections::BTreeSet<String>,
    publisher: remote_build::live_state::producer::BestEffortLivePublisher,
    degraded_reported: bool,
}

impl RemoteLiveBuildObservation {
    fn start() -> Result<Option<Self>, RunError> {
        let Some(socket) = build_cmd::configured_live_socket()? else {
            return Ok(None);
        };
        let nonce = match remote_build::remote_live_owner_nonce() {
            Ok(nonce) => nonce,
            Err(error) => {
                eprintln!("live build observation degraded: owner nonce unavailable: {error}");
                return Ok(None);
            }
        };
        let owner_run_id = format!("remote-{}-{nonce}", std::process::id());
        let publisher =
            match remote_build::live_state::producer::BestEffortLivePublisher::new_empty(socket, owner_run_id.as_str())
            {
                Ok(publisher) => publisher,
                Err(error) => {
                    eprintln!("live build observation degraded: invalid owner: {error:?}");
                    return Ok(None);
                }
            };
        Ok(Some(Self {
            owner_run_id,
            owned_jobs: std::collections::BTreeSet::new(),
            owned_requests: std::collections::BTreeSet::new(),
            // Configured registration is not evidence of an active worker session.
            present_workers: std::collections::BTreeSet::new(),
            publisher,
            degraded_reported: false,
        }))
    }

    fn observe(&mut self, state: &remote_build::RemoteCoordinatorState) {
        if self.degraded_reported {
            return;
        }
        let snapshot = remote_build::live_state::normalize_remote_live_facts_for_requests(
            &self.owner_run_id,
            state,
            &self.present_workers,
            &self.owned_jobs,
            &self.owned_requests,
        );
        let observation = snapshot.and_then(|snapshot| self.publisher.observe(snapshot));
        match observation {
            Ok(remote_build::live_state::producer::LivePublisherObservation::Degraded(reason)) => {
                eprintln!("live build observation degraded: {reason:?}");
                self.degraded_reported = true;
            }
            Err(error) => {
                eprintln!("live build observation degraded: {error:?}");
                self.publisher.finish();
                self.degraded_reported = true;
            }
            _ => {}
        }
    }

    fn report_degraded(&mut self) {
        if self.degraded_reported {
            return;
        }
        if let remote_build::live_state::producer::LivePublisherStatus::Degraded(reason) = self.publisher.status() {
            eprintln!("live build observation degraded: {reason:?}");
            self.degraded_reported = true;
        }
    }
}

struct RemoteDispatchStepInput<'a> {
    selection: &'a RemoteBuildSelection,
    state_dir: &'a Path,
    store: &'a mut crunch_store::StoreHandle,
    live: &'a mut Option<RemoteLiveBuildObservation>,
    input: remote_build::RemoteClientDerivationInput,
    priority_competing_goal_count: Option<u32>,
}

async fn run_single_remote_dispatch_step(
    step: RemoteDispatchStepInput<'_>,
) -> Result<remote_build::RemoteClientImportedBuild, RunError> {
    let RemoteDispatchStepInput {
        selection,
        state_dir,
        store,
        live,
        input,
        priority_competing_goal_count,
    } = step;
    debug_assert!(!state_dir.as_os_str().is_empty());
    debug_assert!(!selection.options.builder.endpoint_id.is_empty());
    let coordinator_guard =
        remote_build::RemoteCoordinatorMutationGuard::acquire_wait(state_dir).map_err(RunError::Internal)?;
    let mut coordinator = remote_build::load_coordinator_state(state_dir)?;
    let mut prepared = prepare_remote_dispatch(RemoteDispatchPreparationInput {
        selection,
        state_dir,
        coordinator: &mut coordinator,
        input,
        priority_competing_goal_count,
        resource_requirements: selection.resource_requirements.as_ref(),
    })?;
    if let Some(observer) = live.as_mut() {
        observer.owned_jobs.insert(prepared.attempt.job_id.clone());
        observer.owned_requests.insert(prepared.request.request_id.clone());
        observer.observe(&coordinator);
    }
    drop(coordinator_guard);
    let accepted_build = execute_remote_dispatch(RemoteDispatchExecutionInput {
        selection,
        state_dir,
        store,
        coordinator: &mut coordinator,
        prepared: &mut prepared,
    })
    .await;
    if let Some(observer) = live.as_mut() {
        observer.observe(&coordinator);
    }
    accepted_build
}

async fn run_remote_build_dispatches_async(
    batch: RemoteDispatchBatchInput<'_>,
) -> Result<remote_build::RemoteClientBuildReport, RunError> {
    let RemoteDispatchBatchInput {
        selection,
        inputs,
        output_dir,
        state_dir,
        store_prefix,
        backend,
    } = batch;
    assert!(store_prefix.starts_with('/'));
    assert_eq!(store_prefix, selection.options.store_prefix);
    crunch_store::StoreConfig::new(
        backend,
        state_dir.to_path_buf(),
        output_dir.to_path_buf(),
        store_prefix.to_string(),
    )
    .preflight_backend_identity()
    .map_err(|error| RunError::Internal(format!("opening local store for remote build dispatch: {error}")))?;
    let mut store = open_remote_dispatch_store(output_dir, state_dir, store_prefix, backend).await?;
    let priority_plan = plan_remote_dispatch_priority(selection, &inputs)?;
    let competing_goal_count = priority_plan.evidence.competing_goal_count;
    let mut live = RemoteLiveBuildObservation::start()?;
    let mut input_slots = inputs.into_iter().map(Some).collect::<Vec<_>>();
    let mut accepted_builds = Vec::with_capacity(input_slots.len());
    for (priority_index, selected_input_index) in priority_plan.ordered_input_indices.iter().enumerate() {
        let selected_slot = usize::try_from(*selected_input_index)
            .map_err(|_| RunError::Internal("remote root index does not fit in usize".to_string()))?;
        let input = input_slots
            .get_mut(selected_slot)
            .and_then(Option::take)
            .ok_or_else(|| RunError::Internal("remote priority selected missing input".to_string()))?;
        let accepted_build = run_single_remote_dispatch_step(RemoteDispatchStepInput {
            selection,
            state_dir,
            store: &mut store,
            live: &mut live,
            input,
            priority_competing_goal_count: (priority_index == 0).then_some(competing_goal_count),
        })
        .await?;
        accepted_builds.push(accepted_build);
    }
    if let Some(observer) = live.as_mut() {
        observer.report_degraded();
    }
    assert_eq!(accepted_builds.len(), input_slots.len());
    assert!(input_slots.iter().all(Option::is_none));
    Ok(remote_build::RemoteClientBuildReport {
        schema: REMOTE_CLIENT_BUILD_REPORT_SCHEMA.to_string(),
        builder: selection.options.builder.endpoint_id.clone(),
        store_prefix: store_prefix.to_string(),
        priority_decisions: vec![priority_plan.evidence],
        imported: accepted_builds,
    })
}

/// Whether one imported remote output carries the evidence an import claims.
///
/// An imported output is only worth reporting when it has a logical path, a
/// signing key that bound its PathInfo, and the artifact attestation digest the
/// import recorded. An import that admitted an unsigned or unattested output
/// would otherwise report a successful remote build.
fn is_evidenced_remote_output(output: &remote_build::RemoteImportedOutput) -> bool {
    !output.logical_path.is_empty()
        && !output.path_info_signing_key_id.is_empty()
        && !output.artifact_attestation_digest_blake3.is_empty()
}

fn classify_remote_build_imports(
    report: &remote_build::RemoteClientBuildReport,
    plan: &remote_build::operation::RemoteOperationPlan,
    expected_outputs: usize,
) -> Result<(), RunError> {
    let admitted = report.imported.iter().map(|build| build.imported.outputs.len()).sum();
    let unevidenced = report
        .imported
        .iter()
        .flat_map(|build| &build.imported.outputs)
        .filter(|output| !is_evidenced_remote_output(output))
        .count();
    remote_build::operation::classify(plan, remote_build::operation::RemoteOperationFacts::Outputs {
        expected: expected_outputs,
        admitted,
        unevidenced,
    })
}

pub(crate) async fn open_remote_dispatch_store(
    output_dir: &Path,
    state_dir: &Path,
    store_prefix: &str,
    backend: crunch_store::StoreBackend,
) -> Result<crunch_store::StoreHandle, RunError> {
    crunch_store::StoreHandle::open(crunch_store::StoreConfig {
        backend,
        state_dir: state_dir.to_path_buf(),
        output_dir: output_dir.to_path_buf(),
        remote_cache_urls: Vec::new(),
        fallback_mode: crunch_store::StoreFallbackMode::Practical,
        store_dir: store_prefix.to_string(),
        base_state_dirs: Vec::new(),
        source_admission: None,
    })
    .await
    .map_err(|err| RunError::Internal(format!("opening local store for remote build dispatch: {err}")))
}

fn plan_remote_dispatch_priority(
    selection: &RemoteBuildSelection,
    inputs: &[remote_build::RemoteClientDerivationInput],
) -> Result<remote_build::RemoteRootPriorityPlan, RunError> {
    debug_assert!(selection.options.store_prefix.starts_with('/'));
    debug_assert!(!inputs.is_empty());
    let ready_roots = inputs
        .iter()
        .enumerate()
        .map(|(input_index, input)| {
            let input_index = u32::try_from(input_index)
                .map_err(|_| RunError::Internal("remote root index does not fit in u32".to_string()))?;
            let root_identity_blake3 = remote_build::remote_root_priority_identity(
                &input.label,
                &input.drv_path,
                &selection.options.store_prefix,
            )
            .map_err(RunError::Internal)?;
            Ok(remote_build::RemoteRootPriorityCandidate {
                input_index,
                root_identity_blake3,
            })
        })
        .collect::<Result<Vec<_>, RunError>>()?;
    remote_build::plan_remote_root_priority(&standard_scheduling_policy(), &ready_roots).map_err(RunError::Internal)
}

/// A fail-fast request has only this synchronous unmet-demand lifetime. Keep
/// the original admission error authoritative even if observation is absent.
fn publish_unplaced_remote_demand(
    coordinator: &mut remote_build::RemoteCoordinatorState,
    request_id: &str,
) -> Option<crunch_remote_core::demand::WorkerDemand> {
    debug_assert!(!request_id.is_empty());
    let demand = coordinator.worker_demands.facts().find(|fact| fact.job_id == request_id)?;
    let demand = demand.clone();
    debug_assert_eq!(demand.job_id, request_id);
    let mut live = match RemoteLiveBuildObservation::start() {
        Ok(live) => live,
        Err(error) => {
            eprintln!("live build observation degraded: {error}");
            None
        }
    };
    if let Some(observer) = live.as_mut() {
        observer.owned_requests.insert(request_id.to_owned());
        observer.observe(coordinator);
    }
    remote_build::demand::retract_worker_demand(
        coordinator,
        request_id,
        crunch_remote_core::demand::Retraction::OwnerStopped,
    );
    if let Some(observer) = live.as_mut() {
        observer.observe(coordinator);
        observer.report_degraded();
    }
    Some(demand)
}

struct RemoteDispatchAdmissionInput<'a> {
    selection: &'a RemoteBuildSelection,
    coordinator: &'a mut remote_build::RemoteCoordinatorState,
    priority_competing_goal_count: Option<u32>,
    resource_requirements: Option<&'a remote_build::RemoteResourceRequirements>,
}

fn admit_remote_dispatch_attempt(
    input: RemoteDispatchAdmissionInput<'_>,
    plan: &mut remote_build::RemoteClientDispatchPlan,
    telemetry_policy: crunch_build::distributed::RemoteTelemetryPolicy,
) -> Result<(remote_build::RemoteProductionAttemptBinding, crunch_build::distributed::RemoteTelemetryBuffer), RunError>
{
    debug_assert!(!input.selection.options.builder.endpoint_id.is_empty());
    debug_assert!(input.selection.worker_concurrency > 0);
    let mut telemetry = empty_remote_telemetry_buffer();
    if let Some(competing_goal_count) = input.priority_competing_goal_count {
        telemetry = remote_build::record_remote_production_telemetry(
            &telemetry,
            remote_build::RemoteProductionTelemetryFact::PrioritySelected { competing_goal_count },
            telemetry_policy,
        );
    }
    telemetry = remote_build::record_remote_production_telemetry(
        &telemetry,
        remote_build::RemoteProductionTelemetryFact::RouteSelected,
        telemetry_policy,
    );
    if let Some(requirements) = input.resource_requirements {
        plan.client.request.resource_requirements = Some(requirements.clone());
    }
    let attempt = remote_build::admit_remote_production_dispatch(
        input.coordinator,
        &plan.client.request,
        &input.selection.options.builder.endpoint_id,
        input.selection.worker_generation,
        input.selection.worker_concurrency,
        input.selection.resource_inventory.clone(),
        &plan.client.trusted_output_keys,
        input.selection.options.now_unix_s,
    )
    .map_err(|err| {
        let message = format!("remote coordinator dispatch failed: {err}");
        match publish_unplaced_remote_demand(input.coordinator, &plan.client.request.request_id) {
            Some(demand) => RunError::UnmetWorkerDemand {
                message,
                demand: Box::new(demand),
            },
            None => RunError::Internal(message),
        }
    })?;
    for fact in [
        remote_build::RemoteProductionTelemetryFact::QueueAdmitted,
        remote_build::RemoteProductionTelemetryFact::WorkerAssigned,
        remote_build::RemoteProductionTelemetryFact::FenceAccepted,
    ] {
        telemetry = remote_build::record_remote_production_telemetry(&telemetry, fact, telemetry_policy);
    }
    Ok((attempt, telemetry))
}

pub(crate) fn prepare_remote_dispatch(
    input: RemoteDispatchPreparationInput<'_>,
) -> Result<PreparedRemoteDispatch, RunError> {
    debug_assert!(!input.selection.options.builder.endpoint_id.is_empty());
    debug_assert!(input.selection.worker_concurrency > 0);
    let endpoint_binding = input
        .selection
        .options
        .endpoint_binding
        .as_ref()
        .ok_or_else(|| RunError::Internal("remote-production-endpoint-binding-config-required".into()))?;
    let endpoint_admission = input.selection.endpoint_binding_config.admit_build(
        endpoint_binding,
        unix_time_now_s()?,
        &input.selection.options.store_prefix,
    )?;
    let telemetry_policy = input.selection.telemetry.telemetry;
    let mut plan = remote_build::plan_remote_stdio_client_dispatch(input.input, &input.selection.options)
        .map_err(RunError::Internal)?;
    let (attempt, telemetry) = admit_remote_dispatch_attempt(
        RemoteDispatchAdmissionInput {
            selection: input.selection,
            coordinator: input.coordinator,
            priority_competing_goal_count: input.priority_competing_goal_count,
            resource_requirements: input.resource_requirements,
        },
        &mut plan,
        telemetry_policy,
    )?;
    remote_build::bind_remote_production_dispatch(
        &mut plan,
        attempt.clone(),
        standard_remote_transfer_policy(),
        input.selection.failure_debug.clone(),
        input.state_dir,
    )
    .map_err(|err| RunError::Internal(format!("remote production transfer binding failed: {err}")))?;
    configure_remote_dispatch_diagnostics(input.selection, &mut plan)?;
    let request = plan.client.request.clone();
    Ok(PreparedRemoteDispatch {
        plan,
        attempt,
        telemetry,
        telemetry_policy,
        request,
        _endpoint_admission: endpoint_admission,
    })
}

pub(crate) fn configure_remote_dispatch_diagnostics(
    selection: &RemoteBuildSelection,
    plan: &mut remote_build::RemoteClientDispatchPlan,
) -> Result<(), RunError> {
    remote_build::set_remote_production_telemetry_policy(&mut plan.command, selection.telemetry.telemetry)
        .map_err(RunError::Internal)?;
    if selection.trace_health.status != remote_trace_context::RemoteTraceContextStatus::Disabled {
        remote_build::set_remote_diagnostic_trace_context(&mut plan.command, selection.trace_context.clone())
            .map_err(RunError::Internal)?;
    }
    remote_test_interruption::configure_interruption(
        &mut plan.command,
        remote_test_interruption::AFTER_INPUT_CHUNKS_ENV,
        true,
    )?;
    remote_test_interruption::configure_interruption(
        &mut plan.command,
        remote_test_interruption::AFTER_OUTPUT_CHUNKS_ENV,
        false,
    )
}

struct RemoteDispatchEffectPorts<'a> {
    selection: &'a RemoteBuildSelection,
    state_dir: &'a Path,
    coordinator: &'a mut remote_build::RemoteCoordinatorState,
    attempt: &'a remote_build::RemoteProductionAttemptBinding,
    request: &'a remote_build::ConcreteBuildRequest,
    telemetry: &'a mut crunch_build::distributed::RemoteTelemetryBuffer,
    telemetry_policy: crunch_build::distributed::RemoteTelemetryPolicy,
}

pub(crate) async fn execute_remote_dispatch(
    input: RemoteDispatchExecutionInput<'_>,
) -> Result<remote_build::RemoteClientImportedBuild, RunError> {
    debug_assert_eq!(input.prepared.request.request_id, input.prepared.plan.client.request.request_id);
    debug_assert!(!input.prepared.plan.client.trusted_output_keys.is_empty());
    remote_build::prepare_remote_production_input_transfer(
        &input.store.owned_transfer_objects(),
        &mut input.prepared.plan.command,
        &input.prepared.request,
        input.state_dir,
    )
    .await
    .map_err(|err| RunError::Internal(format!("remote input stream preparation failed: {err}")))?;
    let prepared = &mut *input.prepared;
    let request_id = &prepared.request.request_id;
    let mut session = crunch_remote_core::effect::EffectSession::for_actor_attempt(
        request_id,
        crunch_remote_core::effect::RemoteEffectBinding {
            job_id: &prepared.attempt.job_id,
            attempt_id: &prepared.attempt.attempt_id,
            fence_generation: prepared.attempt.fence_generation,
        },
        crunch_remote_core::effect::EffectActor::Client,
    )
    .map_err(|reason| RunError::Internal(format!("remote dispatch effect identity: {reason:?}")))?;
    let mut effect_ctx = RemoteDispatchEffectPorts {
        selection: input.selection,
        state_dir: input.state_dir,
        coordinator: input.coordinator,
        attempt: &prepared.attempt,
        request: &prepared.request,
        telemetry: &mut prepared.telemetry,
        telemetry_policy: prepared.telemetry_policy,
    };
    // The transport may block for the entire build. Durable observers and
    // cancellation must be able to transact while it runs.
    let transcript = run_remote_dispatch_child(&mut effect_ctx, &prepared.plan.command, &mut session)?;
    for event in &transcript.telemetry.events {
        *effect_ctx.telemetry = crunch_build::distributed::record_remote_telemetry(
            effect_ctx.telemetry,
            event.clone(),
            effect_ctx.telemetry_policy,
        );
    }
    let _coordinator_guard =
        remote_build::RemoteCoordinatorMutationGuard::acquire_wait(input.state_dir).map_err(RunError::Internal)?;
    *effect_ctx.coordinator = remote_build::load_coordinator_state(input.state_dir)?;
    let (admission, output_admission) = admit_remote_dispatch_outputs(
        &mut effect_ctx,
        input.store,
        &prepared.plan.client.trusted_output_keys,
        &mut session,
        &transcript,
    )
    .await?;
    finalize_remote_dispatch(FinalizeRemoteDispatchInput {
        effect_ctx,
        label: &prepared.plan.label,
        session: &mut session,
        transcript,
        admission,
        output_admission,
    })
}

fn run_remote_dispatch_child(
    effect_ctx: &mut RemoteDispatchEffectPorts<'_>,
    command: &remote_build::RemoteStdioCommand,
    session: &mut crunch_remote_core::effect::EffectSession<'_>,
) -> Result<remote_build::RemoteStdioTranscript, RunError> {
    match remote_build::run_stdio_remote_child(command, &effect_ctx.request.request_id, session) {
        Ok(transcript) => Ok(transcript),
        Err(error) => {
            let _coordinator_guard = remote_build::RemoteCoordinatorMutationGuard::acquire_wait(effect_ctx.state_dir)
                .map_err(RunError::Internal)?;
            *effect_ctx.coordinator = remote_build::load_coordinator_state(effect_ctx.state_dir)?;
            let failure_fact = remote_protocol_failure_fact(&error.to_string());
            let failure_observability = record_remote_failure_observability(RemoteFailureObservabilityInput {
                export_config: &effect_ctx.selection.telemetry,
                telemetry_policy: effect_ctx.telemetry_policy,
                state_dir: effect_ctx.state_dir,
                coordinator: effect_ctx.coordinator,
                attempt: effect_ctx.attempt,
                telemetry: effect_ctx.telemetry,
                fact: failure_fact,
                debug_context: Some(RemoteFailureDebugEmissionContext {
                    policy: &effect_ctx.selection.failure_debug,
                    request: effect_ctx.request,
                    route_class: &effect_ctx.selection.options.builder.endpoint_id,
                    created_unix_s: effect_ctx.selection.options.now_unix_s,
                    worker_debug: remote_failure_debug::parse_remote_worker_failure_debug_report(&error.to_string()),
                }),
            });
            Err(annotate_remote_failure_error(error, &failure_observability))
        }
    }
}

fn record_output_rejection_observability(effect_ctx: &mut RemoteDispatchEffectPorts<'_>, message: String) -> RunError {
    debug_assert!(!message.is_empty());
    debug_assert!(!effect_ctx.request.request_id.is_empty());
    let failure_observability = record_remote_failure_observability(RemoteFailureObservabilityInput {
        export_config: &effect_ctx.selection.telemetry,
        telemetry_policy: effect_ctx.telemetry_policy,
        state_dir: effect_ctx.state_dir,
        coordinator: effect_ctx.coordinator,
        attempt: effect_ctx.attempt,
        telemetry: effect_ctx.telemetry,
        fact: remote_build::RemoteProductionTelemetryFact::OutputRejected,
        debug_context: Some(RemoteFailureDebugEmissionContext {
            policy: &effect_ctx.selection.failure_debug,
            request: effect_ctx.request,
            route_class: &effect_ctx.selection.options.builder.endpoint_id,
            created_unix_s: effect_ctx.selection.options.now_unix_s,
            worker_debug: None,
        }),
    });
    annotate_remote_failure_error(RunError::Internal(message), &failure_observability)
}

async fn admit_remote_dispatch_outputs(
    effect_ctx: &mut RemoteDispatchEffectPorts<'_>,
    store: &mut crunch_store::StoreHandle,
    trusted_output_keys: &[String],
    session: &mut crunch_remote_core::effect::EffectSession<'_>,
    transcript: &remote_build::RemoteStdioTranscript,
) -> Result<(remote_build::RemoteOutputAdmissionReport, remote_build::RemoteOutputImportReport), RunError> {
    debug_assert!(!trusted_output_keys.is_empty());
    let admission = match remote_build::admit_fenced_remote_stdio_output(
        effect_ctx.coordinator,
        effect_ctx.attempt,
        true,
        effect_ctx.request,
        trusted_output_keys,
        transcript,
        effect_ctx.selection.options.now_unix_s,
    ) {
        Ok(admission) => admission,
        Err(error) => {
            return Err(record_output_rejection_observability(
                effect_ctx,
                format!("remote output import admission failed: {error}"),
            ));
        }
    };
    let output_admission = match remote_build::import_admitted_remote_stdio_outputs(
        session,
        store,
        effect_ctx.request,
        &admission,
        transcript,
        true,
        Some(crunch_store::GcRootSource::Build),
    )
    .await
    {
        Ok(output_admission) => output_admission,
        Err(error) => {
            return Err(record_output_rejection_observability(
                effect_ctx,
                format!("remote output import failed: {error}"),
            ));
        }
    };
    debug_assert_eq!(admission.request_id, effect_ctx.request.request_id);
    debug_assert_eq!(output_admission.request_id, effect_ctx.request.request_id);
    Ok((admission, output_admission))
}

struct FinalizeRemoteDispatchInput<'a> {
    effect_ctx: RemoteDispatchEffectPorts<'a>,
    label: &'a str,
    session: &'a mut crunch_remote_core::effect::EffectSession<'a>,
    transcript: remote_build::RemoteStdioTranscript,
    admission: remote_build::RemoteOutputAdmissionReport,
    output_admission: remote_build::RemoteOutputImportReport,
}

fn export_final_dispatch_telemetry(
    effect_ctx: &mut RemoteDispatchEffectPorts<'_>,
    session: &mut crunch_remote_core::effect::EffectSession<'_>,
    telemetry: &crunch_build::distributed::RemoteTelemetryBuffer,
) -> Result<
    (
        Option<remote_build::RemoteAttemptLogControlSummary>,
        remote_telemetry_export::RemoteTelemetryAdapterHealth,
        remote_telemetry_export::RemoteTelemetryExportReport,
    ),
    RunError,
> {
    debug_assert!(!effect_ctx.request.request_id.is_empty());
    let immutable_log_result = remote_build::append_remote_production_observability_log(
        session,
        &effect_ctx.request.request_id,
        effect_ctx.coordinator,
        effect_ctx.attempt,
        telemetry,
    );
    let is_root_session_used = immutable_log_result.is_ok();
    let (immutable_log, immutable_log_health) = remote_immutable_log_health(immutable_log_result);
    let telemetry_delivery = if is_root_session_used {
        remote_build::export_remote_production_telemetry(
            session,
            &effect_ctx.request.request_id,
            &effect_ctx.selection.telemetry,
            &telemetry.events,
        )
    } else {
        let mut telemetry_sender = crunch_remote_core::effect::EffectSession::for_actor_attempt(
            &effect_ctx.request.request_id,
            crunch_remote_core::effect::RemoteEffectBinding {
                job_id: &effect_ctx.attempt.job_id,
                attempt_id: &effect_ctx.attempt.attempt_id,
                fence_generation: effect_ctx.attempt.fence_generation,
            },
            crunch_remote_core::effect::EffectActor::TelemetryExport,
        )
        .map_err(|reason| RunError::Internal(format!("validated remote completed telemetry identity: {reason:?}")))?;
        remote_build::export_remote_production_telemetry(
            &mut telemetry_sender,
            &effect_ctx.request.request_id,
            &effect_ctx.selection.telemetry,
            &telemetry.events,
        )
    };
    debug_assert!(!telemetry_delivery.schema.is_empty());
    Ok((immutable_log, immutable_log_health, telemetry_delivery))
}

fn finalize_remote_dispatch(
    input: FinalizeRemoteDispatchInput<'_>,
) -> Result<remote_build::RemoteClientImportedBuild, RunError> {
    let FinalizeRemoteDispatchInput {
        mut effect_ctx,
        label,
        session,
        transcript,
        admission,
        output_admission,
    } = input;
    debug_assert_eq!(admission.request_id, effect_ctx.request.request_id);
    debug_assert_eq!(output_admission.request_id, effect_ctx.request.request_id);
    debug_assert!(!output_admission.outputs.is_empty());
    let telemetry = remote_build::record_remote_production_telemetry(
        effect_ctx.telemetry,
        remote_build::RemoteProductionTelemetryFact::OutputAdmitted,
        effect_ctx.telemetry_policy,
    );
    let completed_unix_s =
        remote_build::remote_cli_now_unix_s(&effect_ctx.request.request_id).map_err(RunError::Internal)?;
    remote_build::gateway::record_result(
        effect_ctx.coordinator,
        effect_ctx.attempt,
        &admission.output_digest_blake3,
        &admission.outputs,
        completed_unix_s,
    )
    .map_err(RunError::Internal)?;
    remote_build::gateway::record_usage(effect_ctx.coordinator, effect_ctx.attempt, &transcript);
    remote_build::complete_remote_production_attempt(
        effect_ctx.coordinator,
        effect_ctx.attempt,
        &admission.output_digest_blake3,
        completed_unix_s,
    )
    .map_err(|err| RunError::Internal(format!("remote coordinator completion failed: {err}")))?;
    let (immutable_log, immutable_log_health, telemetry_delivery) =
        export_final_dispatch_telemetry(&mut effect_ctx, session, &telemetry)?;
    let health = remote_build::RemoteAttemptObservabilityHealth {
        telemetry: remote_build::remote_telemetry_buffer_health(&telemetry),
        exporters: telemetry_delivery,
        trace_context: production_trace_health(effect_ctx.selection, &transcript),
        immutable_log: immutable_log_health,
        non_claim: remote_build::REMOTE_OBSERVABILITY_NON_CLAIM.to_string(),
    };
    let _health_persistence = remote_build::update_remote_production_observability_health(
        effect_ctx.coordinator,
        effect_ctx.attempt,
        health.clone(),
    );
    Ok(remote_build::RemoteClientImportedBuild {
        label: label.to_string(),
        request_id: effect_ctx.request.request_id.clone(),
        imported: output_admission,
        observability: remote_build::RemoteAttemptObservabilityReport {
            events: telemetry.events,
            health,
            immutable_log,
        },
    })
}

fn remote_immutable_log_health(
    result: Result<remote_build::RemoteAttemptLogControlSummary, String>,
) -> (
    Option<remote_build::RemoteAttemptLogControlSummary>,
    remote_telemetry_export::RemoteTelemetryAdapterHealth,
) {
    match result {
        Ok(summary) => (
            Some(summary),
            remote_build::remote_observability_adapter_health(
                remote_telemetry_export::RemoteTelemetryAdapterStatus::Succeeded,
                "remote-observability-log-persisted",
            ),
        ),
        Err(reason) => (
            None,
            remote_build::remote_observability_adapter_health(
                remote_telemetry_export::RemoteTelemetryAdapterStatus::Failed,
                &reason,
            ),
        ),
    }
}

fn production_trace_health(
    selection: &RemoteBuildSelection,
    transcript: &remote_build::RemoteStdioTranscript,
) -> remote_trace_context::RemoteTraceContextHealth {
    if selection.trace_health.status != remote_trace_context::RemoteTraceContextStatus::Accepted {
        return selection.trace_health.clone();
    }
    let Some(server_health) = transcript.trace_context_health.as_ref() else {
        return remote_trace_context::RemoteTraceContextHealth {
            status: remote_trace_context::RemoteTraceContextStatus::Dropped,
            reason_code: "remote-trace-context-ack-missing".to_string(),
            context_digest_blake3: None,
            non_claim: remote_trace_context::REMOTE_TRACE_CONTEXT_NON_CLAIM.to_string(),
        };
    };
    if server_health.status != remote_trace_context::RemoteTraceContextStatus::Accepted
        || server_health.context_digest_blake3 != selection.trace_health.context_digest_blake3
    {
        return remote_trace_context::RemoteTraceContextHealth {
            status: remote_trace_context::RemoteTraceContextStatus::Dropped,
            reason_code: "remote-trace-context-ack-mismatch".to_string(),
            context_digest_blake3: None,
            non_claim: remote_trace_context::REMOTE_TRACE_CONTEXT_NON_CLAIM.to_string(),
        };
    }
    debug_assert_eq!(server_health.context_digest_blake3, selection.trace_health.context_digest_blake3);
    debug_assert_eq!(server_health.status, remote_trace_context::RemoteTraceContextStatus::Accepted);
    server_health.clone()
}

pub(crate) fn remote_client_build_json_report(
    report: &remote_build::RemoteClientBuildReport,
    file: &Path,
    output_dir: &Path,
    state_dir: &Path,
) -> Result<serde_json::Value, RunError> {
    debug_assert!(report.store_prefix.starts_with('/'));
    debug_assert!(!file.as_os_str().is_empty());
    let outcomes = report
        .imported
        .iter()
        .map(|build| remote_client_build_outcome_json(report, build, output_dir))
        .collect::<Result<Vec<_>, _>>()?;
    let succeeded_total = remote_report_count(outcomes.len())?;
    let telemetry_take_count = usize::try_from(crunch_build::distributed::MAX_REMOTE_TELEMETRY_EVENT_CAPACITY)
        .map_err(|_| RunError::Internal("remote telemetry event capacity does not fit in usize".to_string()))?;
    let telemetry_events = report
        .imported
        .iter()
        .flat_map(|build| build.observability.events.iter().cloned())
        .take(telemetry_take_count)
        .collect::<Vec<_>>();
    let remote_observability = report
        .imported
        .iter()
        .map(|build| {
            serde_json::json!({
                "health": &build.observability.health,
                "immutable_log": &build.observability.immutable_log,
            })
        })
        .collect::<Vec<_>>();
    Ok(serde_json::json!({
        "schema": BUILD_JSON_REPORT_SCHEMA,
        "file": file.display().to_string(),
        "output_dir": output_dir.display().to_string(),
        "state_dir": state_dir.display().to_string(),
        "store_dir": &report.store_prefix,
        "scheduler_policy": standard_scheduling_policy(),
        "hermeticity_mode": REMOTE_BUILD_HERMETICITY_MODE,
        "hermeticity_audit_events": [],
        "build_environment_reports": [],
        "network_policy_reports": [],
        "action_result_reports": [],
        "native_dynamic_plans": [],
        "scheduler_priority_decisions": &report.priority_decisions,
        "remote_telemetry_events": telemetry_events,
        "remote_observability": remote_observability,
        "frontend_artifact_attestations": [],
        "ast_grep_structural_evidence": [],
        "ast_grep_structural_evidence_diagnostics": [],
        "cargo_build_evidence": [],
        "cargo_build_evidence_diagnostics": [],
        "diagnostic_persistence_failures": [],
        "counts": {
            "succeeded_total": succeeded_total,
            "built_total": 0,
            "cached_total": succeeded_total,
            "failed_total": 0,
        },
        "outcomes": outcomes,
        "failed": [],
        "fod_mismatches": [],
    }))
}

fn remote_client_build_outcome_json(
    report: &remote_build::RemoteClientBuildReport,
    build: &remote_build::RemoteClientImportedBuild,
    output_dir: &Path,
) -> Result<serde_json::Value, RunError> {
    let outputs = build
        .imported
        .outputs
        .iter()
        .map(|output| remote_client_build_output_json(report, &build.imported.transfer, output, output_dir))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(serde_json::json!({
        "drv_key": &build.request_id,
        "label": &build.label,
        "cached": true,
        "log_file": null,
        "outputs": outputs,
    }))
}

fn remote_client_build_output_json(
    report: &remote_build::RemoteClientBuildReport,
    transfer: &remote_build::RemoteTransferReport,
    output: &remote_build::RemoteImportedOutput,
    output_dir: &Path,
) -> Result<serde_json::Value, RunError> {
    Ok(serde_json::json!({
        "name": &output.name,
        "path": remote_client_output_path(RemoteClientOutputPathRequest {
            logical_path: &output.logical_path,
            store_prefix: &report.store_prefix,
            output_dir,
        })?,
        "artifact_attestation": {
            "logical_path": &output.logical_path,
            "path": &output.artifact_attestation_path,
        },
        "substitution": remote_client_substitution_json(transfer),
    }))
}

fn remote_client_substitution_json(transfer: &remote_build::RemoteTransferReport) -> serde_json::Value {
    let mut fields = serde_json::Map::new();
    fields.insert("mode".to_string(), serde_json::json!(&transfer.mode_label));
    fields.insert("transferred_bytes".to_string(), serde_json::json!(transfer.transferred_bytes));
    fields.insert("reused_bytes".to_string(), serde_json::json!(transfer.reused_bytes));
    if let Some(reason) = &transfer.fallback_reason {
        fields.insert("fallback_reason".to_string(), serde_json::json!(reason));
    }
    serde_json::Value::Object(fields)
}

struct RemoteClientOutputPathRequest<'a> {
    logical_path: &'a str,
    store_prefix: &'a str,
    output_dir: &'a Path,
}

fn remote_client_output_path(request: RemoteClientOutputPathRequest<'_>) -> Result<String, RunError> {
    let suffix = request
        .logical_path
        .strip_prefix(request.store_prefix)
        .ok_or_else(|| RunError::Internal("remote output path has wrong store prefix".to_string()))?;
    let suffix = suffix.strip_prefix('/').unwrap_or(suffix);
    Ok(request.output_dir.join(suffix).display().to_string())
}

fn remote_report_count(count: usize) -> Result<u32, RunError> {
    u32::try_from(count).map_err(|_| RunError::Internal("remote build report count overflow".to_string()))
}

struct OfflineSourcePreflightRequest<'a> {
    enabled: bool,
    file: &'a Path,
    import_entries: &'a [OsString],
    state_dir: &'a Path,
    store_prefix: &'a str,
    trust: Option<&'a source_bundle::SourceStoreTrust<'a>>,
    output_mode: BuildOutputMode,
}

fn run_offline_source_preflight_if_requested(
    request: OfflineSourcePreflightRequest<'_>,
) -> Result<Option<source_bundle::SourceOfflinePreflightReport>, RunError> {
    debug_assert!(!request.store_prefix.is_empty());
    debug_assert!(request.store_prefix.starts_with('/'));
    if !request.enabled {
        return Ok(None);
    }
    let preflight = source_bundle::offline_preflight_for_file(
        request.file,
        request.import_entries,
        request.state_dir,
        request.store_prefix,
        request.trust,
    )?;
    if source_bundle::source_offline_preflight_is_ready(&preflight) {
        return Ok(Some(preflight));
    }
    if request.output_mode == BuildOutputMode::EvaluationStream {
        eprintln!(
            "error: offline source preflight failed before evaluation stream admission: readiness={:?}",
            preflight.ready_class
        );
    } else {
        source_bundle::print_offline_preflight_report(&preflight, request.output_mode == BuildOutputMode::Json)?;
    }
    Err(RunError::Reported(1))
}

struct OfflineExprPreflightRequest<'a> {
    enabled: bool,
    expr: &'a str,
    import_entries: &'a [OsString],
    state_dir: &'a Path,
    store_prefix: &'a str,
    trust: Option<&'a source_bundle::SourceStoreTrust<'a>>,
    output_mode: BuildOutputMode,
}

fn run_offline_source_preflight_for_expr_if_requested(
    request: OfflineExprPreflightRequest<'_>,
) -> Result<Option<source_bundle::SourceOfflinePreflightReport>, RunError> {
    if !request.enabled {
        return Ok(None);
    }
    let root = expression_scratch::InlineRoot::stage(request.expr)?;
    run_offline_source_preflight_if_requested(OfflineSourcePreflightRequest {
        enabled: true,
        file: root.path(),
        import_entries: request.import_entries,
        state_dir: request.state_dir,
        store_prefix: request.store_prefix,
        trust: request.trust,
        output_mode: request.output_mode,
    })
}

struct ExprFetchOverridePlanRequest<'a> {
    is_enabled: bool,
    expr: &'a str,
    import_paths: &'a [std::ffi::OsString],
    state_dir: &'a Path,
    store_prefix: &'a str,
    trust: Option<&'a source_bundle::SourceStoreTrust<'a>>,
}

fn source_fetch_override_plan_for_expr_if_requested(
    request: ExprFetchOverridePlanRequest<'_>,
) -> Result<Option<source_bundle::SourceFetchOverridePlan>, RunError> {
    if !request.is_enabled {
        return Ok(None);
    }
    let root = expression_scratch::InlineRoot::stage(request.expr)?;
    source_bundle::source_fetch_override_plan_for_file(
        root.path(),
        request.import_paths,
        request.state_dir,
        request.store_prefix,
        request.trust,
    )
    .map(Some)
}

const SOURCE_ROOT_STORE_DIGEST_BYTES: usize = 20;
#[cfg(test)]
const NIX_BASE32_STORE_HASH_CHARS: usize = 32;
#[cfg(test)]
const FIRST_SOURCE_ROOT_PATCH_ORDER: u32 = 1;
const HEX_CHARS_PER_BYTE: usize = 2;
const HEX_RADIX: u32 = 16;

pub(crate) fn source_root_provider_store_name(output_digest_hex: &str) -> Result<String, RunError> {
    let digest_bytes = decode_blake3_hex(output_digest_hex)?;
    let hash_part = nix_compat::nixbase32::encode(&digest_bytes[..SOURCE_ROOT_STORE_DIGEST_BYTES]);
    Ok(format!("{hash_part}-{}", bootstrap_source_root::PROVIDER_NAME))
}

fn decode_blake3_hex(value: &str) -> Result<[u8; blake3::OUT_LEN], RunError> {
    let expected_hex_chars = blake3::OUT_LEN
        .checked_mul(HEX_CHARS_PER_BYTE)
        .ok_or_else(|| RunError::Internal("BLAKE3 hex length overflowed usize".to_string()))?;
    if value.len() != expected_hex_chars {
        return Err(RunError::Internal(format!(
            "source-root provider output digest must be {expected_hex_chars} lowercase hex chars"
        )));
    }
    debug_assert_eq!(value.len(), expected_hex_chars);
    let mut bytes = [0u8; blake3::OUT_LEN];
    for (idx, byte) in bytes.iter_mut().enumerate() {
        let start = idx
            .checked_mul(HEX_CHARS_PER_BYTE)
            .ok_or_else(|| RunError::Internal("BLAKE3 hex byte offset overflowed usize".to_string()))?;
        let end = start
            .checked_add(HEX_CHARS_PER_BYTE)
            .ok_or_else(|| RunError::Internal("BLAKE3 hex byte end overflowed usize".to_string()))?;
        let pair = &value[start..end];
        if !pair.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) {
            return Err(RunError::Internal("source-root provider output digest must be lowercase hex".to_string()));
        }
        *byte = u8::from_str_radix(pair, HEX_RADIX).map_err(|err| {
            RunError::Internal(format!("parsing source-root provider output digest byte {idx}: {err}"))
        })?;
    }
    debug_assert!(value.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()));
    Ok(bytes)
}

struct LoadedStage0InventoryPolicy {
    policy: protected_exec::ProtectedExecPolicy,
    digest_blake3: String,
}

fn load_stage0_inventory_policy(path: &Path) -> Result<LoadedStage0InventoryPolicy, RunError> {
    let nickel_search_dirs: Vec<OsString> = Vec::new();
    let inventory: protected_exec::Stage0Inventory = bootstrap_operation::capability(
        mantle_application_contract::bootstrap_effects::BootstrapEffect::ReadInput,
        || {
            crunch_eval::evaluate_and_deserialize(path, &nickel_search_dirs)
                .map_err(|e| RunError::Eval(format!("loading stage0 inventory {}: {e}", path.display())))
        },
    )?;
    let policy = protected_exec::ProtectedExecPolicy::from_inventory(inventory)
        .map_err(|e| RunError::Internal(format!("validating stage0 inventory {}: {e}", path.display())))?;
    let digest_blake3 = policy.inventory_digest_blake3().to_string();
    Ok(LoadedStage0InventoryPolicy { policy, digest_blake3 })
}

fn run_bootstrap_from_command(ctx: &RunContext, command: &Command) -> Result<(), RunError> {
    match command {
        Command::Bootstrap {
            action,
            output,
            fetch,
            source_root,
            stagex_lineage,
            stagex_transition_root,
            offline_source_preflight,
            packages,
        } => {
            if let Some(action) = action {
                return run_bootstrap_action(ctx, action);
            }
            run_bootstrap_command(BootstrapCommandRequest {
                ctx,
                output,
                fetch: *fetch,
                source_root: source_root.as_deref(),
                stagex_lineage: stagex_lineage.as_deref(),
                stagex_transition_root: stagex_transition_root.as_deref(),
                offline_source_preflight: *offline_source_preflight,
                packages,
            })
        }
        _ => Err(RunError::Internal("bootstrap helper requires a bootstrap command".to_string())),
    }
}

fn run_bootstrap_full_source_host_tools(action: &BootstrapAction) -> Result<(), RunError> {
    let BootstrapAction::FullSourceRustHostTools {
        admission_report,
        make_root,
        make_attestation,
        cmake_root,
        cmake_attestation,
        python_root,
        python_attestation,
        perl_root,
        perl_attestation,
        busybox_root,
        busybox_attestation,
        linux_headers_root,
        linux_headers_attestation,
        output_dir,
    } = action
    else {
        return Err(RunError::Internal("expected FullSourceRustHostTools action".to_string()));
    };
    debug_assert!(!admission_report.as_os_str().is_empty());
    debug_assert!(!output_dir.as_os_str().is_empty());
    let manifest = full_source_rust_binding_shell::materialize_full_source_rust_host_tools(
        full_source_rust_binding_shell::FullSourceRustHostToolMaterializationRequest {
            admission_report_path: admission_report,
            make_root,
            make_attestation_path: make_attestation,
            cmake_root,
            cmake_attestation_path: cmake_attestation,
            python_root,
            python_attestation_path: python_attestation,
            perl_root,
            perl_attestation_path: perl_attestation,
            busybox_root,
            busybox_attestation_path: busybox_attestation,
            linux_headers_root,
            linux_headers_attestation_path: linux_headers_attestation,
            output_dir,
        },
    )
    .map_err(|error| RunError::Build(format!("full-source Rust host-tool evidence: {error}")))?;
    eprintln!("Materialized full-source Rust host-tool manifest {}", manifest.display());
    Ok(())
}

fn run_bootstrap_full_source_admit(ctx: &RunContext, action: &BootstrapAction) -> Result<(), RunError> {
    let BootstrapAction::FullSourceProviderAdmit {
        provider_dir,
        expected_output_blake3,
        source_closure,
        expected_source_closure_blake3,
        report,
        adopt_state,
    } = action
    else {
        return Err(RunError::Internal("expected FullSourceProviderAdmit action".to_string()));
    };
    debug_assert!(!provider_dir.as_os_str().is_empty());
    debug_assert!(ctx.store_prefix.starts_with('/'));
    let prepared = full_source_provider::cmd_admit_full_source_provider_deferred(
        provider_dir,
        expected_output_blake3,
        source_closure,
        expected_source_closure_blake3,
        report,
    )?;
    let adoption = (*adopt_state)
        .then(|| {
            full_source_provider::adopt_admitted_full_source_provider(
                &prepared.report,
                &ctx.store,
                &ctx.resolved_state_dir,
                &ctx.store_prefix,
                ctx.store_backend,
            )
        })
        .transpose()?;
    full_source_provider::render_full_source_provider_admission(&prepared, provider_dir, report, ctx.json)?;
    if let Some(logical_path) = adoption {
        eprintln!("Adopted admitted provider into local state: {logical_path}");
    }
    Ok(())
}

fn run_bootstrap_provider_or_validate_action(ctx: &RunContext, action: &BootstrapAction) -> Result<(), RunError> {
    debug_assert!(ctx.store_prefix.starts_with('/'));
    debug_assert!(!ctx.resolved_state_dir.as_os_str().is_empty());
    match action {
        BootstrapAction::RustSourceProvider {
            recipe,
            route_plan,
            full_source_admission,
            full_source_host_tools,
            full_source_rust_sources,
            import_dir,
            smoke,
            smoke_evidence_dir,
            output_dir,
            scratch_dir,
        } => cmd_bootstrap_rust_source_provider(RustSourceProviderCommandRequest {
            recipe,
            route_plan: route_plan.as_deref(),
            full_source_admission: full_source_admission.as_deref(),
            full_source_host_tools: full_source_host_tools.as_deref(),
            full_source_rust_sources: full_source_rust_sources.as_deref(),
            import_dir: import_dir.as_deref(),
            output_dir,
            scratch_dir: scratch_dir.as_deref(),
            verbose: ctx.verbose,
            smoke: *smoke,
            smoke_evidence_dir: smoke_evidence_dir.as_deref(),
        }),
        BootstrapAction::FullSourceRustHostTools { .. } => run_bootstrap_full_source_host_tools(action),
        BootstrapAction::FullSourceProviderAdmit { .. } => run_bootstrap_full_source_admit(ctx, action),
        BootstrapAction::NativeToolchainClosure {
            rust_source_provider,
            host_root,
            target_root,
            output,
        } => native_toolchain_closure::cmd_materialize_native_toolchain_closure(
            native_toolchain_closure::NativeToolchainClosureOptions {
                rust_source_provider,
                host_root,
                target_root,
                output,
            },
        ),
        BootstrapAction::Validate {
            target,
            import_paths,
            evidence_dir,
            warmups,
            resume,
            jobs,
            strict_hermetic,
            impure,
        } => bootstrap_validate::cmd_bootstrap_validate(ctx, bootstrap_validate::BootstrapValidateOptions {
            target: target.clone(),
            import_paths: import_paths.clone(),
            evidence_dir: evidence_dir.clone(),
            warmups: warmups.clone(),
            resume: *resume,
            jobs: *jobs,
            strict_hermetic: *strict_hermetic,
            impure: *impure,
        }),
        _ => Err(RunError::Internal("unexpected bootstrap provider action".to_string())),
    }
}

fn run_bootstrap_action(ctx: &RunContext, action: &BootstrapAction) -> Result<(), RunError> {
    match action {
        BootstrapAction::ElfRelocate {
            file,
            depth,
            needed,
            runpath,
        } => {
            let count = elf_dynamic_fixup_shell::relocate_declared_file(file, *depth, needed, runpath)
                .map_err(|error| RunError::Build(error.to_string()))?;
            if ctx.json {
                println!("{}", serde_json::json!({ "file": file, "rewrite_count": count }));
            } else {
                println!("relocated {count} ELF dynamic references in {}", file.display());
            }
            Ok(())
        }
        BootstrapAction::Capabilities => source_root_capability::cmd_source_root_capabilities(ctx.json),
        BootstrapAction::TrustReport { proof_root } => {
            source_built_fixed_point_trust_report::cmd_bootstrap_trust_report(proof_root, ctx.json)
        }
        BootstrapAction::SourceBuiltReplay {
            proof_root,
            stage_id,
            capture_fd,
            expected_proof_digest,
            expected_action_plan_digest,
            host_mantle_digest,
            bwrap,
        } => source_built_fixed_point_shell::cmd_source_built_replay(
            proof_root,
            stage_id,
            *capture_fd,
            expected_proof_digest,
            expected_action_plan_digest,
            host_mantle_digest,
            bwrap,
        ),
        BootstrapAction::ParityReport { require } => {
            bootstrap_parity::cmd_bootstrap_parity_report(Path::new("."), require, ctx.json)
        }
        _ => run_bootstrap_provider_or_validate_action(ctx, action),
    }
}

struct RustSourceProviderCommandRequest<'a> {
    recipe: &'a Path,
    route_plan: Option<&'a Path>,
    full_source_admission: Option<&'a Path>,
    full_source_host_tools: Option<&'a Path>,
    full_source_rust_sources: Option<&'a Path>,
    import_dir: Option<&'a Path>,
    output_dir: &'a Path,
    scratch_dir: Option<&'a Path>,
    verbose: bool,
    smoke: bool,
    smoke_evidence_dir: Option<&'a Path>,
}

fn cmd_bootstrap_rust_source_provider(request: RustSourceProviderCommandRequest<'_>) -> Result<(), RunError> {
    debug_assert!(!request.recipe.as_os_str().is_empty());
    debug_assert!(!request.output_dir.as_os_str().is_empty());
    if let Some(import_dir) = request.import_dir {
        return cmd_import_rust_source_provider(
            import_dir,
            request.output_dir,
            request.smoke,
            request.smoke_evidence_dir,
        );
    }
    let scratch = bootstrap_operation::capability(
        mantle_application_contract::bootstrap_effects::BootstrapEffect::WriteOutput,
        || rust_source_provider_scratch::prepare_rust_source_provider_scratch(request.scratch_dir),
    )?;
    match materialize_requested_rust_source_provider(&request, scratch.path()) {
        Ok(materialized) => {
            let prepared_smoke = if request.smoke {
                Some(bootstrap_operation::prepare_provider_smoke(
                    &materialized.output_path,
                    request.smoke_evidence_dir,
                )?)
            } else {
                None
            };
            eprintln!("Materialized Rust source provider {}", materialized.output_path.display());
            eprintln!("  recipe_digest_blake3: {}", materialized.recipe_digest_blake3);
            eprintln!("  metadata_path: {}", materialized.metadata_path.display());
            eprintln!("  metadata_digest_blake3: {}", materialized.metadata_digest_blake3);
            if matches!(&scratch, rust_source_provider_scratch::RustSourceProviderScratch::Persistent(_)) {
                eprintln!("  retained_scratch: {}", scratch.path().display());
            }
            if let Some(prepared) = prepared_smoke {
                render_rust_source_provider_smoke(prepared)?;
            }
            Ok(())
        }
        Err(err) => {
            let preserved_scratch = scratch.preserve();
            Err(RunError::Build(format!(
                "Rust source provider materialization failed closed: {err} preserved_scratch={}",
                preserved_scratch.display()
            )))
        }
    }
}

fn materialize_requested_rust_source_provider(
    request: &RustSourceProviderCommandRequest<'_>,
    scratch_dir: &Path,
) -> Result<rust_source_provider::RustSourceProviderMaterialization, rust_source_provider::RustSourceProviderError> {
    debug_assert!(!request.recipe.as_os_str().is_empty());
    debug_assert!(!scratch_dir.as_os_str().is_empty());
    if request.full_source_admission.is_none() && request.full_source_host_tools.is_some() {
        return Err(rust_source_provider::RustSourceProviderError::Validate(
            "--full-source-host-tools requires --full-source-admission".to_string(),
        ));
    }
    if request.full_source_admission.is_none() && request.full_source_rust_sources.is_some() {
        return Err(rust_source_provider::RustSourceProviderError::Validate(
            "--full-source-rust-sources requires --full-source-admission".to_string(),
        ));
    }
    if let Some(admission_report_path) = request.full_source_admission {
        let host_tool_manifest_path = request.full_source_host_tools.ok_or_else(|| {
            rust_source_provider::RustSourceProviderError::Validate(
                "full-source native admission requires --full-source-host-tools".to_string(),
            )
        })?;
        let rust_source_archive_dir = request.full_source_rust_sources.ok_or_else(|| {
            rust_source_provider::RustSourceProviderError::Validate(
                "full-source native admission requires --full-source-rust-sources".to_string(),
            )
        })?;
        return rust_source_provider::materialize_full_source_bound_rust_provider_with_route_plan(
            request.recipe,
            request.route_plan,
            admission_report_path,
            host_tool_manifest_path,
            rust_source_archive_dir,
            request.output_dir,
            scratch_dir,
            request.verbose,
        );
    }
    rust_source_provider::materialize_rust_source_provider_with_route_plan(
        request.recipe,
        request.route_plan,
        request.output_dir,
        scratch_dir,
        request.verbose,
    )
}

fn cmd_import_rust_source_provider(
    import_dir: &Path,
    output_dir: &Path,
    smoke: bool,
    smoke_evidence_dir: Option<&Path>,
) -> Result<(), RunError> {
    let provider_copy = rust_source_provider::import_rust_source_provider(import_dir, output_dir)
        .map_err(|err| RunError::Build(format!("Rust source provider import failed closed: {err}")))?;
    let prepared_smoke = if smoke {
        Some(bootstrap_operation::prepare_provider_smoke(&provider_copy.output_path, smoke_evidence_dir)?)
    } else {
        None
    };
    eprintln!("Imported Rust source provider {}", provider_copy.output_path.display());
    eprintln!("  input: {}", provider_copy.input_path.display());
    eprintln!("  metadata_path: {}", provider_copy.validation.metadata_path.display());
    eprintln!("  metadata_digest_blake3: {}", provider_copy.validation.metadata_digest_blake3);
    eprintln!("  policy_digest_blake3: {}", provider_copy.validation.validation.policy_digest_blake3);
    if let Some(prepared) = prepared_smoke {
        render_rust_source_provider_smoke(prepared)?;
    }
    Ok(())
}

fn render_rust_source_provider_smoke(prepared: bootstrap_operation::PreparedProviderSmoke) -> Result<(), RunError> {
    let smoke = &prepared.smoke;
    let evidence = &prepared.evidence;
    debug_assert!(!smoke.target_triple.is_empty());
    debug_assert!(!smoke.output_digest_blake3.is_empty());
    eprintln!("Smoked Rust source provider {}", smoke.provider_path.display());
    eprintln!("  rustc_path: {}", smoke.rustc_path.display());
    eprintln!("  target_triple: {}", smoke.target_triple);
    eprintln!("  smoke_source: {}", smoke.source_path.display());
    eprintln!("  smoke_output: {}", smoke.output_path.display());
    eprintln!("  smoke_output_digest_blake3: {}", smoke.output_digest_blake3);
    if !smoke.stdout.is_empty() {
        eprintln!("  smoke_stdout: {}", smoke.stdout.trim_end());
    }
    if !smoke.stderr.is_empty() {
        eprintln!("  smoke_stderr: {}", smoke.stderr.trim_end());
    }
    if let Some(evidence) = evidence {
        eprintln!("  smoke_evidence_dir: {}", evidence.evidence_dir.display());
        eprintln!("  smoke_evidence_summary: {}", evidence.summary_path.display());
        eprintln!("  smoke_evidence_metadata_digest_blake3: {}", evidence.metadata_digest_blake3);
        eprintln!("  smoke_evidence_policy_digest_blake3: {}", evidence.policy_digest_blake3);
    }
    Ok(())
}

struct BootstrapCommandRequest<'a> {
    ctx: &'a RunContext,
    output: &'a Path,
    fetch: bool,
    source_root: Option<&'a Path>,
    stagex_lineage: Option<&'a Path>,
    stagex_transition_root: Option<&'a Path>,
    offline_source_preflight: bool,
    packages: &'a [String],
}

fn run_bootstrap_command(request: BootstrapCommandRequest<'_>) -> Result<(), RunError> {
    debug_assert!(!request.output.as_os_str().is_empty());
    debug_assert!(!request.ctx.store.as_os_str().is_empty());
    let mode =
        bootstrap_source_root::select_bootstrap_provider(request.fetch, request.source_root, request.stagex_lineage)
            .map_err(|err| RunError::Internal(err.to_string()))?;
    match mode {
        bootstrap_source_root::BootstrapProviderMode::LegacyFetch => cmd_bootstrap_fetch(BootstrapFetchRequest {
            output: request.output,
            store_dir: &request.ctx.store,
            state_dir: &request.ctx.resolved_state_dir,
            backend: request.ctx.store_backend,
            verbose: request.ctx.verbose,
            offline_source_preflight: request.offline_source_preflight,
        }),
        bootstrap_source_root::BootstrapProviderMode::SourceRoot => {
            let manifest_path = request
                .source_root
                .ok_or_else(|| RunError::Internal("source-root mode requires a manifest path".to_string()))?;
            source_root_provider_flow::materialize_source_root_provider(
                request.output,
                manifest_path,
                &request.ctx.store,
                request.ctx.verbose,
            )
        }
        bootstrap_source_root::BootstrapProviderMode::StagexLineage => {
            let manifest_path = request
                .stagex_lineage
                .ok_or_else(|| RunError::Internal("stagex-lineage mode requires a manifest path".to_string()))?;
            let transition_root = request.stagex_transition_root.ok_or_else(|| {
                RunError::Internal("stagex-lineage provider publication requires --stagex-transition-root".to_string())
            })?;
            cmd_bootstrap_stagex_lineage(request.output, manifest_path, transition_root)
        }
        bootstrap_source_root::BootstrapProviderMode::FullSource => Err(RunError::Internal(
            "full-source mode is selected by bootstrap/seed.ncl, not the compatibility bootstrap command".to_string(),
        )),
        bootstrap_source_root::BootstrapProviderMode::NixPackages => cmd_bootstrap(request.output, request.packages),
    }
}

fn cmd_bootstrap_stagex_lineage(output: &Path, manifest_path: &Path, transition_root: &Path) -> Result<(), RunError> {
    let provider_outcome = stagex_provider::materialize_stagex_provider(stagex_provider::StagexProviderRequest {
        lineage_manifest_path: manifest_path,
        transition_root,
        output_path: output,
    })
    .map_err(|error| RunError::Internal(error.to_string()))?;
    debug_assert!(!provider_outcome.output_digest_blake3.is_empty());
    debug_assert!(!provider_outcome.receipt_path.as_os_str().is_empty());
    eprintln!("StageX intermediate provider published:");
    eprintln!("  output: {}", provider_outcome.output_path.display());
    eprintln!("  receipt: {}", provider_outcome.receipt_path.display());
    eprintln!("  normalized_provider_digest_blake3: {}", provider_outcome.normalized_provider_digest_blake3);
    eprintln!("  output_digest_blake3: {}", provider_outcome.output_digest_blake3);
    eprintln!("  final_bundle_digest_blake3: {}", provider_outcome.final_bundle_digest_blake3);
    eprintln!(
        "  provider_validation_audit_digest_blake3: {}",
        provider_outcome.provider_validation_audit_digest_blake3
    );
    eprintln!(
        "  provider_validation_report_digest_blake3: {}",
        provider_outcome.provider_validation_report_digest_blake3
    );
    Ok(())
}

fn run_project_command(ctx: &RunContext, command: &Command) -> Result<(), RunError> {
    let cwd = current_dir_or_error()?;
    debug_assert!(!cwd.as_os_str().is_empty());
    debug_assert!(ctx.store_prefix.starts_with('/'));
    match command {
        Command::Init => {
            command_input::admit_project_lifecycle_for(ProjectOperation::Init, &cwd, &[])?;
            project_cmd::cmd_init(&cwd)
        }
        Command::Check { probes, trust } => {
            command_input::admit_project_lifecycle_for(ProjectOperation::Check, &cwd, &[])?;
            let output = if ctx.json {
                project_cmd::ProjectCheckOutput::Json
            } else {
                project_cmd::ProjectCheckOutput::Human
            };
            project_cmd::cmd_check(&cwd, output, *probes, *trust)
        }
        Command::Show => {
            command_input::admit_project_lifecycle_for(ProjectOperation::Show, &cwd, &[])?;
            project_cmd::cmd_show(&cwd)
        }
        Command::Refresh { no_network, names } => {
            command_input::admit_project_lifecycle_for(ProjectOperation::Refresh, &cwd, names)?;
            project_cmd::cmd_refresh(&cwd, names, *no_network)
        }
        Command::ListStale { no_network } => {
            command_input::admit_project_lifecycle_for(ProjectOperation::ListStale, &cwd, &[])?;
            project_cmd::cmd_list_stale(&cwd, *no_network)
        }
        Command::Upgrade => {
            command_input::admit_project_lifecycle_for(ProjectOperation::Upgrade, &cwd, &[])?;
            project_cmd::cmd_upgrade(&cwd)
        }
        _ => Err(RunError::Internal("project helper requires a project command".to_string())),
    }
}

fn run_release_command(ctx: &RunContext, action: ReleaseAction) -> Result<(), RunError> {
    release_cmd::cmd_release(action, &current_dir_or_error()?, &ctx.resolved_state_dir, ctx.json)
}

fn run_attest_command(ctx: &RunContext, action: AttestAction) -> Result<(), RunError> {
    attest_cmd::cmd_attest(
        action,
        &current_dir_or_error()?,
        &ctx.store,
        &ctx.resolved_state_dir,
        ctx.store_backend,
        &ctx.store_prefix,
        &ctx.base_state_dirs,
        ctx.store_source_admission().as_ref(),
        ctx.json,
    )
}

struct RustPlanCaptureRequest<'a> {
    root: PathBuf,
    cargo: &'a Path,
    rustc: &'a Path,
    compiler_policy_mode: &'a str,
    compiler_policy_provider_manifest: Option<&'a Path>,
    compiler_policy_provider_manifest_digest: Option<&'a str>,
    targets: &'a [String],
    profile: &'a str,
    features: &'a [String],
    all_features: bool,
    no_default_features: bool,
    no_cargo_oracle: bool,
    c_compiler_route_json: Option<&'a str>,
    deterministic_release_paths: bool,
    execution_output_root: Option<&'a Path>,
}

struct CapturedRustPlan {
    receipt: rust_plan::RustPlanReceipt,
    compiler_policy: rust_plan::RustCompilerPolicySelection,
    c_compiler_route: Option<source_toolchain_closure::ReceiptBoundCCompilerRoute>,
}

fn capture_rust_plan_command(request: RustPlanCaptureRequest<'_>) -> Result<CapturedRustPlan, RunError> {
    debug_assert!(!request.root.as_os_str().is_empty());
    debug_assert!(!request.cargo.as_os_str().is_empty());
    debug_assert!(!request.rustc.as_os_str().is_empty());
    rust_plan_execution::through_rust_port(
        mantle_application_contract::rust_operations::RustOperation::CapturePlan,
        || {
            let c_compiler_route =
                rust_plan::receipt_bound_c_compiler_route_from_cli_json(request.c_compiler_route_json)?;
            let path_remaps = if request.deterministic_release_paths {
                rust_plan::deterministic_release_path_remaps_with_c_compiler(
                    &request.root,
                    request.execution_output_root,
                    c_compiler_route.as_ref(),
                )
            } else {
                Vec::new()
            };
            let compiler_policy = rust_plan::rust_compiler_policy_selection(
                request.compiler_policy_mode,
                request.compiler_policy_provider_manifest.map(Path::to_path_buf),
                request.compiler_policy_provider_manifest_digest.map(str::to_string),
            )?;
            let profile_table = rust_plan::load_root_profile_table(&request.root)?;
            let options = rust_plan::RustPlanOptions {
                root: request.root,
                cargo: request.cargo.to_path_buf(),
                rustc: request.rustc.to_path_buf(),
                host_triple: rust_plan::host_target_triple(),
                targets: request.targets.to_vec(),
                profile: request.profile.to_string(),
                profile_table,
                workspace_members: std::collections::BTreeSet::new(),
                features: request.features.to_vec(),
                all_features: request.all_features,
                no_default_features: request.no_default_features,
                no_cargo_oracle: request.no_cargo_oracle,
                deterministic_release_paths: request.deterministic_release_paths,
                path_remaps,
            };
            let receipt = rust_plan::capture_rust_plan(&options)?;
            Ok(CapturedRustPlan {
                receipt,
                compiler_policy,
                c_compiler_route,
            })
        },
        |captured| mantle_application_contract::rust_operations::RustEvidence::Plan {
            receipt_hash: &captured.receipt.receipt_hash,
            workspace: &captured.receipt.workspace_root,
            packages: captured.receipt.source_closure.sources.len(),
            declared_packages: captured.receipt.package_count,
        },
    )
}

struct RustPlanDispatchContext<'a> {
    ctx: &'a RunContext,
    rustc: &'a Path,
    execution_mode: RustPlanExecutionMode,
    local_rust_cache: RustLocalCacheMode,
    shared_input: RustSharedCacheCliInput<'a>,
    execution_output_root: Option<&'a Path>,
    rust_wait_diagnostics: Option<&'a Path>,
    capture_request: RustPlanCaptureRequest<'a>,
}

fn execute_captured_rust_plan(dispatch: RustPlanDispatchContext<'_>) -> Result<(), RunError> {
    debug_assert!(!dispatch.rustc.as_os_str().is_empty());
    debug_assert!(dispatch.ctx.store_prefix.starts_with('/'));
    let captured = capture_rust_plan_command(dispatch.capture_request)?;
    rust_plan::set_receipt_bound_c_compiler_route_override(captured.c_compiler_route)?;
    let local_cache = prepare_rust_plan_local_cache(
        dispatch.ctx,
        dispatch.rustc,
        dispatch.local_rust_cache,
        dispatch.execution_mode,
        dispatch.shared_input,
    )?;
    let wait_diagnostics =
        native_wait_runtime(dispatch.rust_wait_diagnostics, dispatch.rustc, &captured.compiler_policy)?;
    rust_plan_execution::execute_rust_plan_receipt(RustPlanExecutionRequest {
        receipt: captured.receipt,
        rustc: dispatch.rustc,
        compiler_policy: captured.compiler_policy,
        output_root: dispatch.execution_output_root,
        mode: dispatch.execution_mode,
        local_cache,
        wait_diagnostics,
        json: dispatch.ctx.json,
    })
}

fn validate_rust_plan_cache_support(
    ctx: &RunContext,
    local_mode: RustLocalCacheMode,
    shared_mode: RustSharedCacheMode,
    execution_mode: RustPlanExecutionMode,
) -> Result<(), RunError> {
    validate_rust_local_cache_mode(local_mode, execution_mode)?;
    if !ctx.store_backend.profile().rust_unit_cache
        && (local_mode != RustLocalCacheMode::Off || shared_mode != RustSharedCacheMode::Off)
    {
        return Err(RunError::Build(format!("{}-rust-cache-unsupported", ctx.store_backend.as_str())));
    }
    Ok(())
}

fn build_rust_plan_dispatch_context<'a>(
    ctx: &'a RunContext,
    command: &'a Command,
    root: PathBuf,
    execution_mode: RustPlanExecutionMode,
) -> Result<RustPlanDispatchContext<'a>, RunError> {
    debug_assert!(ctx.store_prefix.starts_with('/'));
    debug_assert!(!ctx.resolved_state_dir.as_os_str().is_empty());
    let Command::RustPlan {
        cargo,
        rustc,
        compiler_policy_mode,
        compiler_policy_provider_manifest,
        compiler_policy_provider_manifest_digest,
        targets,
        profile,
        features,
        all_features,
        no_default_features,
        no_cargo_oracle,
        source_built_c_compiler_route_json,
        deterministic_release_paths,
        execution_output_root,
        rust_wait_diagnostics,
        local_rust_cache,
        shared_rust_cache,
        shared_rust_cache_sources,
        shared_rust_cache_publish_target,
        shared_rust_cache_trusted_keys,
        shared_rust_cache_producer_policies,
        shared_rust_cache_signing_key,
        shared_rust_cache_offline,
        ..
    } = command
    else {
        return Err(RunError::Internal("run_rust_plan_command called with non-RustPlan command".to_string()));
    };
    validate_rust_plan_cache_support(ctx, *local_rust_cache, *shared_rust_cache, execution_mode)?;
    Ok(RustPlanDispatchContext {
        ctx,
        rustc,
        execution_mode,
        local_rust_cache: *local_rust_cache,
        shared_input: RustSharedCacheCliInput {
            mode: *shared_rust_cache,
            sources: shared_rust_cache_sources,
            publish_target: shared_rust_cache_publish_target.as_deref(),
            trusted_keys: shared_rust_cache_trusted_keys,
            producer_policies: shared_rust_cache_producer_policies,
            signing_key: shared_rust_cache_signing_key.as_deref(),
            offline: *shared_rust_cache_offline,
        },
        execution_output_root: execution_output_root.as_deref(),
        rust_wait_diagnostics: rust_wait_diagnostics.as_deref(),
        capture_request: RustPlanCaptureRequest {
            root,
            cargo,
            rustc,
            compiler_policy_mode,
            compiler_policy_provider_manifest: compiler_policy_provider_manifest.as_deref(),
            compiler_policy_provider_manifest_digest: compiler_policy_provider_manifest_digest.as_deref(),
            targets,
            profile,
            features,
            all_features: *all_features,
            no_default_features: *no_default_features,
            no_cargo_oracle: *no_cargo_oracle,
            c_compiler_route_json: source_built_c_compiler_route_json.as_deref(),
            deterministic_release_paths: *deterministic_release_paths,
            execution_output_root: execution_output_root.as_deref(),
        },
    })
}

fn run_rust_plan_command(ctx: &RunContext, command: &Command) -> Result<(), RunError> {
    debug_assert!(ctx.store_prefix.starts_with('/'));
    debug_assert!(!ctx.resolved_state_dir.as_os_str().is_empty());
    let Command::RustPlan {
        root,
        execute_first_supported_unit,
        execute_first_dependency_chain,
        execute_target_topology,
        execute_host_artifact_topology,
        execute_topology,
        execute_dev_dependency_test_topology,
        execute_workspace_dependency_topology,
        execute_patch_source_topology,
        ..
    } = command
    else {
        return Err(RunError::Internal("run_rust_plan_command called with non-RustPlan command".to_string()));
    };
    let execution_mode = select_rust_plan_execution_mode(RustPlanExecutionSelection {
        first_supported: *execute_first_supported_unit,
        first_dependency_chain: *execute_first_dependency_chain,
        target_topology: *execute_target_topology,
        host_artifact_topology: *execute_host_artifact_topology,
        topology: *execute_topology,
        dev_dependency_test_topology: *execute_dev_dependency_test_topology,
        workspace_dependency_topology: *execute_workspace_dependency_topology,
        patch_source_topology: *execute_patch_source_topology,
    });
    let root = match root {
        Some(root) => root.clone(),
        None => rust_plan_execution::current_workspace_directory()?,
    };
    let dispatch = build_rust_plan_dispatch_context(ctx, command, root, execution_mode)?;
    execute_captured_rust_plan(dispatch)
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum RustPlanExecutionMode {
    FirstSupported,
    FirstDependencyChain,
    TargetTopology,
    HostArtifactTopology,
    Topology,
    DevDependencyTestTopology,
    WorkspaceDependencyTopology,
    PatchSourceTopology,
    PrintOnly,
}

#[derive(Debug, Clone, Copy)]
struct RustPlanExecutionSelection {
    first_supported: bool,
    first_dependency_chain: bool,
    target_topology: bool,
    host_artifact_topology: bool,
    topology: bool,
    dev_dependency_test_topology: bool,
    workspace_dependency_topology: bool,
    patch_source_topology: bool,
}

fn select_rust_plan_execution_mode(selection: RustPlanExecutionSelection) -> RustPlanExecutionMode {
    match selection {
        selected if selected.first_supported => RustPlanExecutionMode::FirstSupported,
        selected if selected.first_dependency_chain => RustPlanExecutionMode::FirstDependencyChain,
        selected if selected.target_topology => RustPlanExecutionMode::TargetTopology,
        selected if selected.host_artifact_topology => RustPlanExecutionMode::HostArtifactTopology,
        selected if selected.topology => RustPlanExecutionMode::Topology,
        selected if selected.dev_dependency_test_topology => RustPlanExecutionMode::DevDependencyTestTopology,
        selected if selected.workspace_dependency_topology => RustPlanExecutionMode::WorkspaceDependencyTopology,
        selected if selected.patch_source_topology => RustPlanExecutionMode::PatchSourceTopology,
        _ => RustPlanExecutionMode::PrintOnly,
    }
}

/// Validate the local Rust cache and execution-mode pairing through the application policy.
fn validate_rust_local_cache_mode(
    mode: RustLocalCacheMode,
    execution_mode: RustPlanExecutionMode,
) -> Result<(), RunError> {
    let is_cache_enabled = !matches!(mode, RustLocalCacheMode::Off);
    let is_execution_enabled = !matches!(execution_mode, RustPlanExecutionMode::PrintOnly);
    let request = mantle_application_contract::RustLocalCacheRequest {
        is_cache_enabled,
        is_execution_enabled,
    };
    mantle_application_contract::validate_rust_local_cache_input(&request)
        .map_err(|blocker| RunError::Internal(blocker.as_message().to_string()))
}

const SHARED_RUST_HTTP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
const SHARED_RUST_PRODUCER_ID: &str = "mantle-rust-plan";

struct RustSharedCacheCliInput<'a> {
    mode: RustSharedCacheMode,
    sources: &'a [String],
    publish_target: Option<&'a str>,
    trusted_keys: &'a [String],
    producer_policies: &'a [String],
    signing_key: Option<&'a Path>,
    offline: bool,
}

fn prepare_rust_plan_local_cache(
    ctx: &RunContext,
    rustc: &Path,
    mode: RustLocalCacheMode,
    execution_mode: RustPlanExecutionMode,
    shared_input: RustSharedCacheCliInput<'_>,
) -> Result<Option<rust_plan::RustUnitLocalCacheSelection>, RunError> {
    validate_rust_local_cache_mode(mode, execution_mode)?;
    validate_rust_shared_cache_cli_input(&shared_input, mode, execution_mode)?;
    let (reads_enabled, writes_enabled, policy_id) = match mode {
        RustLocalCacheMode::Off => return Ok(None),
        RustLocalCacheMode::Read => (true, false, "mantle-rust-local-cache-read-v1"),
        RustLocalCacheMode::ReadWrite => (true, true, "mantle-rust-local-cache-read-write-v1"),
    };
    let max_candidates = u32::try_from(crunch_rust_cache_core::MAX_RESULT_CANDIDATES)
        .map_err(|_| RunError::Internal("local cache candidate limit exceeds u32".to_string()))?;
    let policy = crunch_rust_cache_core::LocalCachePolicy {
        schema: crunch_rust_cache_core::LOCAL_CACHE_POLICY_SCHEMA.to_string(),
        policy_id: policy_id.to_string(),
        reads_enabled,
        writes_enabled,
        execute_after_rejection: true,
        max_candidates,
        max_tree_entries: crunch_rust_cache_core::MAX_TREE_ENTRIES,
        max_tree_depth: crunch_rust_cache_core::MAX_TREE_DEPTH,
        max_tree_bytes: crunch_rust_cache_core::MAX_TREE_BYTES,
    };
    let mut selection = rust_plan_execution::through_rust_port(
        mantle_application_contract::rust_operations::RustOperation::OpenLocalCache,
        || {
            let cache = crunch_rust_cache::RustCache::open(crunch_store::StoreConfig {
                backend: ctx.store_backend,
                state_dir: ctx.resolved_state_dir.clone(),
                output_dir: ctx.store.clone(),
                remote_cache_urls: Vec::new(),
                fallback_mode: crunch_store::StoreFallbackMode::Strict,
                store_dir: ctx.store_prefix.clone(),
                base_state_dirs: Vec::new(),
                source_admission: None,
            })
            .map_err(|error| RunError::Internal(format!("opening local Rust unit cache: {error}")))?;
            rust_plan::rust_unit_local_cache_selection(Arc::new(cache), policy, rustc)
        },
        rust_plan::RustUnitLocalCacheSelection::application_evidence,
    )?;
    selection.shared = prepare_rust_plan_shared_cache(shared_input, mode, execution_mode)?;
    assert_eq!(selection.policy.reads_enabled, reads_enabled);
    assert_eq!(selection.policy.writes_enabled, writes_enabled);
    Ok(Some(selection))
}

/// Map the CLI shared-cache mode onto the application contract mode.
fn shared_cache_mode(mode: RustSharedCacheMode) -> mantle_application_contract::SharedCacheMode {
    match mode {
        RustSharedCacheMode::Off => mantle_application_contract::SharedCacheMode::Off,
        RustSharedCacheMode::Read => mantle_application_contract::SharedCacheMode::Read,
        RustSharedCacheMode::ReadWrite => mantle_application_contract::SharedCacheMode::ReadWrite,
    }
}

/// Validate the shared Rust cache input through the application policy.
fn validate_rust_shared_cache_cli_input(
    input: &RustSharedCacheCliInput<'_>,
    local_mode: RustLocalCacheMode,
    execution_mode: RustPlanExecutionMode,
) -> Result<(), RunError> {
    let request = mantle_application_contract::RustSharedCacheRequest {
        mode: shared_cache_mode(input.mode),
        is_execution_enabled: !matches!(execution_mode, RustPlanExecutionMode::PrintOnly),
        is_local_cache_enabled: !matches!(local_mode, RustLocalCacheMode::Off),
        is_local_cache_read_write: matches!(local_mode, RustLocalCacheMode::ReadWrite),
        has_sources: !input.sources.is_empty(),
        has_trusted_keys: !input.trusted_keys.is_empty(),
        has_producer_policies: !input.producer_policies.is_empty(),
        has_publish_target: input.publish_target.is_some(),
        has_signing_key: input.signing_key.is_some(),
        is_offline: input.offline,
    };
    mantle_application_contract::validate_rust_shared_cache_input(&request)
        .map_err(|blocker| RunError::Internal(blocker.as_message().to_string()))
}

struct SharedRustCachePolicyInput {
    policy_id: String,
    is_publish_enabled: bool,
    is_offline: bool,
}

fn build_shared_rust_cache_policy(
    input: SharedRustCachePolicyInput,
) -> Result<crunch_rust_cache::shared::SharedRustCachePolicy, RunError> {
    let SharedRustCachePolicyInput {
        policy_id,
        is_publish_enabled,
        is_offline,
    } = input;
    debug_assert!(!policy_id.is_empty());
    let max_sources = u32::try_from(crunch_rust_cache::shared::MAX_SHARED_SOURCES)
        .map_err(|_| RunError::Internal("shared cache max sources exceeds u32".to_string()))?;
    let max_candidates = u32::try_from(crunch_rust_cache::shared::MAX_SHARED_CANDIDATES)
        .map_err(|_| RunError::Internal("shared cache max candidates exceeds u32".to_string()))?;
    let policy = crunch_rust_cache::shared::SharedRustCachePolicy {
        schema: crunch_rust_cache::shared::SHARED_CACHE_POLICY_SCHEMA.to_string(),
        policy_id,
        reads_enabled: true,
        publishes_enabled: is_publish_enabled,
        offline: is_offline,
        execute_after_rejection: true,
        block_on_conflict: true,
        max_sources,
        max_candidates,
        max_metadata_bytes: crunch_rust_cache::shared::MAX_SHARED_METADATA_BYTES,
        max_transfer_bytes: crunch_rust_cache::shared::MAX_SHARED_TRANSFER_BYTES,
        max_redirects: 0,
        max_retries: 0,
    };
    crunch_rust_cache::shared::validate_shared_cache_policy(&policy)
        .map_err(|error| RunError::Internal(error.to_string()))?;
    debug_assert!(policy.reads_enabled);
    Ok(policy)
}

fn prepare_rust_plan_shared_cache(
    input: RustSharedCacheCliInput<'_>,
    local_mode: RustLocalCacheMode,
    execution_mode: RustPlanExecutionMode,
) -> Result<Option<rust_plan::RustUnitSharedCacheSelection>, RunError> {
    validate_rust_shared_cache_cli_input(&input, local_mode, execution_mode)?;
    let (policy_id, is_publish_enabled) = match input.mode {
        RustSharedCacheMode::Off => return Ok(None),
        RustSharedCacheMode::Read => ("mantle-shared-rust-read-v1".to_string(), false),
        RustSharedCacheMode::ReadWrite => ("mantle-shared-rust-read-write-v1".to_string(), true),
    };
    let sources = input.sources.iter().map(|source| open_rust_result_source(source)).collect::<Result<Vec<_>, _>>()?;
    let publication_source = input.publish_target.map(open_rust_result_source).transpose()?;
    let trusted_keys = trusted_keys::parse_shared_rust_result_keys(input.trusted_keys)?;
    let mut producer_policies = input.producer_policies.to_vec();
    producer_policies.sort();
    producer_policies.dedup();
    let trust_policy_id = trusted_keys::shared_rust_trust_policy_id(&producer_policies, &trusted_keys)?;
    let trust_policy = crunch_rust_cache_core::shared::RustResultTrustPolicy {
        schema: crunch_rust_cache_core::shared::SHARED_RUST_TRUST_POLICY_SCHEMA.to_string(),
        policy_id: trust_policy_id,
        accepted_producer_policy_ids: producer_policies.clone(),
        trusted_keys,
    };
    crunch_rust_cache_core::shared::validate_trust_policy(&trust_policy)
        .map_err(|error| RunError::Internal(String::from(error.code())))?;
    let signing = input
        .signing_key
        .map(|path| {
            rust_plan_execution::through_rust_port(
                mantle_application_contract::rust_operations::RustOperation::ReadSigningKey,
                || shared_rust_signing_key::load_shared_rust_signing_key(path),
                |(signer, _)| mantle_application_contract::rust_operations::RustEvidence::SigningKey { signer },
            )
        })
        .transpose()?;
    let (signer_name, signing_key) = match signing {
        Some((name, key)) => (name, Some(Arc::new(key))),
        None => ("shared-rust-read-only".to_string(), None),
    };
    let policy = build_shared_rust_cache_policy(SharedRustCachePolicyInput {
        policy_id,
        is_publish_enabled,
        is_offline: input.offline,
    })?;
    let selection = rust_plan::RustUnitSharedCacheSelection {
        policy,
        trust_policy,
        sources,
        publication_source,
        producer: crunch_rust_cache_core::shared::RustResultProducerIdentity {
            producer_id: SHARED_RUST_PRODUCER_ID.to_string(),
            producer_policy_id: producer_policies[0].clone(),
        },
        signer_name,
        signing_key,
    };
    assert!(!selection.sources.is_empty());
    assert!(!selection.trust_policy.trusted_keys.is_empty());
    Ok(Some(selection))
}

fn open_rust_result_source(source: &str) -> Result<Arc<dyn crunch_rust_cache::shared::RustResultSource>, RunError> {
    if source.starts_with("http://") || source.starts_with("https://") {
        let http = crunch_rust_cache::shared::HttpRustResultSource::new(source, SHARED_RUST_HTTP_TIMEOUT)
            .map_err(|error| RunError::Internal(format!("opening shared Rust HTTP source: {error}")))?;
        return Ok(Arc::new(http));
    }
    rust_plan_execution::through_rust_port(
        mantle_application_contract::rust_operations::RustOperation::OpenSharedSource,
        || {
            let directory = crunch_rust_cache::shared::DirectoryRustResultSource::open(PathBuf::from(source), false)
                .map_err(|error| RunError::Internal(format!("opening shared Rust directory source: {error}")))?;
            Ok(Arc::new(directory) as Arc<dyn crunch_rust_cache::shared::RustResultSource>)
        },
        |directory| mantle_application_contract::rust_operations::RustEvidence::SharedSource {
            directory: directory.source_id(),
            exists: Path::new(source).is_dir(),
        },
    )
}

pub(crate) struct RustPlanExecutionRequest<'a> {
    pub(crate) receipt: rust_plan::RustPlanReceipt,
    pub(crate) rustc: &'a Path,
    pub(crate) compiler_policy: rust_plan::RustCompilerPolicySelection,
    pub(crate) output_root: Option<&'a Path>,
    pub(crate) mode: RustPlanExecutionMode,
    pub(crate) local_cache: Option<rust_plan::RustUnitLocalCacheSelection>,
    pub(crate) wait_diagnostics: Option<std::sync::Arc<std::sync::Mutex<rust_plan::NativeWaitRuntime>>>,
    pub(crate) json: bool,
}

fn run_shell_from_command(ctx: &RunContext, command: &Command) -> Result<(), RunError> {
    match command {
        Command::Shell {
            name,
            packages,
            import_paths,
            jobs,
            no_substitute: _,
            signing_key,
            trust_unsigned,
            command: cmd_argv,
            run_script,
            with_paths,
            no_hook,
            strict_hooks,
            ignore_environment,
            keep_env,
            print_env,
            direnv_hook,
            direnv_install,
            profile,
            from_flake_lock,
            from_nix_dev_env,
            from_foreign_drv,
            from_devenv,
            auto,
            write_flake_lock,
            emit_crunch_ncl,
        } => shell_cmd::cmd_shell(shell_cmd::ShellCommandRequest {
            name: name.as_deref(),
            packages,
            import_paths,
            jobs: *jobs,
            signing_key: signing_key.as_deref(),
            is_unsigned_trusted: *trust_unsigned,
            command_argv: cmd_argv,
            run_script: run_script.as_deref(),
            with_paths,
            hook_execution: shell_cmd::HookExecutionMode::from(*no_hook),
            strict_hooks: shell_cmd::StrictHookMode::from(*strict_hooks),
            ignore_environment: *ignore_environment,
            keep_env,
            print_env: print_env.as_deref(),
            direnv_hook: *direnv_hook,
            direnv_install: direnv_install.as_ref().map(|opt| opt.as_deref()),
            profile: profile.as_deref(),
            from_flake_lock: from_flake_lock.as_deref(),
            from_nix_dev_env: from_nix_dev_env.as_deref(),
            from_foreign_drv: from_foreign_drv.as_deref(),
            from_devenv: from_devenv.as_deref(),
            auto_discover: *auto,
            write_flake_lock: write_flake_lock.as_deref(),
            emit_crunch_ncl: *emit_crunch_ncl,
            output_dir: &ctx.store,
            state_dir: &ctx.resolved_state_dir,
            store_prefix: &ctx.store_prefix,
            backend: ctx.store_backend,
            is_verbose: ctx.verbose,
            source_admission: ctx.store_source_admission().as_ref(),
        }),
        _ => Err(RunError::Internal("shell helper requires a shell command".to_string())),
    }
}

fn run_develop_from_command(ctx: &RunContext, command: &Command) -> Result<(), RunError> {
    match command {
        Command::Develop {
            name,
            packages,
            import_paths,
            jobs,
            no_substitute: _,
            signing_key,
            trust_unsigned,
            command: cmd_argv,
            run_script,
            with_paths,
            no_hook,
            strict_hooks,
            ignore_environment,
            keep_env,
            print_env,
            direnv_hook,
            direnv_install,
            profile,
            from_flake_lock,
            from_nix_dev_env,
            from_foreign_drv,
            from_devenv,
            auto,
            write_flake_lock,
            emit_crunch_ncl,
        } => shell_cmd::cmd_shell(shell_cmd::ShellCommandRequest {
            name: name.as_deref(),
            packages,
            import_paths,
            jobs: *jobs,
            signing_key: signing_key.as_deref(),
            is_unsigned_trusted: *trust_unsigned,
            command_argv: cmd_argv,
            run_script: run_script.as_deref(),
            with_paths,
            hook_execution: shell_cmd::HookExecutionMode::from(*no_hook),
            strict_hooks: shell_cmd::StrictHookMode::from(*strict_hooks),
            ignore_environment: *ignore_environment,
            keep_env,
            print_env: print_env.as_deref(),
            direnv_hook: *direnv_hook,
            direnv_install: direnv_install.as_ref().map(|opt| opt.as_deref()),
            profile: profile.as_deref(),
            from_flake_lock: from_flake_lock.as_deref(),
            from_nix_dev_env: from_nix_dev_env.as_deref(),
            from_foreign_drv: from_foreign_drv.as_deref(),
            from_devenv: from_devenv.as_deref(),
            auto_discover: *auto,
            write_flake_lock: write_flake_lock.as_deref(),
            emit_crunch_ncl: *emit_crunch_ncl,
            output_dir: &ctx.store,
            state_dir: &ctx.resolved_state_dir,
            store_prefix: &ctx.store_prefix,
            backend: ctx.store_backend,
            is_verbose: ctx.verbose,
            source_admission: ctx.store_source_admission().as_ref(),
        }),
        _ => Err(RunError::Internal("develop helper requires a develop command".to_string())),
    }
}

fn try_fast_direnv_export_main() -> Option<ExitCode> {
    let raw_args: Vec<String> =
        std::env::args_os().skip(1).map(|arg| arg.into_string().ok()).collect::<Option<Vec<_>>>()?;

    let mut idx = 0usize;
    let mut nix_compat = false;
    if raw_args.get(idx).map(String::as_str) == Some("--nix-compat") {
        nix_compat = true;
        idx += 1;
    }
    if raw_args.get(idx).map(String::as_str) != Some("direnv")
        || raw_args.get(idx + 1).map(String::as_str) != Some("export")
    {
        return None;
    }
    idx += 2;

    let mut format = String::from("sh");
    let mut selector: Option<String> = None;
    let mut from_flake_lock: Option<PathBuf> = None;
    let mut from_devenv: Option<PathBuf> = None;
    let mut extra_args: Vec<String> = Vec::new();

    while idx < raw_args.len() {
        let tok = raw_args[idx].as_str();
        if tok == "-h" || tok == "--help" || tok == "--no-cache" {
            return None;
        }
        if !extra_args.is_empty() {
            extra_args.push(raw_args[idx].clone());
            idx += 1;
            continue;
        }
        if tok == "--format" {
            format = raw_args.get(idx + 1)?.clone();
            idx += 2;
        } else if let Some(val) = tok.strip_prefix("--format=") {
            format = val.to_string();
            idx += 1;
        } else if tok == "--selector" {
            selector = Some(raw_args.get(idx + 1)?.clone());
            idx += 2;
        } else if let Some(val) = tok.strip_prefix("--selector=") {
            selector = Some(val.to_string());
            idx += 1;
        } else if tok == "--from-flake-lock" {
            from_flake_lock = Some(PathBuf::from(raw_args.get(idx + 1)?));
            idx += 2;
        } else if let Some(val) = tok.strip_prefix("--from-flake-lock=") {
            from_flake_lock = Some(PathBuf::from(val));
            idx += 1;
        } else if tok == "--from-devenv" {
            from_devenv = Some(PathBuf::from(raw_args.get(idx + 1)?));
            idx += 2;
        } else if let Some(val) = tok.strip_prefix("--from-devenv=") {
            from_devenv = Some(PathBuf::from(val));
            idx += 1;
        } else if tok == "--nix-compat" {
            nix_compat = true;
            idx += 1;
        } else if tok == "--verbose"
            || tok == "-v"
            || tok == "--json"
            || tok == "--store"
            || tok == "--store-prefix"
            || tok == "--state-dir"
        {
            return None;
        } else {
            extra_args.push(raw_args[idx].clone());
            idx += 1;
        }
    }

    let fmt: direnv_fast::DirenvShellFormat = format.parse().ok()?;
    let cfg = direnv_fast::DirenvFastCacheConfig::from_env();
    if cfg.no_cache {
        return None;
    }
    let cwd = std::env::current_dir().ok()?;
    let effective_selector = selector.clone().or_else(|| extra_args.first().filter(|s| !s.starts_with('-')).cloned());

    let mut cache_extra_args = extra_args;
    if let Some(lock_path) = from_flake_lock {
        cache_extra_args.push(format!("--from-flake-lock={}", lock_path.display()));
    }
    if let Some(devenv_path) = from_devenv {
        cache_extra_args.push(format!("--from-devenv={}", devenv_path.display()));
    }
    if nix_compat {
        cache_extra_args.push("--nix-compat".to_string());
    }

    let hit =
        direnv_fast::try_direnv_cache_hit(&cwd, fmt, effective_selector.as_deref(), &cache_extra_args, &cfg).ok()??;
    print!("{}", hit.output);
    Some(ExitCode::from(0))
}

fn run_direnv_command(args: &Args, command: &DirenvCommand) -> Result<(), RunError> {
    match command {
        DirenvCommand::Hook { shell } => {
            let fmt: direnv_fast::DirenvShellFormat = shell.parse()?;
            let hook = direnv_fast::render_native_shell_hook(fmt)?;
            print!("{hook}");
            Ok(())
        }
        DirenvCommand::Export {
            format,
            selector,
            from_flake_lock,
            from_devenv,
            no_cache,
            extra_args,
        } => {
            let fmt: direnv_fast::DirenvShellFormat = format.parse()?;
            let cwd = current_dir_or_error()?;
            let mut cfg = direnv_fast::DirenvFastCacheConfig::from_env();
            if *no_cache {
                cfg.no_cache = true;
            }
            let effective_selector = selector
                .as_deref()
                .or_else(|| extra_args.first().map(String::as_str).filter(|s| !s.starts_with('-')));

            let mut cache_extra_args = extra_args.clone();
            if let Some(lock_path) = from_flake_lock {
                cache_extra_args.push(format!("--from-flake-lock={}", lock_path.display()));
            }
            if let Some(devenv_path) = from_devenv {
                cache_extra_args.push(format!("--from-devenv={}", devenv_path.display()));
            }
            if args.nix_compat {
                cache_extra_args.push("--nix-compat".to_string());
            }

            let result =
                direnv_fast::direnv_export_cached(&cwd, fmt, effective_selector, &cache_extra_args, &cfg, || {
                    let ctx = build_run_context(args)?;
                    let sidecar =
                        shell_cmd::compute_bridged_or_project_sidecar_for_direnv(&shell_cmd::DirenvResolveRequest {
                            project_dir: &cwd,
                            selector: effective_selector,
                            from_flake_lock: from_flake_lock.as_deref(),
                            from_devenv: from_devenv.as_deref(),
                            output_dir: &ctx.store,
                            state_dir: &ctx.resolved_state_dir,
                            store_prefix: &ctx.store_prefix,
                            backend: ctx.store_backend,
                            is_verbose: ctx.verbose,
                            source_admission: ctx.store_source_admission().as_ref(),
                        })?;
                    let host_env = shell_cmd::snapshot_host_env_fast();
                    direnv_fast::render_sidecar_for_shell(&sidecar, &host_env, fmt)
                })?;
            print!("{}", result.output);
            Ok(())
        }
    }
}

fn exit_if_nonzero(code: i32) -> Result<(), RunError> {
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

fn run_nixpkgs_index_command(ctx: &RunContext, command: &NixpkgsIndexCommand) -> Result<(), RunError> {
    match command {
        NixpkgsIndexCommand::Sync {
            system,
            catalogs,
            output,
            offline,
            attrs,
        } => {
            let effective_system = system.clone().unwrap_or_else(shell_cmd::current_host_system);
            let effective_store_prefix = if ctx.store_prefix == "/mantle/store" && Path::new("/nix/store").is_dir() {
                "/nix/store"
            } else {
                ctx.store_prefix.as_str()
            };
            let mut opts = nixpkgs_adhoc::default_adhoc_resolve_options(effective_store_prefix, &effective_system);
            if *offline {
                opts.offline = true;
            }
            if let Some(out_path) = output {
                opts.cache_index_path = Some(out_path.clone());
            }
            let report = nixpkgs_adhoc::sync_nixpkgs_index(&effective_system, attrs, catalogs, &opts)?;
            if ctx.json {
                let json = serde_json::to_string_pretty(&report)
                    .map_err(|err| RunError::Internal(format!("serializing nixpkgs index sync report: {err}")))?;
                println!("{json}");
            } else {
                println!(
                    "synced nixpkgs index {} (system={}, seeded_from_catalogs={}, resolved_from_hydra={}, total_entries={})",
                    report.index_path.display(),
                    report.system,
                    report.seeded_from_catalogs,
                    report.resolved_from_hydra,
                    report.total_entries,
                );
                for (attr, err) in &report.failed_attrs {
                    eprintln!("warning: failed to resolve nixpkgs attr '{attr}': {err}");
                }
            }
            Ok(())
        }
    }
}

fn run_nix_index_command(ctx: &RunContext, command: &NixIndexCommand) -> Result<(), RunError> {
    match command {
        NixIndexCommand::Locate { system, index, binary } => {
            let effective_system = system.clone().unwrap_or_else(shell_cmd::current_host_system);
            let matches = nix_index_db::lookup_binary_in_nix_index(binary, &effective_system, index.as_deref())?;
            if ctx.json {
                let json = serde_json::to_string_pretty(&matches)
                    .map_err(|err| RunError::Internal(format!("serializing nix-index locate matches: {err}")))?;
                println!("{json}");
            } else {
                print!("{}", nix_index_db::render_locate_output(&matches));
            }
            Ok(())
        }
        NixIndexCommand::Build {
            store_dir,
            catalog,
            output,
            system,
        } => {
            let effective_system = system.clone().unwrap_or_else(shell_cmd::current_host_system);
            let out_path = output
                .clone()
                .or_else(|| nix_index_db::default_nix_index_path(&effective_system))
                .ok_or_else(|| {
                    RunError::Internal(
                        "cannot determine default nix-index output path: set HOME/XDG_CACHE_HOME or pass --output"
                            .to_string(),
                    )
                })?;
            let store_dirs = if store_dir.is_empty() {
                vec![PathBuf::from("/nix/store"), nixpkgs_adhoc::default_user_store_dir()]
            } else {
                store_dir.clone()
            };
            let count = nix_index_db::build_local_nix_index(&store_dirs, catalog, &out_path)?;
            if ctx.json {
                let payload = serde_json::json!({
                    "output": out_path,
                    "system": effective_system,
                    "entries": count,
                });
                let json = serde_json::to_string_pretty(&payload)
                    .map_err(|err| RunError::Internal(format!("serializing nix-index build report: {err}")))?;
                println!("{json}");
            } else {
                println!("built nix-index {} ({count} entries)", out_path.display());
            }
            Ok(())
        }
        NixIndexCommand::Sync { url, output, system } => {
            let effective_system = system.clone().unwrap_or_else(shell_cmd::current_host_system);
            let out_path = output
                .clone()
                .or_else(|| nix_index_db::default_nix_index_path(&effective_system))
                .ok_or_else(|| {
                    RunError::Internal(
                        "cannot determine default nix-index output path: set HOME/XDG_CACHE_HOME or pass --output"
                            .to_string(),
                    )
                })?;
            let installed = nix_index_db::sync_upstream_nix_index_db(&effective_system, url.as_deref(), &out_path)?;
            if ctx.json {
                let payload = serde_json::json!({
                    "output": installed,
                    "system": effective_system,
                    "url": url.clone().unwrap_or_else(|| nix_index_db::default_upstream_nix_index_url(&effective_system)),
                });
                let json = serde_json::to_string_pretty(&payload)
                    .map_err(|err| RunError::Internal(format!("serializing nix-index sync report: {err}")))?;
                println!("{json}");
            } else {
                println!("synced nix-index database to {}", installed.display());
            }
            Ok(())
        }
        NixIndexCommand::Hook { shell } => {
            let rendered = nix_index_db::render_command_not_found_hook(shell)?;
            print!("{rendered}");
            Ok(())
        }
    }
}

fn run_migrate_flake_command(
    ctx: &RunContext,
    output: Option<&Path>,
    name: Option<&str>,
    dual_envrc: bool,
    emit_flake_shim: bool,
    force: bool,
) -> Result<(), RunError> {
    let cwd = current_dir_or_error()?;
    let lock = shell_cmd::resolve_project_devshell_lock_for_migration(&cwd, name, ctx.verbose)?;
    let out_path = output.unwrap_or_else(|| Path::new("crunch.ncl"));
    let written = mantle_ux::migrate_devshell_to_crunch_ncl(&cwd, &lock, out_path, force)?;
    let envrc_written = if dual_envrc {
        Some(crate::nix_onramp_cmd::write_dual_stack_envrc(&cwd, force)?)
    } else {
        None
    };
    let flake_shim_written = if emit_flake_shim {
        let rel = out_path.to_string_lossy();
        Some(crate::nix_onramp_cmd::write_flake_mantle_compat_shim(&cwd, &rel, force)?)
    } else {
        None
    };
    if ctx.json {
        let payload = serde_json::json!({
            "output": written,
            "devshell": lock.name,
            "system": lock.system,
            "store_paths": lock.store_paths.len(),
            "env_vars": lock.sidecar.env.len(),
            "path_entries": lock.sidecar.path_entries.len(),
            "dual_envrc": envrc_written,
            "flake_shim": flake_shim_written,
        });
        let json = serde_json::to_string_pretty(&payload)
            .map_err(|err| RunError::Internal(format!("serializing migrate-flake report: {err}")))?;
        println!("{json}");
    } else {
        println!(
            "migrated devShell '{}' ({} store path(s), {} env var(s)) to {}",
            lock.name,
            lock.store_paths.len(),
            lock.sidecar.env.len(),
            written.display(),
        );
        if let Some(path) = envrc_written {
            println!("wrote dual-stack .envrc: {}", path.display());
        }
        if let Some(path) = flake_shim_written {
            println!("wrote bidirectional flake compat shim: {}", path.display());
        }
    }
    Ok(())
}

fn resolve_compat_bin_dir(bin_dir: Option<&Path>) -> Result<PathBuf, RunError> {
    match bin_dir {
        Some(dir) => Ok(dir.to_path_buf()),
        None => {
            let home = std::env::var_os("HOME").ok_or_else(|| {
                RunError::Internal(
                    "cannot determine default compat shim directory: HOME is not set; pass --bin-dir <DIR>".to_string(),
                )
            })?;
            Ok(PathBuf::from(home).join(".local").join("bin"))
        }
    }
}

fn run_compat_command(ctx: &RunContext, command: &CompatCommand) -> Result<(), RunError> {
    match command {
        CompatCommand::Devenv { args } => {
            let cwd = current_dir_or_error()?;
            let system = shell_cmd::current_host_system();
            exit_if_nonzero(compat_shims::cmd_compat_devenv(args, &cwd, &system)?)
        }
        CompatCommand::Nix { args } => dispatch_nix_compat(ctx, "nix", args),
        CompatCommand::NixShell { args } => dispatch_nix_compat(ctx, "nix-shell", args),
        CompatCommand::NixStore { args } => dispatch_nix_compat(ctx, "nix-store", args),
        CompatCommand::NixPrefetchUrl { args } => dispatch_nix_compat(ctx, "nix-prefetch-url", args),
        CompatCommand::Install { bin_dir, mode, force } => {
            let target_dir = resolve_compat_bin_dir(bin_dir.as_deref())?;
            let compat_mode = mantlepkgs_core::CompatMode::parse(mode)
                .map_err(|err| RunError::Build(format!("compat install: {:?}", err.diagnostics)))?;
            let mantle_bin = std::env::current_exe()
                .map_err(|err| RunError::Internal(format!("resolving current mantle executable: {err}")))?;
            let installed =
                crate::nix_onramp_cmd::install_compat_shims_with_mode(&target_dir, &mantle_bin, compat_mode, *force)?;
            for shim_path in &installed {
                println!("installed compat shim ({}): {}", compat_mode.as_str(), shim_path.display());
            }
            Ok(())
        }
        CompatCommand::Uninstall { bin_dir } => {
            let target_dir = resolve_compat_bin_dir(bin_dir.as_deref())?;
            let removed = crate::nix_onramp_cmd::uninstall_compat_shims(&target_dir)?;
            if removed.is_empty() {
                println!("no Mantle-managed compat shims found in {}", target_dir.display());
            } else {
                for shim_path in &removed {
                    println!("removed compat shim: {}", shim_path.display());
                }
            }
            Ok(())
        }
    }
}

fn normalize_nix_compat_flake_ref(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || trimmed == "." {
        return None;
    }
    if let Some((_, frag)) = trimmed.split_once('#') {
        let leaf = frag.rsplit('.').next().unwrap_or(frag).trim();
        if leaf.is_empty() { None } else { Some(leaf.to_string()) }
    } else {
        Some(trimmed.to_string())
    }
}

fn dispatch_compat_nix_eval(args: &[OsString]) -> Result<(), RunError> {
    let cwd = current_dir_or_error()?;
    let mut expr: Option<String> = None;
    let mut raw = false;
    let mut json = false;
    let mut has_file = false;
    let mut installables: Vec<String> = Vec::new();

    let mut idx = 0usize;
    while idx < args.len() {
        let arg = args[idx].to_string_lossy();
        match arg.as_ref() {
            "--expr" => {
                if let Some(val) = args.get(idx + 1) {
                    expr = Some(val.to_string_lossy().into_owned());
                }
                idx += 2;
            }
            "--file" | "-f" => {
                has_file = true;
                idx += 2;
            }
            "--raw" => {
                raw = true;
                idx += 1;
            }
            "--json" => {
                json = true;
                idx += 1;
            }
            "--extra-experimental-features" | "--experimental-features" | "--store" | "--apply" => {
                idx += 2;
            }
            "--option" => {
                idx += 3;
            }
            _ if arg.starts_with("--expr=") => {
                expr = arg.strip_prefix("--expr=").map(str::to_string);
                idx += 1;
            }
            _ if arg.starts_with("--file=") => {
                has_file = true;
                idx += 1;
            }
            _ if arg.starts_with('-') => {
                idx += 1;
            }
            _ => {
                installables.push(arg.into_owned());
                idx += 1;
            }
        }
    }

    let iets_available = iets_bridge::resolve_iets_bin().is_some() && std::env::var_os("MANTLE_NO_IETS").is_none();

    if let Some(expr_src) = expr.as_deref()
        && installables.is_empty()
        && !has_file
        && let Ok(rendered) = compat_shims::render_nix_eval_expr(expr_src, raw, json)
    {
        print!("{rendered}");
        return Ok(());
    }

    let str_args: Vec<String> = args.iter().map(|a| a.to_string_lossy().into_owned()).collect();
    if let Ok(cached) = crate::nix_accel_cmd::eval_nix_cached(&cwd, &str_args, None, None) {
        use std::io::Write as _;
        let _ = std::io::stdout().write_all(&cached.stdout);
        let _ = std::io::stderr().write_all(&cached.stderr);
        return exit_if_nonzero(cached.exit_code);
    }

    if iets_available
        && !has_file
        && expr.is_none()
        && installables.len() == 1
        && let Ok(out) = iets_bridge::eval_flake_attr_via_iets(&installables[0], json, raw, &cwd)
    {
        print!("{out}");
        return Ok(());
    }

    if iets_available
        && has_file
        && let Some(iets_bin) = iets_bridge::resolve_iets_bin()
    {
        let status = std::process::Command::new(&iets_bin)
            .arg("eval")
            .args(args)
            .current_dir(&cwd)
            .status()
            .map_err(|err| RunError::Internal(format!("spawning '{}' eval: {err}", iets_bin.display())))?;
        if status.success() {
            return Ok(());
        }
    }

    exit_if_nonzero(compat_shims::cmd_compat_nix_eval(args)?)
}

fn dispatch_compat_store_passthrough(
    ctx: &RunContext,
    effective_store_prefix: &str,
    source_admission: Option<&Arc<dyn crunch_store::StoreSourceAdmission>>,
    subcommand: &str,
    args: &[OsString],
) -> Result<(), RunError> {
    let action = match subcommand {
        "verify" => {
            let mut path: Option<String> = None;
            let mut signing_key: Option<PathBuf> = None;
            let mut trusted_public_keys: Vec<String> = Vec::new();
            let mut trust_unsigned = false;
            let mut idx = 0usize;
            while idx < args.len() {
                let raw = args[idx].to_string_lossy();
                match raw.as_ref() {
                    "--no-trust" | "--no-check-sigs" | "--trust-unsigned" => {
                        trust_unsigned = true;
                        idx += 1;
                    }
                    "--key-file" | "--signing-key" => {
                        if let Some(val) = args.get(idx + 1) {
                            signing_key = Some(PathBuf::from(val));
                        }
                        idx += 2;
                    }
                    "--trusted-public-keys" | "--trusted-public-key" => {
                        if let Some(val) = args.get(idx + 1) {
                            trusted_public_keys.extend(
                                val.to_string_lossy()
                                    .split(|c: char| c.is_ascii_whitespace() || c == ',')
                                    .filter(|s| !s.is_empty())
                                    .map(ToString::to_string),
                            );
                        }
                        idx += 2;
                    }
                    "--store" | "--sigs-needed" => {
                        idx += 2;
                    }
                    _ if raw.starts_with('-') => {
                        idx += 1;
                    }
                    _ => {
                        if path.is_none() {
                            path = Some(raw.into_owned());
                        }
                        idx += 1;
                    }
                }
            }
            StoreAction::Verify {
                path,
                signing_key,
                trusted_public_keys,
                trust_unsigned,
            }
        }
        "sign" => {
            let mut path: Option<String> = None;
            let mut all = false;
            let mut signing_key: Option<PathBuf> = None;
            let mut idx = 0usize;
            while idx < args.len() {
                let raw = args[idx].to_string_lossy();
                match raw.as_ref() {
                    "--all" => {
                        all = true;
                        idx += 1;
                    }
                    "-k" | "--key-file" | "--signing-key" => {
                        if let Some(val) = args.get(idx + 1) {
                            signing_key = Some(PathBuf::from(val));
                        }
                        idx += 2;
                    }
                    "--store" => {
                        idx += 2;
                    }
                    _ if raw.starts_with('-') => {
                        idx += 1;
                    }
                    _ => {
                        if path.is_none() {
                            path = Some(raw.into_owned());
                        }
                        idx += 1;
                    }
                }
            }
            StoreAction::Sign { path, all, signing_key }
        }
        "gc" => {
            let mut execute = false;
            let mut plan_id: Option<String> = None;
            let mut legacy_dry_run = false;
            let mut idx = 0usize;
            while idx < args.len() {
                let raw = args[idx].to_string_lossy();
                match raw.as_ref() {
                    "--execute" => {
                        execute = true;
                        idx += 1;
                    }
                    "--dry-run" => {
                        legacy_dry_run = true;
                        idx += 1;
                    }
                    "--plan-id" => {
                        if let Some(val) = args.get(idx + 1) {
                            plan_id = Some(val.to_string_lossy().into_owned());
                        }
                        idx += 2;
                    }
                    "--store" | "--max" => {
                        idx += 2;
                    }
                    _ => {
                        idx += 1;
                    }
                }
            }
            StoreAction::Gc {
                execute,
                plan_id,
                legacy_dry_run,
            }
        }
        "add-path" => {
            let mut name: Option<String> = None;
            let mut path: Option<PathBuf> = None;
            let mut idx = 0usize;
            while idx < args.len() {
                let raw = args[idx].to_string_lossy();
                match raw.as_ref() {
                    "-n" | "--name" => {
                        if let Some(val) = args.get(idx + 1) {
                            name = Some(val.to_string_lossy().into_owned());
                        }
                        idx += 2;
                    }
                    "--store" | "--mode" | "--hash-algo" => {
                        idx += 2;
                    }
                    _ if raw.starts_with('-') => {
                        idx += 1;
                    }
                    _ => {
                        if path.is_none() {
                            path = Some(PathBuf::from(&args[idx]));
                        }
                        idx += 1;
                    }
                }
            }
            let Some(path) = path else {
                return Err(RunError::Internal("`nix store add-path` requires a PATH argument".to_string()));
            };
            StoreAction::AddPath {
                name,
                export: false,
                assert_static_elf64: false,
                verify_elf_arch: None,
                stamp_provenance: false,
                path,
            }
        }
        other => {
            return Err(RunError::Internal(format!(
                "unsupported `nix store {other}` passthrough subcommand; use `mantle store`"
            )));
        }
    };

    store_cmd::cmd_store(
        action,
        &ctx.store,
        &ctx.resolved_state_dir,
        ctx.store_backend,
        effective_store_prefix,
        &ctx.base_state_dirs,
        source_admission,
        ctx.json,
    )
}

fn is_local_store_url(spec: &str) -> bool {
    let trimmed = spec.trim();
    trimmed.is_empty()
        || trimmed == "auto"
        || trimmed == "local"
        || trimmed == "daemon"
        || trimmed.starts_with("local?")
}

fn dispatch_compat_nix_copy(
    ctx: &RunContext,
    effective_store_prefix: &str,
    source_admission: Option<&Arc<dyn crunch_store::StoreSourceAdmission>>,
    from: Option<String>,
    to: Option<String>,
    no_check_sigs: bool,
    paths: Vec<String>,
) -> Result<(), RunError> {
    let from_is_remote = from.as_deref().is_some_and(|s| !is_local_store_url(s));
    let to_is_remote = to.as_deref().is_some_and(|s| !is_local_store_url(s));

    let action = if to_is_remote && !from_is_remote {
        let target = to.unwrap_or_default();
        StoreAction::Push {
            to: target,
            all: paths.is_empty(),
            trust_unsigned: no_check_sigs,
            compression: "zstd".to_string(),
            bearer_token: None,
            signing_key: None,
            emit_listings: false,
            force: false,
            paths,
        }
    } else if let Some(source) = from.filter(|s| !is_local_store_url(s)) {
        StoreAction::Pull {
            from: vec![source],
            all: paths.is_empty(),
            closure: !paths.is_empty(),
            trust_unsigned: no_check_sigs,
            trusted_public_keys: Vec::new(),
            netrc: None,
            bearer_token: Vec::new(),
            foreign_realization_receipt: None,
            paths,
        }
    } else {
        return Err(RunError::Internal(
            "`nix copy` requires a remote `--from <URL>` (for pull) or `--to <URL>` (for push)".to_string(),
        ));
    };

    store_cmd::cmd_store(
        action,
        &ctx.store,
        &ctx.resolved_state_dir,
        ctx.store_backend,
        effective_store_prefix,
        &ctx.base_state_dirs,
        source_admission,
        ctx.json,
    )
}

fn dispatch_compat_build_drv(
    ctx: &RunContext,
    effective_store_prefix: &str,
    source_admission: Option<&Arc<dyn crunch_store::StoreSourceAdmission>>,
    drv_paths: &[String],
    args: &[OsString],
) -> Result<(), RunError> {
    let mut no_link = false;
    let mut out_link = PathBuf::from("result");
    let mut idx = 0usize;
    while idx < args.len() {
        let raw = args[idx].to_string_lossy();
        match raw.as_ref() {
            "--no-link" => {
                no_link = true;
                idx += 1;
            }
            "-o" | "--out-link" => {
                if let Some(val) = args.get(idx + 1) {
                    out_link = PathBuf::from(val);
                }
                idx += 2;
            }
            _ => {
                idx += 1;
            }
        }
    }

    let mut all_outputs: Vec<String> = Vec::new();
    let mut drv_mappings: Vec<String> = Vec::new();
    for raw_drv in drv_paths {
        let drv_file = Path::new(raw_drv);
        if !drv_file.is_file() {
            return Err(RunError::Internal(format!("derivation file '{raw_drv}' does not exist on disk")));
        }
        let bytes =
            fs::read(drv_file).map_err(|err| RunError::Internal(format!("reading derivation '{raw_drv}': {err}")))?;
        let parsed = nix_compat::derivation::Derivation::from_aterm_bytes(&bytes)
            .map_err(|err| RunError::Eval(format!("parsing ATerm derivation '{raw_drv}': {err:?}")))?;
        for output in parsed.outputs.values() {
            if let Some(path) = &output.path {
                all_outputs.push(path.to_absolute_path());
            }
        }
        let logical_drv = if raw_drv.starts_with(effective_store_prefix) {
            raw_drv.clone()
        } else {
            let fname = drv_file.file_name().and_then(|n| n.to_str()).unwrap_or("target.drv");
            format!("{}/{fname}", effective_store_prefix.trim_end_matches('/'))
        };
        drv_mappings.push(format!("{logical_drv}={}", drv_file.display()));
    }

    // Fast path: if all outputs exist locally or can be substituted cleanly from binary caches.
    if !all_outputs.is_empty() {
        let (substituters, trusted_keys) = devshell_realise::default_substituters_and_trusted_keys();
        let user_store = nixpkgs_adhoc::default_user_store_dir();
        let pull_req = devshell_realise::DeltaPullRequest {
            requested_paths: &all_outputs,
            store_prefix: effective_store_prefix,
            user_store_dir: Some(user_store.as_path()),
            substituters: &substituters,
            trusted_public_keys: &trusted_keys,
            gc_root_dir: None,
            verbose: ctx.verbose,
        };
        let _ = devshell_realise::pull_missing_store_paths_delta(&pull_req);

        let all_materialized = all_outputs.iter().all(|out| {
            let direct = Path::new(out);
            if direct.exists() {
                return true;
            }
            direct.file_name().is_some_and(|name| user_store.join(name).exists())
        });
        if all_materialized {
            for (i, out) in all_outputs.iter().enumerate() {
                println!("{out}");
                if !no_link {
                    let link_path = if i == 0 {
                        out_link.clone()
                    } else {
                        PathBuf::from(format!("{}-{i}", out_link.display()))
                    };
                    let _ = fs::remove_file(&link_path);
                    let physical_target = if Path::new(out).exists() {
                        PathBuf::from(out)
                    } else if let Some(name) = Path::new(out).file_name() {
                        user_store.join(name)
                    } else {
                        PathBuf::from(out)
                    };
                    let _ = std::os::unix::fs::symlink(&physical_target, &link_path);
                }
            }
            return Ok(());
        }
    }

    // Fallback: lower the `.drv` closure via Mantle's foreign-import ATerm pipeline.
    let root_drv = drv_mappings
        .first()
        .and_then(|m| m.split_once('=').map(|(logical, _)| logical.to_string()))
        .ok_or_else(|| RunError::Internal("no valid .drv targets provided to `nix build`".to_string()))?;
    let staging_dir = ctx.resolved_state_dir.join("compat-build-drv");
    fs::create_dir_all(&staging_dir).map_err(|err| {
        RunError::Internal(format!("creating compat build staging dir '{}': {err}", staging_dir.display()))
    })?;
    let system = shell_cmd::current_host_system();
    foreign_import_cmd::cmd_foreign_import(
        ForeignImportAction::ProduceAterm {
            source_prefix: effective_store_prefix.to_string(),
            drv_files: drv_mappings,
            drv_dir: Some(PathBuf::from(effective_store_prefix)),
            root_derivation: root_drv,
            producer_kind: "compat-nix-build".to_string(),
            package: "compat-target".to_string(),
            system,
            producer_identity: "mantle-compat-nix-build".to_string(),
            producer_revision: "compat".to_string(),
            cache_urls: vec![devshell_realise::DEFAULT_NIX_SUBSTITUTER.to_string()],
            cache_trust_scope: "trusted-binary-cache".to_string(),
            unsupported_metadata_classes: Vec::new(),
            out_dir: staging_dir,
        },
        foreign_import_cmd::ForeignImportContext {
            output_dir: &ctx.store,
            state_dir: &ctx.resolved_state_dir,
            backend: ctx.store_backend,
            base_state_dirs: &ctx.base_state_dirs,
            source_admission,
            source_bundle_bytes_max: foreign_import_cmd::DEFAULT_FOREIGN_JSON_ARTIFACT_BYTES_MAX,
            verbose: ctx.verbose,
            json: ctx.json,
        },
    )
}

fn dispatch_nix_compat(ctx: &RunContext, program: &str, args: &[OsString]) -> Result<(), RunError> {
    let action = compat_shims::translate_nix_compat_dispatch(program, args)?;
    let effective_store_prefix = if ctx.store_prefix == "/mantle/store" && Path::new("/nix/store").is_dir() {
        "/nix/store"
    } else {
        ctx.store_prefix.as_str()
    };
    let source_admission = ctx.store_source_admission();

    match action {
        compat_shims::NixCompatDispatch::Version => {
            println!("{}", compat_shims::NIX_COMPAT_VERSION);
            Ok(())
        }
        compat_shims::NixCompatDispatch::PassthroughError { subcommand, hint } => {
            exit_if_nonzero(crate::nix_onramp_cmd::try_hybrid_upstream_fallback(program, args, &subcommand, &hint)?)
        }
        compat_shims::NixCompatDispatch::Search { args: search_args } => exit_if_nonzero(
            crate::nix_onramp_cmd::run_compat_nix_search(&search_args, effective_store_prefix, ctx.json)?,
        ),
        compat_shims::NixCompatDispatch::WhyDepends { args: why_args } => {
            exit_if_nonzero(crate::nix_onramp_cmd::run_compat_nix_why_depends(&why_args)?)
        }
        compat_shims::NixCompatDispatch::DerivationShow { args: drv_args } => {
            exit_if_nonzero(crate::nix_onramp_cmd::run_compat_nix_derivation_show(&drv_args)?)
        }
        compat_shims::NixCompatDispatch::Hash { args: hash_args } => {
            exit_if_nonzero(compat_shims::cmd_compat_nix_hash(&hash_args)?)
        }
        compat_shims::NixCompatDispatch::Flake { args: flake_args } => {
            let cwd = current_dir_or_error()?;
            exit_if_nonzero(compat_shims::cmd_compat_nix_flake(&flake_args, &cwd)?)
        }
        compat_shims::NixCompatDispatch::Eval { args: eval_args } => dispatch_compat_nix_eval(&eval_args),
        compat_shims::NixCompatDispatch::StoreDirect { args: store_args } => {
            exit_if_nonzero(compat_shims::cmd_compat_nix_store_subcmd(&store_args)?)
        }
        compat_shims::NixCompatDispatch::StorePassthrough {
            subcommand,
            args: store_args,
        } => dispatch_compat_store_passthrough(
            ctx,
            effective_store_prefix,
            source_admission.as_ref(),
            &subcommand,
            &store_args,
        ),
        compat_shims::NixCompatDispatch::Copy {
            from,
            to,
            no_check_sigs,
            paths,
        } => dispatch_compat_nix_copy(
            ctx,
            effective_store_prefix,
            source_admission.as_ref(),
            from,
            to,
            no_check_sigs,
            paths,
        ),
        compat_shims::NixCompatDispatch::BuildDrv {
            drv_paths,
            args: build_args,
        } => dispatch_compat_build_drv(ctx, effective_store_prefix, source_admission.as_ref(), &drv_paths, &build_args),
        compat_shims::NixCompatDispatch::ClassicNixStore { args: store_args } => {
            exit_if_nonzero(compat_shims::cmd_compat_nix_store_cli(&store_args)?)
        }
        compat_shims::NixCompatDispatch::PrefetchUrl { args: prefetch_args } => {
            exit_if_nonzero(compat_shims::cmd_compat_nix_prefetch_url(&prefetch_args)?)
        }
        compat_shims::NixCompatDispatch::PrintDevEnv { json, flake_ref } => {
            let normalized_name = normalize_nix_compat_flake_ref(flake_ref.as_deref());
            let format = if json { "json" } else { "sh" };
            shell_cmd::cmd_shell(shell_cmd::ShellCommandRequest {
                name: normalized_name.as_deref(),
                packages: &[],
                import_paths: &[],
                jobs: None,
                signing_key: None,
                is_unsigned_trusted: false,
                command_argv: &[],
                run_script: None,
                with_paths: &[],
                hook_execution: shell_cmd::HookExecutionMode::from(true),
                strict_hooks: shell_cmd::StrictHookMode::from(false),
                ignore_environment: false,
                keep_env: &[],
                print_env: Some(format),
                direnv_hook: false,
                direnv_install: None,
                profile: None,
                from_flake_lock: None,
                from_nix_dev_env: None,
                from_foreign_drv: None,
                from_devenv: None,
                auto_discover: false,
                write_flake_lock: None,
                emit_crunch_ncl: false,
                output_dir: &ctx.store,
                state_dir: &ctx.resolved_state_dir,
                store_prefix: effective_store_prefix,
                backend: ctx.store_backend,
                is_verbose: ctx.verbose,
                source_admission: source_admission.as_ref(),
            })
        }
        compat_shims::NixCompatDispatch::AdhocShell {
            packages,
            command,
            pure,
        } => shell_cmd::cmd_shell(shell_cmd::ShellCommandRequest {
            name: None,
            packages: &packages,
            import_paths: &[],
            jobs: None,
            signing_key: None,
            is_unsigned_trusted: false,
            command_argv: &command,
            run_script: None,
            with_paths: &[],
            hook_execution: shell_cmd::HookExecutionMode::from(false),
            strict_hooks: shell_cmd::StrictHookMode::from(false),
            ignore_environment: pure,
            keep_env: &[],
            print_env: None,
            direnv_hook: false,
            direnv_install: None,
            profile: None,
            from_flake_lock: None,
            from_nix_dev_env: None,
            from_foreign_drv: None,
            from_devenv: None,
            auto_discover: false,
            write_flake_lock: None,
            emit_crunch_ncl: false,
            output_dir: &ctx.store,
            state_dir: &ctx.resolved_state_dir,
            store_prefix: effective_store_prefix,
            backend: ctx.store_backend,
            is_verbose: ctx.verbose,
            source_admission: source_admission.as_ref(),
        }),
        compat_shims::NixCompatDispatch::AdhocRun {
            package,
            args: run_args,
        } => run_adhoc_package(
            &shell_cmd::AdhocResolveContext {
                store_prefix: effective_store_prefix,
                output_dir: &ctx.store,
                is_unsigned_trusted: false,
                is_verbose: ctx.verbose,
            },
            &package,
            None,
            &run_args,
        ),
        compat_shims::NixCompatDispatch::Develop { args: dev_args } => {
            let mut flake_ref: Option<String> = None;
            let mut ignore_environment = false;
            let mut keep_env: Vec<String> = Vec::new();
            let mut profile: Option<PathBuf> = None;
            let mut command_argv: Vec<OsString> = Vec::new();
            let mut run_script: Option<String> = None;

            let mut idx = 0usize;
            while idx < dev_args.len() {
                let raw = dev_args[idx].to_string_lossy();
                match raw.as_ref() {
                    "-i" | "--ignore-environment" | "--pure" => {
                        ignore_environment = true;
                        idx += 1;
                    }
                    "-k" | "--keep" => {
                        if idx + 1 < dev_args.len() {
                            keep_env.push(dev_args[idx + 1].to_string_lossy().into_owned());
                            idx += 2;
                        } else {
                            idx += 1;
                        }
                    }
                    "--profile" => {
                        if idx + 1 < dev_args.len() {
                            profile = Some(PathBuf::from(&dev_args[idx + 1]));
                            idx += 2;
                        } else {
                            idx += 1;
                        }
                    }
                    "-c" | "--command" => {
                        command_argv.extend_from_slice(&dev_args[idx + 1..]);
                        break;
                    }
                    "--run" => {
                        if idx + 1 < dev_args.len() {
                            run_script = Some(dev_args[idx + 1].to_string_lossy().into_owned());
                            idx += 2;
                        } else {
                            idx += 1;
                        }
                    }
                    "--" => {
                        command_argv.extend_from_slice(&dev_args[idx + 1..]);
                        break;
                    }
                    "--extra-experimental-features" | "--experimental-features" | "--store" => {
                        idx += 2;
                    }
                    "--option" => {
                        idx += 3;
                    }
                    _ if raw.starts_with('-') => {
                        idx += 1;
                    }
                    _ => {
                        if flake_ref.is_none() {
                            flake_ref = Some(raw.into_owned());
                        }
                        idx += 1;
                    }
                }
            }

            let normalized_name = normalize_nix_compat_flake_ref(flake_ref.as_deref());
            shell_cmd::cmd_shell(shell_cmd::ShellCommandRequest {
                name: normalized_name.as_deref(),
                packages: &[],
                import_paths: &[],
                jobs: None,
                signing_key: None,
                is_unsigned_trusted: false,
                command_argv: &command_argv,
                run_script: run_script.as_deref(),
                with_paths: &[],
                hook_execution: shell_cmd::HookExecutionMode::from(false),
                strict_hooks: shell_cmd::StrictHookMode::from(false),
                ignore_environment,
                keep_env: &keep_env,
                print_env: None,
                direnv_hook: false,
                direnv_install: None,
                profile: profile.as_deref(),
                from_flake_lock: None,
                from_nix_dev_env: None,
                from_foreign_drv: None,
                from_devenv: None,
                auto_discover: false,
                write_flake_lock: None,
                emit_crunch_ncl: false,
                output_dir: &ctx.store,
                state_dir: &ctx.resolved_state_dir,
                store_prefix: effective_store_prefix,
                backend: ctx.store_backend,
                is_verbose: ctx.verbose,
                source_admission: source_admission.as_ref(),
            })
        }
    }
}

fn run_adhoc_package(
    ctx: &shell_cmd::AdhocResolveContext<'_>,
    package: &str,
    explicit_bin: Option<&str>,
    args: &[OsString],
) -> Result<(), RunError> {
    let specs = vec![package.to_string()];
    let adhoc = shell_cmd::resolve_adhoc_packages_and_materialize(&specs, explicit_bin, ctx)?;
    let pkg = adhoc
        .pkgs
        .first()
        .ok_or_else(|| RunError::Internal(format!("package '{package}' resolved to empty package list")))?;
    if adhoc.report.used_user_store_overlay || pkg.needs_overlay {
        let user_store = pkg.overlay_store_dir.as_deref().unwrap_or(adhoc.user_store_dir.as_path());
        let (logical_bin, _physical_bin) = nixpkgs_adhoc::resolve_adhoc_run_binary_with_overlay(pkg, Some(user_store))?;
        let env = std::collections::BTreeMap::new();
        let code = nixpkgs_adhoc::exec_in_user_store_overlay(
            user_store,
            &adhoc.store_prefix,
            &logical_bin,
            args,
            &env,
            false,
        )?;
        return exit_if_nonzero(code);
    }
    let exe_path = nixpkgs_adhoc::resolve_adhoc_run_binary(pkg)?;
    let status = std::process::Command::new(&exe_path)
        .args(args)
        .status()
        .map_err(|err| RunError::Internal(format!("exec {}: {err}", exe_path.display())))?;
    exit_if_nonzero(child_exec::child_exit_code(status))
}

fn run_run_from_command(ctx: &RunContext, command: &Command) -> Result<(), RunError> {
    match command {
        Command::Run {
            name,
            import_paths,
            jobs,
            no_substitute: _,
            signing_key,
            trust_unsigned,
            bin,
            run_args,
        } => run_package_command(PackageCommandRequest {
            ctx,
            name: name.as_deref(),
            import_paths,
            jobs: *jobs,
            signing_key: signing_key.as_deref(),
            trust_unsigned: *trust_unsigned,
            bin: bin.as_deref(),
            run_args,
        }),
        _ => Err(RunError::Internal("run helper requires a run command".to_string())),
    }
}

struct PackageCommandRequest<'a> {
    ctx: &'a RunContext,
    name: Option<&'a str>,
    import_paths: &'a [PathBuf],
    jobs: Option<u32>,
    signing_key: Option<&'a Path>,
    trust_unsigned: bool,
    bin: Option<&'a str>,
    run_args: &'a [String],
}

fn run_package_command(request: PackageCommandRequest<'_>) -> Result<(), RunError> {
    cmd_run(RunCommandRequest {
        name: request.name,
        import_paths: request.import_paths,
        jobs: request.jobs,
        signing_key: request.signing_key,
        trust_unsigned: request.trust_unsigned,
        bin: request.bin,
        run_args: request.run_args,
        output_dir: &request.ctx.store,
        state_dir: &request.ctx.resolved_state_dir,
        store_prefix: &request.ctx.store_prefix,
        backend: request.ctx.store_backend,
        source_admission: request.ctx.store_source_admission().as_ref(),
        verbose: request.ctx.verbose,
    })
}

struct SelfBuildProofOptions<'a> {
    source_built_fixed_point: bool,
    prepare_source_programs: bool,
    reclaim_attempts: Option<&'a Path>,
    keep_cohorts: usize,
    source_profile: Option<&'a Path>,
    expected_source_profile_blake3: Option<&'a str>,
    expected_stagex_lineage_blake3: Option<&'a str>,
    expected_native_provider_blake3: Option<&'a str>,
    proof_bwrap: Option<&'a Path>,
    proof_sandbox_shell: Option<&'a Path>,
    proof_elapsed_seconds_max: u64,
    proof_disk_bytes_max: u64,
    proof_exec_events_max: u32,
    proof_source_records_max: u32,
    dev_provider_cache: Option<&'a Path>,
    dev_resume: bool,
    dev_fast_fail: bool,
    cargo_free: bool,
    fixed_point: bool,
    out: Option<&'a Path>,
    rustc: &'a Path,
    toolchain_closure: Option<&'a Path>,
    rust_source_provider: Option<&'a Path>,
    targets: &'a [String],
}

fn parse_self_build_proof_options(command: &Command) -> Result<SelfBuildProofOptions<'_>, RunError> {
    let Command::SelfBuild {
        source_built_fixed_point,
        prepare_source_programs,
        reclaim_attempts,
        keep_cohorts,
        source_profile,
        expected_source_profile_blake3,
        expected_stagex_lineage_blake3,
        expected_native_provider_blake3,
        proof_bwrap,
        proof_sandbox_shell,
        proof_elapsed_seconds_max,
        proof_disk_bytes_max,
        proof_exec_events_max,
        proof_source_records_max,
        dev_provider_cache,
        dev_resume,
        dev_fast_fail,
        cargo_free,
        fixed_point,
        out,
        rustc,
        toolchain_closure,
        rust_source_provider,
        targets,
        ..
    } = command
    else {
        return Err(RunError::Internal("self-build helper requires a self-build command".to_string()));
    };
    let options = SelfBuildProofOptions {
        source_built_fixed_point: *source_built_fixed_point,
        prepare_source_programs: *prepare_source_programs,
        reclaim_attempts: reclaim_attempts.as_deref(),
        keep_cohorts: *keep_cohorts,
        source_profile: source_profile.as_deref(),
        expected_source_profile_blake3: expected_source_profile_blake3.as_deref(),
        expected_stagex_lineage_blake3: expected_stagex_lineage_blake3.as_deref(),
        expected_native_provider_blake3: expected_native_provider_blake3.as_deref(),
        proof_bwrap: proof_bwrap.as_deref(),
        proof_sandbox_shell: proof_sandbox_shell.as_deref(),
        proof_elapsed_seconds_max: *proof_elapsed_seconds_max,
        proof_disk_bytes_max: *proof_disk_bytes_max,
        proof_exec_events_max: *proof_exec_events_max,
        proof_source_records_max: *proof_source_records_max,
        dev_provider_cache: dev_provider_cache.as_deref(),
        dev_resume: *dev_resume,
        dev_fast_fail: *dev_fast_fail,
        cargo_free: *cargo_free,
        fixed_point: *fixed_point,
        out: out.as_deref(),
        rustc,
        toolchain_closure: toolchain_closure.as_deref(),
        rust_source_provider: rust_source_provider.as_deref(),
        targets,
    };
    debug_assert!(matches!(command, Command::SelfBuild { .. }));
    debug_assert_eq!(options.targets.len(), targets.len());
    Ok(options)
}

fn self_build_request_from_command<'a>(
    ctx: &'a RunContext,
    command: &'a Command,
) -> Result<SelfBuildCommandRequest<'a>, RunError> {
    debug_assert!(ctx.store_prefix.starts_with('/'));
    debug_assert!(!ctx.resolved_state_dir.as_os_str().is_empty());
    let proof_options = parse_self_build_proof_options(command)?;
    let Command::SelfBuild {
        jobs,
        no_substitute,
        no_verify,
        signing_key,
        trusted_public_keys,
        trust_unsigned,
        strict_hermetic,
        impure,
        no_host_tools,
        stage0_inventory,
        source_store_path,
        bootstrap_bwrap_path,
        bootstrap_busybox_path,
        offline_source_manifest_blake3,
        offline_source_state_dir,
        ..
    } = command
    else {
        return Err(RunError::Internal("self-build helper requires a self-build command".to_string()));
    };
    Ok(SelfBuildCommandRequest {
        ctx,
        jobs: *jobs,
        no_substitute: *no_substitute,
        no_verify: *no_verify,
        signing_key: signing_key.as_deref(),
        trusted_public_keys,
        trust_unsigned: *trust_unsigned,
        hermeticity: HermeticitySelection {
            strict_hermetic: *strict_hermetic,
            impure: *impure,
        },
        no_host_tools: *no_host_tools,
        stage0_inventory: stage0_inventory.as_deref(),
        source_store_path: source_store_path.as_deref(),
        bootstrap_bwrap_path: bootstrap_bwrap_path.as_deref(),
        bootstrap_busybox_path: bootstrap_busybox_path.as_deref(),
        offline_source_manifest_blake3: offline_source_manifest_blake3.as_deref(),
        offline_source_state_dir: offline_source_state_dir.as_deref(),
        source_built_fixed_point: proof_options.source_built_fixed_point,
        prepare_source_programs: proof_options.prepare_source_programs,
        reclaim_attempts: proof_options.reclaim_attempts,
        keep_cohorts: proof_options.keep_cohorts,
        source_profile: proof_options.source_profile,
        expected_source_profile_blake3: proof_options.expected_source_profile_blake3,
        expected_stagex_lineage_blake3: proof_options.expected_stagex_lineage_blake3,
        expected_native_provider_blake3: proof_options.expected_native_provider_blake3,
        proof_bwrap: proof_options.proof_bwrap,
        proof_sandbox_shell: proof_options.proof_sandbox_shell,
        proof_elapsed_seconds_max: proof_options.proof_elapsed_seconds_max,
        proof_disk_bytes_max: proof_options.proof_disk_bytes_max,
        proof_exec_events_max: proof_options.proof_exec_events_max,
        proof_source_records_max: proof_options.proof_source_records_max,
        dev_provider_cache: proof_options.dev_provider_cache,
        dev_resume: proof_options.dev_resume,
        dev_fast_fail: proof_options.dev_fast_fail,
        cargo_free: proof_options.cargo_free,
        fixed_point: proof_options.fixed_point,
        out: proof_options.out,
        rustc: proof_options.rustc,
        toolchain_closure: proof_options.toolchain_closure,
        rust_source_provider: proof_options.rust_source_provider,
        targets: proof_options.targets,
    })
}

fn run_self_build_from_command(ctx: &RunContext, command: &Command) -> Result<(), RunError> {
    let request = self_build_request_from_command(ctx, command)?;
    run_self_build_command(request)
}

struct SelfBuildCommandRequest<'a> {
    ctx: &'a RunContext,
    jobs: Option<u32>,
    no_substitute: bool,
    no_verify: bool,
    signing_key: Option<&'a Path>,
    trusted_public_keys: &'a [String],
    trust_unsigned: bool,
    hermeticity: HermeticitySelection,
    no_host_tools: bool,
    stage0_inventory: Option<&'a Path>,
    source_store_path: Option<&'a Path>,
    bootstrap_bwrap_path: Option<&'a Path>,
    bootstrap_busybox_path: Option<&'a Path>,
    offline_source_manifest_blake3: Option<&'a str>,
    offline_source_state_dir: Option<&'a Path>,
    source_built_fixed_point: bool,
    prepare_source_programs: bool,
    reclaim_attempts: Option<&'a Path>,
    keep_cohorts: usize,
    source_profile: Option<&'a Path>,
    expected_source_profile_blake3: Option<&'a str>,
    expected_stagex_lineage_blake3: Option<&'a str>,
    expected_native_provider_blake3: Option<&'a str>,
    proof_bwrap: Option<&'a Path>,
    proof_sandbox_shell: Option<&'a Path>,
    proof_elapsed_seconds_max: u64,
    proof_disk_bytes_max: u64,
    proof_exec_events_max: u32,
    proof_source_records_max: u32,
    dev_provider_cache: Option<&'a Path>,
    dev_resume: bool,
    dev_fast_fail: bool,
    cargo_free: bool,
    fixed_point: bool,
    out: Option<&'a Path>,
    rustc: &'a Path,
    toolchain_closure: Option<&'a Path>,
    rust_source_provider: Option<&'a Path>,
    targets: &'a [String],
}

fn run_self_build_command(request: SelfBuildCommandRequest<'_>) -> Result<(), RunError> {
    debug_assert!(request.ctx.store_prefix.starts_with('/'));
    debug_assert!(!request.rustc.as_os_str().is_empty());
    if let Some(run_root) = request.reclaim_attempts {
        return source_built_fixed_point_shell::cmd_reclaim_attempts(run_root, request.keep_cohorts, request.ctx.json);
    }
    if request.source_built_fixed_point {
        return run_source_built_fixed_point(&request);
    }
    if request.cargo_free {
        return run_cargo_free_self_build(&request);
    }
    run_legacy_self_build(&request)
}

fn run_source_built_fixed_point(request: &SelfBuildCommandRequest<'_>) -> Result<(), RunError> {
    let source_profile = request
        .source_profile
        .ok_or_else(|| RunError::Build("--source-built-fixed-point requires --source-profile".to_string()))?;
    let expected_source_profile_blake3 = request.expected_source_profile_blake3.ok_or_else(|| {
        RunError::Build("--source-built-fixed-point requires --expected-source-profile-blake3".to_string())
    })?;
    let expected_stagex_lineage_blake3 = request.expected_stagex_lineage_blake3.ok_or_else(|| {
        RunError::Build("--source-built-fixed-point requires --expected-stagex-lineage-blake3".to_string())
    })?;
    let expected_native_provider_blake3 = request.expected_native_provider_blake3.ok_or_else(|| {
        RunError::Build("--source-built-fixed-point requires --expected-native-provider-blake3".to_string())
    })?;
    let output_dir = request
        .out
        .ok_or_else(|| RunError::Build("--source-built-fixed-point requires --out".to_string()))?;
    let proof_bwrap = request
        .proof_bwrap
        .ok_or_else(|| RunError::Build("--source-built-fixed-point requires --proof-bwrap".to_string()))?;
    let proof_sandbox_shell = request
        .proof_sandbox_shell
        .ok_or_else(|| RunError::Build("--source-built-fixed-point requires --proof-sandbox-shell".to_string()))?;
    debug_assert!(!source_profile.as_os_str().is_empty());
    debug_assert!(!output_dir.as_os_str().is_empty());
    if request.hermeticity.impure {
        return Err(RunError::Build("--source-built-fixed-point rejects --impure".to_string()));
    }
    if request.no_host_tools || request.no_verify || request.fixed_point {
        return Err(RunError::Build(
            "--source-built-fixed-point rejects legacy --no-host-tools, --no-verify, and --fixed-point flags"
                .to_string(),
        ));
    }
    let options = source_built_fixed_point_shell::SourceBuiltFixedPointOptions {
        source_profile,
        expected_source_profile_blake3,
        expected_stagex_lineage_blake3,
        expected_native_provider_blake3,
        output_dir,
        bwrap: proof_bwrap,
        sandbox_shell: proof_sandbox_shell,
        jobs: request.jobs.unwrap_or(SOURCE_BUILT_FIXED_POINT_JOBS_DEFAULT),
        elapsed_seconds_max: request.proof_elapsed_seconds_max,
        disk_bytes_max: request.proof_disk_bytes_max,
        protected_exec_events_max: request.proof_exec_events_max,
        source_records_max: request.proof_source_records_max,
        dev_provider_cache: request.dev_provider_cache,
        dev_resume: request.dev_resume,
        dev_fast_fail: request.dev_fast_fail,
        verbose: request.ctx.verbose,
        backend: request.ctx.store_backend,
        json: request.ctx.json,
    };
    if request.prepare_source_programs {
        source_built_fixed_point_shell::cmd_prepare_source_programs(options)
    } else {
        source_built_fixed_point_shell::cmd_source_built_fixed_point(options)
    }
}

fn run_cargo_free_self_build(request: &SelfBuildCommandRequest<'_>) -> Result<(), RunError> {
    debug_assert!(request.cargo_free);
    debug_assert!(!request.rustc.as_os_str().is_empty());
    validate_cargo_free_legacy_self_build_args(CargoFreeLegacyOptions {
        jobs: request.jobs,
        no_substitute: request.no_substitute,
        no_verify: request.no_verify,
        signing_key: request.signing_key,
        trusted_public_keys: request.trusted_public_keys,
        trust_unsigned: request.trust_unsigned,
        impure: request.hermeticity.impure,
        no_host_tools: request.no_host_tools,
        stage0_inventory: request.stage0_inventory,
        source_store_path: request.source_store_path,
        bootstrap_bwrap_path: request.bootstrap_bwrap_path,
        bootstrap_busybox_path: request.bootstrap_busybox_path,
        offline_source_manifest_blake3: request.offline_source_manifest_blake3,
        offline_source_state_dir: request.offline_source_state_dir,
    })?;
    let out_dir = request.out.ok_or_else(|| RunError::Build("--cargo-free requires --out <dir>".to_string()))?;
    let root = rust_plan_execution::current_workspace_directory()?;
    let options = cargo_free_self_build::CargoFreeSelfBuildOptions {
        root: &root,
        out_dir,
        rustc: request.rustc,
        targets: request.targets,
        toolchain_closure: request.toolchain_closure,
        rust_source_provider: request.rust_source_provider,
        hermeticity_mode: select_hermeticity_mode(request.hermeticity)?,
        json: request.ctx.json,
    };
    if request.fixed_point {
        cargo_free_self_build::cmd_cargo_free_fixed_point_self_build(options)
    } else {
        cargo_free_self_build::cmd_cargo_free_self_build(options)
    }
}

fn run_legacy_self_build(request: &SelfBuildCommandRequest<'_>) -> Result<(), RunError> {
    debug_assert!(!request.cargo_free);
    debug_assert!(request.ctx.store_prefix.starts_with('/'));
    validate_stage0_inventory_args(request.no_host_tools, request.stage0_inventory)?;
    let (loaded_stage0_policy, parsed_trusted, source_override_plan, source_evidence) =
        rust_plan_execution::through_rust_port(
            mantle_application_contract::rust_operations::RustOperation::ReadSelfBuildInputs,
            || {
                let loaded_stage0_policy = request.stage0_inventory.map(load_stage0_inventory_policy).transpose()?;
                let parsed_trusted = trusted_keys::parse_trusted_public_keys(request.trusted_public_keys)?;
                let source_override_plan = request
                    .offline_source_manifest_blake3
                    .map(|manifest_blake3| {
                        let source_state_dir = request.offline_source_state_dir.ok_or_else(|| {
                            RunError::Build(
                                "--offline-source-manifest-blake3 requires --offline-source-state-dir".to_string(),
                            )
                        })?;
                        source_bundle::full_proof_source_fetch_override_plan(source_state_dir, manifest_blake3)
                    })
                    .transpose()?;
                let source_evidence = source_override_plan
                    .as_ref()
                    .map(|plan| {
                        self_build::SelfBuildSourceEvidence::from_override_plan(&plan.report, plan.overrides.len())
                    })
                    .transpose()?;
                Ok((loaded_stage0_policy, parsed_trusted, source_override_plan, source_evidence))
            },
            |(inventory, _, _, source)| mantle_application_contract::rust_operations::RustEvidence::SelfBuildInputs {
                inventory_digest: inventory.as_ref().map(|loaded| loaded.digest_blake3.as_str()),
                source_manifest: source.as_ref().map(|evidence| evidence.manifest_blake3.as_str()),
                source_state: source.as_ref().map(|evidence| evidence.source_state_blake3.as_str()),
                overrides: source
                    .as_ref()
                    .and_then(|evidence| usize::try_from(evidence.override_count).ok())
                    .unwrap_or(0),
                inventory_requested: request.stage0_inventory.is_some(),
                source_requested: request.offline_source_manifest_blake3.is_some(),
            },
        )?;
    let source_fetch_overrides = source_override_plan.as_ref().map(|plan| plan.overrides.as_slice()).unwrap_or(&[]);
    self_build::cmd_self_build(
        &request.ctx.store,
        &request.ctx.resolved_state_dir,
        &request.ctx.resolved_log_dir,
        &request.ctx.store_prefix,
        request.ctx.store_backend,
        request.ctx.verbose,
        crunch_pipeline::resolve_max_jobs(request.jobs),
        request.no_verify,
        request.signing_key,
        parsed_trusted.as_deref(),
        request.trust_unsigned,
        select_hermeticity_mode(request.hermeticity)?,
        request.source_store_path,
        loaded_stage0_policy.as_ref().map(|loaded| &loaded.policy),
        loaded_stage0_policy.as_ref().map(|loaded| loaded.digest_blake3.clone()),
        request.bootstrap_bwrap_path,
        request.bootstrap_busybox_path,
        bootstrap_source_root::BootstrapProviderMode::FullSource,
        source_fetch_overrides,
        source_evidence,
        request.ctx.store_source_admission(),
    )
    .map(|_report| ())
}

struct CargoFreeLegacyOptions<'a> {
    jobs: Option<u32>,
    no_substitute: bool,
    no_verify: bool,
    signing_key: Option<&'a Path>,
    trusted_public_keys: &'a [String],
    trust_unsigned: bool,
    impure: bool,
    no_host_tools: bool,
    stage0_inventory: Option<&'a Path>,
    source_store_path: Option<&'a Path>,
    bootstrap_bwrap_path: Option<&'a Path>,
    bootstrap_busybox_path: Option<&'a Path>,
    offline_source_manifest_blake3: Option<&'a str>,
    offline_source_state_dir: Option<&'a Path>,
}

/// Validate the cargo-free self-build option set through the application policy.
fn validate_cargo_free_legacy_self_build_args(options: CargoFreeLegacyOptions<'_>) -> Result<(), RunError> {
    let facts = mantle_application_contract::CargoFreeLegacyFacts {
        has_jobs: options.jobs.is_some(),
        is_no_substitute: options.no_substitute,
        is_no_verify: options.no_verify,
        has_signing_key: options.signing_key.is_some(),
        has_trusted_public_keys: !options.trusted_public_keys.is_empty(),
        is_trust_unsigned: options.trust_unsigned,
        is_impure: options.impure,
        is_no_host_tools: options.no_host_tools,
        has_stage0_inventory: options.stage0_inventory.is_some(),
        has_source_store_path: options.source_store_path.is_some(),
        has_bootstrap_bwrap_path: options.bootstrap_bwrap_path.is_some(),
        has_bootstrap_busybox_path: options.bootstrap_busybox_path.is_some(),
        has_offline_source_manifest: options.offline_source_manifest_blake3.is_some(),
        has_offline_source_state_dir: options.offline_source_state_dir.is_some(),
    };
    debug_assert_eq!(facts.is_no_substitute, options.no_substitute);
    debug_assert_eq!(facts.is_impure, options.impure);
    mantle_application_contract::validate_cargo_free_legacy_input(&facts)
        .map_err(|blocker| RunError::Build(blocker.as_message().to_string()))
}

/// Validate the StageX stage-zero inventory pairing through the application policy.
fn validate_stage0_inventory_args(no_host_tools: bool, stage0_inventory: Option<&Path>) -> Result<(), RunError> {
    let request = mantle_application_contract::StageInventoryRequest {
        is_no_host_tools: no_host_tools,
        has_inventory_path: stage0_inventory.is_some(),
    };
    mantle_application_contract::validate_stage_inventory_input(&request)
        .map_err(|blocker| RunError::Build(blocker.as_message().to_string()))
}

/// Resolve the logical store prefix through the application policy.
fn resolve_store_prefix(args: &Args) -> String {
    let request = mantle_application_contract::StorePrefixRequest {
        is_nix_compat: args.nix_compat,
        declared_prefix: args.store_prefix.clone(),
        default_prefix: String::from(mantle_application_contract::DEFAULT_STORE_PREFIX),
    };
    let decision = mantle_application_contract::resolve_store_prefix_policy(&request);
    if let Some(issue) = decision.issue {
        tracing::debug!(
            ?issue,
            resolved_prefix = %decision.resolved_prefix,
            "store prefix carries a structural issue"
        );
    }
    debug_assert!(!decision.resolved_prefix.is_empty());
    decision.resolved_prefix
}

pub(crate) fn current_dir_or_error() -> Result<PathBuf, RunError> {
    host_environment::working_directory()
}

struct InlineBuildRequest<'a> {
    expr: &'a str,
    import_entries: &'a [OsString],
    prepared: &'a PreparedBuildCommand<'a>,
    source_fetch_overrides: Vec<crunch_build::FetchSourceOverride>,
    root_registration: crunch_store::RootRegistration,
    fix_hashes_source: Option<&'a Path>,
}

/// Build from an inline Nickel expression string (for project selectors).
fn build_from_expr(request: InlineBuildRequest<'_>) -> Result<(), RunError> {
    mark_test_local_route_entry()?;
    debug_assert!(request.prepared.max_jobs > 0, "max_jobs must be positive");
    debug_assert!(request.prepared.ctx.store_prefix.starts_with('/'), "store prefix must be absolute");
    let root = expression_scratch::InlineRoot::stage(request.expr)?;
    build_cmd::cmd_build_with_source_fetch_overrides_and_fix_hashes(
        root.path(),
        request.import_entries,
        &request.prepared.ctx.store,
        &request.prepared.ctx.resolved_state_dir,
        &request.prepared.ctx.resolved_log_dir,
        &request.prepared.ctx.store_prefix,
        request.prepared.ctx.store_backend,
        request.prepared.ctx.verbose,
        request.prepared.fix,
        request.fix_hashes_source,
        request.prepared.max_jobs,
        &request.prepared.substituter_urls,
        request.prepared.signing_key,
        request.prepared.parsed_trusted.as_deref(),
        request.prepared.trust_unsigned,
        request.prepared.hermeticity_mode,
        request.prepared.output_mode,
        request.prepared.interchange_dir,
        request.prepared.causal_trace,
        request.source_fetch_overrides,
        Vec::new(),
        Some(request.root_registration),
        request.prepared.compile_driver_runtime.clone(),
        request.prepared.rust_wait_runtime.clone(),
        request.prepared.ctx.store_source_admission(),
        request.prepared.pool_executor_factory.clone(),
    )
}

struct InlineBuildPlanRequest<'a> {
    expr: &'a str,
    import_entries: &'a [OsString],
    prepared: &'a PreparedBuildCommand<'a>,
    source_preflight: Option<&'a source_bundle::SourceOfflinePreflightReport>,
}

fn build_plan_from_expr(request: InlineBuildPlanRequest<'_>) -> Result<(), RunError> {
    debug_assert!(!request.expr.is_empty());
    debug_assert!(request.prepared.ctx.store_prefix.starts_with('/'));
    let root = expression_scratch::InlineRoot::stage(request.expr)?;
    build_plan::cmd_build_plan(build_plan::BuildPlanConfig {
        file: root.path(),
        import_paths: request.import_entries,
        output_dir: &request.prepared.ctx.store,
        state_dir: &request.prepared.ctx.resolved_state_dir,
        backend: request.prepared.ctx.store_backend,
        base_state_dirs: &request.prepared.ctx.base_state_dirs,
        source_admission: request.prepared.ctx.store_source_admission().as_ref(),
        store_dir: &request.prepared.ctx.store_prefix,
        substituter_urls: &request.prepared.substituter_urls,
        signing_key_path: request.prepared.signing_key,
        trusted_public_keys: request.prepared.parsed_trusted.as_deref(),
        trust_unsigned: request.prepared.trust_unsigned,
        hermeticity_mode: request.prepared.hermeticity_mode,
        remote_builder: request.prepared.remote_plan_facts.as_ref(),
        remote_placement: request.prepared.remote_selection.as_ref(),
        source_preflight: request.source_preflight,
        output_mode: request.prepared.output_mode,
    })
}

struct RawInlineBuildRequest<'a> {
    expr: &'a str,
    import_entries: &'a [OsString],
    output_dir: &'a Path,
    state_dir: &'a Path,
    store_prefix: &'a str,
    backend: crunch_store::StoreBackend,
    source_admission: Option<&'a std::sync::Arc<dyn crunch_store::StoreSourceAdmission>>,
    verbose: bool,
    max_jobs: u32,
    substituter_urls: &'a [String],
    signing_key_path: Option<&'a Path>,
    trusted_public_keys: Option<&'a [nix_compat::narinfo::VerifyingKey]>,
    trust_unsigned: bool,
    hermeticity_mode: crunch_pipeline::HermeticityMode,
    root_registration: Option<crunch_store::RootRegistration>,
}

/// Build from an inline Nickel expression and return the pipeline result.
fn build_from_expr_raw(request: RawInlineBuildRequest<'_>) -> Result<crunch_pipeline::PipelineResult, RunError> {
    debug_assert!(request.max_jobs > 0, "max_jobs must be positive");
    debug_assert!(request.store_prefix.starts_with('/'), "store prefix must be absolute");
    let root = expression_scratch::InlineRoot::stage(request.expr)?;
    let retention_source = request.root_registration.as_ref().map(|_| crunch_store::GcRootSource::Build);
    let mut config = build_cmd::prepare_local_build_config(
        build_cmd::LocalBuildCommandConfig {
            file: root.path(),
            import_paths: request.import_entries,
            output_dir: request.output_dir,
            state_dir: request.state_dir,
            store_dir: request.store_prefix,
            backend: request.backend,
            verbose: request.verbose,
            max_jobs: request.max_jobs,
            substituter_urls: request.substituter_urls,
            signing_key_path: request.signing_key_path,
            trusted_public_keys: request.trusted_public_keys,
            trust_unsigned: request.trust_unsigned,
            hermeticity_mode: request.hermeticity_mode,
            base_state_dirs: Vec::new(),
            source_admission: request.source_admission.cloned(),
        },
        BuildOutputMode::Human,
        None,
        Vec::new(),
        request.root_registration,
    )?;
    config.root_retention_source = retention_source;
    build_cmd::run_build(&config)
}

fn exec_run(out_path: &Path, bin: Option<&str>, args: &[String]) -> Result<(), RunError> {
    let exe_path = child_exec::select_binary(out_path, bin)?;
    eprintln!("running: {}", exe_path.display());

    let status = child_exec::run_child(&exe_path, args)?;

    std::process::exit(child_exec::child_exit_code(status));
}

fn explicit_run_file_target(target: &str) -> bool {
    target.starts_with("./") || target.starts_with("../") || target.starts_with('/') || target.ends_with(".ncl")
}

/// Resolve a CLI name argument into a run build target.
pub(crate) fn name_to_build_target(name: Option<&str>) -> project_build::BuildTarget {
    match name {
        None => project_build::BuildTarget::ProjectDefault,
        Some(s) if s.starts_with(".#") => project_build::parse_build_target(Some(Path::new(s))),
        Some(s) if explicit_run_file_target(s) => project_build::BuildTarget::File(PathBuf::from(s)),
        Some(s) => project_build::BuildTarget::Selector(project_build::Selector {
            segments: vec![s.to_string()],
        }),
    }
}

fn generate_run_project_expr(root_file: &Path, target: &project_build::ProjectTarget) -> String {
    match target {
        project_build::ProjectTarget::Default => {
            let root_path = root_file.to_string_lossy();
            format!(
                r#"let _proj = import "{root_path}" in
let _pkg_name = if std.record.has_field "default" _proj
  then (if std.record.has_field "package" _proj.default then _proj.default.package else null)
  else null
in
if _pkg_name != null then
  _proj.packages."%{{_pkg_name}}"
else
  std.fail_with "no default.package defined in crunch.ncl""#
            )
        }
        _ => project_build::generate_extraction_expr(root_file, target),
    }
}

struct RunBuildSettings<'a> {
    output_dir: &'a Path,
    state_dir: &'a Path,
    store_prefix: &'a str,
    backend: crunch_store::StoreBackend,
    source_admission: Option<&'a std::sync::Arc<dyn crunch_store::StoreSourceAdmission>>,
    verbose: bool,
    max_jobs: u32,
    signing_key_path: Option<&'a Path>,
    trust_unsigned: bool,
}

struct ProjectExprBuildRequest<'a> {
    expr: &'a str,
    resolved_import_entries: Vec<OsString>,
    settings: &'a RunBuildSettings<'a>,
    root_registration: Option<crunch_store::RootRegistration>,
}

fn build_project_expr_request(
    request: ProjectExprBuildRequest<'_>,
) -> Result<crunch_pipeline::PipelineResult, RunError> {
    debug_assert!(request.settings.max_jobs > 0);
    debug_assert!(request.settings.store_prefix.starts_with('/'));
    let mut nickel_search_dirs = build_import_paths(&[])?;
    nickel_search_dirs.extend(request.resolved_import_entries);
    build_from_expr_raw(RawInlineBuildRequest {
        expr: request.expr,
        import_entries: &nickel_search_dirs,
        output_dir: request.settings.output_dir,
        state_dir: request.settings.state_dir,
        backend: request.settings.backend,
        source_admission: request.settings.source_admission,
        store_prefix: request.settings.store_prefix,
        verbose: request.settings.verbose,
        max_jobs: request.settings.max_jobs,
        substituter_urls: &[],
        signing_key_path: request.settings.signing_key_path,
        trusted_public_keys: None,
        trust_unsigned: request.settings.trust_unsigned,
        hermeticity_mode: crunch_pipeline::HermeticityMode::Practical,
        root_registration: request.root_registration,
    })
}

pub(crate) struct BuildProjectExprRequest<'a> {
    pub(crate) expr: &'a str,
    pub(crate) resolved_import_entries: Vec<OsString>,
    pub(crate) output_dir: &'a Path,
    pub(crate) state_dir: &'a Path,
    pub(crate) store_prefix: &'a str,
    pub(crate) backend: crunch_store::StoreBackend,
    pub(crate) is_verbose: bool,
    pub(crate) max_jobs: u32,
    pub(crate) signing_key_path: Option<&'a Path>,
    pub(crate) is_unsigned_trusted: bool,
    pub(crate) root_registration: Option<crunch_store::RootRegistration>,
    pub(crate) source_admission: Option<&'a std::sync::Arc<dyn crunch_store::StoreSourceAdmission>>,
}

pub(crate) fn build_project_expr(
    request: BuildProjectExprRequest<'_>,
) -> Result<crunch_pipeline::PipelineResult, RunError> {
    debug_assert!(request.max_jobs > 0);
    debug_assert!(request.store_prefix.starts_with('/'));
    let settings = RunBuildSettings {
        output_dir: request.output_dir,
        state_dir: request.state_dir,
        store_prefix: request.store_prefix,
        backend: request.backend,
        source_admission: request.source_admission,
        verbose: request.is_verbose,
        max_jobs: request.max_jobs,
        signing_key_path: request.signing_key_path,
        trust_unsigned: request.is_unsigned_trusted,
    };
    build_project_expr_request(ProjectExprBuildRequest {
        expr: request.expr,
        resolved_import_entries: request.resolved_import_entries,
        settings: &settings,
        root_registration: request.root_registration,
    })
}

struct FileRawBuildRequest<'a> {
    file: &'a Path,
    import_paths: &'a [PathBuf],
    settings: &'a RunBuildSettings<'a>,
}

fn build_file_raw(request: FileRawBuildRequest<'_>) -> Result<crunch_pipeline::PipelineResult, RunError> {
    debug_assert!(request.settings.max_jobs > 0);
    debug_assert!(request.settings.store_prefix.starts_with('/'));
    let nickel_search_dirs = build_import_paths(request.import_paths)?;
    let mut config = build_cmd::prepare_local_build_config(
        build_cmd::LocalBuildCommandConfig {
            file: request.file,
            import_paths: &nickel_search_dirs,
            output_dir: request.settings.output_dir,
            state_dir: request.settings.state_dir,
            store_dir: request.settings.store_prefix,
            backend: request.settings.backend,
            verbose: request.settings.verbose,
            max_jobs: request.settings.max_jobs,
            substituter_urls: &[],
            signing_key_path: request.settings.signing_key_path,
            trusted_public_keys: None,
            trust_unsigned: request.settings.trust_unsigned,
            hermeticity_mode: crunch_pipeline::HermeticityMode::Practical,
            base_state_dirs: Vec::new(),
            source_admission: request.settings.source_admission.cloned(),
        },
        BuildOutputMode::Human,
        None,
        Vec::new(),
        None,
    )?;
    config.root_retention_source = None;
    build_cmd::run_build(&config)
}

struct RunCommandRequest<'a> {
    name: Option<&'a str>,
    import_paths: &'a [PathBuf],
    jobs: Option<u32>,
    signing_key: Option<&'a Path>,
    trust_unsigned: bool,
    bin: Option<&'a str>,
    run_args: &'a [String],
    output_dir: &'a Path,
    state_dir: &'a Path,
    store_prefix: &'a str,
    backend: crunch_store::StoreBackend,
    source_admission: Option<&'a std::sync::Arc<dyn crunch_store::StoreSourceAdmission>>,
    verbose: bool,
}

fn is_explicit_adhoc_run_spec(name: &str) -> bool {
    let trimmed = name.trim();
    trimmed.contains('#') && !trimmed.starts_with(".#") && !explicit_run_file_target(trimmed)
}

fn cmd_run(request: RunCommandRequest<'_>) -> Result<(), RunError> {
    debug_assert!(request.store_prefix.starts_with('/'));
    debug_assert!(!request.output_dir.as_os_str().is_empty());
    let cwd = current_dir_or_error()?;

    if let Some(raw_name) = request.name {
        let should_dispatch_adhoc = if is_explicit_adhoc_run_spec(raw_name) {
            true
        } else if !explicit_run_file_target(raw_name) && !raw_name.starts_with(".#") {
            let probe_target = name_to_build_target(Some(raw_name));
            build_application::resolve_project_target(&probe_target, &cwd, request.import_paths).is_err()
        } else {
            false
        };

        if should_dispatch_adhoc {
            let os_args: Vec<OsString> = request.run_args.iter().map(OsString::from).collect();
            return run_adhoc_package(
                &shell_cmd::AdhocResolveContext {
                    store_prefix: request.store_prefix,
                    output_dir: request.output_dir,
                    is_unsigned_trusted: request.trust_unsigned,
                    is_verbose: request.verbose,
                },
                raw_name,
                request.bin,
                &os_args,
            );
        }
    }

    let target = name_to_build_target(request.name);
    let target_label = request.name.unwrap_or("default").to_string();
    let settings = RunBuildSettings {
        output_dir: request.output_dir,
        state_dir: request.state_dir,
        store_prefix: request.store_prefix,
        backend: request.backend,
        source_admission: request.source_admission,
        verbose: request.verbose,
        max_jobs: crunch_pipeline::resolve_max_jobs(request.jobs),
        signing_key_path: request.signing_key,
        trust_unsigned: request.trust_unsigned,
    };
    let result = match &target {
        project_build::BuildTarget::File(path) => build_file_raw(FileRawBuildRequest {
            file: path,
            import_paths: request.import_paths,
            settings: &settings,
        })?,
        project_build::BuildTarget::ProjectDefault | project_build::BuildTarget::Selector(_) => {
            let resolved = build_application::resolve_project_target(&target, &cwd, request.import_paths)?;
            let expr = generate_run_project_expr(&resolved.root_file, &resolved.target);
            let root_registration = build_application::project_output_root_registration(&resolved)?;
            build_project_expr_request(ProjectExprBuildRequest {
                expr: &expr,
                resolved_import_entries: resolved.import_paths,
                settings: &settings,
                root_registration: Some(root_registration),
            })?
        }
    };
    let out_path = build_application::selected_run_output_path(build_application::SelectedRunOutputRequest {
        result: &result,
        output_dir: request.output_dir,
        store_prefix: request.store_prefix,
        target_label: &target_label,
    })?;
    exec_run(&out_path, request.bin, request.run_args)
}

struct BootstrapFetchRequest<'a> {
    output: &'a Path,
    store_dir: &'a Path,
    state_dir: &'a Path,
    backend: crunch_store::StoreBackend,
    verbose: bool,
    offline_source_preflight: bool,
}

fn cmd_bootstrap_fetch(request: BootstrapFetchRequest<'_>) -> Result<(), RunError> {
    debug_assert!(!request.output.as_os_str().is_empty());
    debug_assert!(!request.store_dir.as_os_str().is_empty());
    let is_store_present = bootstrap_operation::capability(
        mantle_application_contract::bootstrap_effects::BootstrapEffect::ReadInput,
        || Ok::<_, RunError>(request.store_dir.exists()),
    )?;
    if !is_store_present {
        return Err(RunError::Internal(format!(
            "store directory {} does not exist.\nCreate it with: sudo mkdir -p {0} && sudo chown $USER {0}",
            request.store_dir.display()
        )));
    }

    let source_fetch_plan = if request.offline_source_preflight {
        let provider_url = bootstrap_operation::capability(
            mantle_application_contract::bootstrap_effects::BootstrapEffect::ReadInput,
            bootstrap::fetch_seed_provider_raw_url,
        )?;
        let plan = bootstrap_operation::capability(
            mantle_application_contract::bootstrap_effects::BootstrapEffect::ReadInput,
            || source_bundle::bootstrap_legacy_seed_fetch_override_plan(request.state_dir, &provider_url),
        )?;
        eprintln!(
            "  offline bootstrap source profile ready: records={} source_state_blake3={}",
            plan.report.record_count, plan.report.source_state_blake3
        );
        Some(plan)
    } else {
        None
    };
    let source_fetch_overrides = source_fetch_plan.as_ref().map(|plan| plan.overrides.clone()).unwrap_or_default();
    let rt = tokio::runtime::Runtime::new().map_err(|e| RunError::Internal(format!("tokio runtime: {e}")))?;
    let result = rt.block_on(bootstrap::bootstrap_fetch(bootstrap::BootstrapSeedFetchRequest {
        store_dir: request.store_dir,
        state_dir: request.state_dir,
        backend: request.backend,
        output: request.output,
        is_verbose: request.verbose,
        source_fetch_overrides,
    }));
    drop(source_fetch_plan);
    result
}

fn cmd_bootstrap(output: &std::path::Path, packages: &[String]) -> Result<(), RunError> {
    bootstrap_operation::resolve_packages(output, packages)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn failure_observability_records_bounded_rejections_when_log_shell_is_unavailable() {
        const TEST_FENCE_GENERATION: u64 = 1;
        let temp = tempfile::tempdir().unwrap();
        let mut coordinator = remote_build::RemoteCoordinatorState::default();
        let attempt = remote_build::RemoteProductionAttemptBinding {
            job_id: crunch_remote_core::attempt::RemoteJobId::new("failure-observability-job").unwrap(),
            attempt_id: crunch_remote_core::attempt::RemoteAttemptId::new("failure-observability-attempt").unwrap(),
            fence_generation: crunch_remote_core::attempt::RemoteFenceGeneration::new(TEST_FENCE_GENERATION).unwrap(),
        };
        let export_config = remote_telemetry_export::RemoteTelemetryExportConfig::default();
        let telemetry_policy = crunch_build::distributed::RemoteTelemetryPolicy::default();
        let mut telemetry = crunch_build::distributed::RemoteTelemetryBuffer::default();

        let outcomes = [
            remote_build::RemoteProductionTelemetryFact::ExecutionFailed,
            remote_build::RemoteProductionTelemetryFact::OutputRejected,
        ]
        .into_iter()
        .map(|fact| {
            record_remote_failure_observability(RemoteFailureObservabilityInput {
                export_config: &export_config,
                telemetry_policy,
                state_dir: temp.path(),
                coordinator: &mut coordinator,
                attempt: &attempt,
                telemetry: &mut telemetry,
                fact,
                debug_context: None,
            })
        })
        .collect::<Vec<_>>();

        assert_eq!(telemetry.events.len(), 2);
        assert_eq!(telemetry.events[0].reason, crunch_build::distributed::RemoteTelemetryReasonClass::ExecutionFailed);
        assert_eq!(telemetry.events[1].reason, crunch_build::distributed::RemoteTelemetryReasonClass::OutputRejected);
        assert!(outcomes.iter().all(|outcome| outcome.immutable_log.is_err()));
        assert_eq!(outcomes[0].exporters.events_received, 1);
        assert_eq!(outcomes[1].exporters.events_received, 2);
        assert!(coordinator.jobs.is_empty());
        assert_eq!(
            remote_protocol_failure_fact("remote-production-input-transfer-interrupted-after-checkpoint"),
            remote_build::RemoteProductionTelemetryFact::TransferCutoff { accepted: false }
        );
        assert_eq!(
            remote_protocol_failure_fact("remote-production-transfer-interrupted-after-checkpoint"),
            remote_build::RemoteProductionTelemetryFact::TransferCutoff { accepted: false }
        );
        assert_eq!(
            remote_protocol_failure_fact("remote-protocol-frame-invalid"),
            remote_build::RemoteProductionTelemetryFact::ExecutionFailed
        );
        assert_eq!(
            remote_protocol_failure_fact(
                crunch_remote_core::attempt::RemoteAttemptReasonCode::StaleReportRejected.as_str()
            ),
            remote_build::RemoteProductionTelemetryFact::StaleFenceRejected
        );
    }

    const TEST_REMOTE_TRANSFERRED_BYTES: u64 = 11;
    const TEST_REMOTE_REUSED_BYTES: u64 = 0;
    const TEST_REMOTE_STATUS_CONCURRENCY: u32 = 2;
    const TEST_REMOTE_STATUS_CONCURRENCY_TEXT: &str = "2";
    const TEST_REMOTE_TICKET_FD: i32 = 9;
    const TEST_REMOTE_TICKET_FD_TEXT: &str = "9";
    fn parse_args_with_cli_test_stack(args: Vec<&'static str>) -> Result<Args, clap::Error> {
        crate::command_input::test_support::parse_args_on_cli_test_stack(args)
    }

    fn args_with_store_prefix(store_prefix: &str, nix_compat: bool) -> Args {
        Args {
            verbose: false,
            log_level: None,
            json: false,
            store: PathBuf::from("/nix/store"),
            store_prefix: store_prefix.to_string(),
            nix_compat,
            state_dir: None,
            remote_binding_config: None,
            store_backend: crunch_store::StoreBackend::Snix,
            base_stores: Vec::new(),
            command: Command::Doctor {
                profile: DoctorProfile::Build,
                readiness_socket: None,
                repair: false,
            },
        }
    }

    fn remote_client_report_fixture() -> remote_build::RemoteClientBuildReport {
        let telemetry = crunch_build::distributed::RemoteTelemetryBuffer::default();
        let trace_context = remote_trace_context::accept_remote_trace_context(false, None, None).1;
        let priority =
            remote_build::plan_remote_root_priority(&crunch_build::scheduling::SchedulingPolicy::default(), &[
                remote_build::RemoteRootPriorityCandidate {
                    input_index: 0,
                    root_identity_blake3: blake3::hash(b"root").to_hex().to_string(),
                },
            ])
            .unwrap();
        let observability = remote_build::RemoteAttemptObservabilityReport {
            events: Vec::new(),
            health: remote_build::RemoteAttemptObservabilityHealth {
                telemetry: remote_build::remote_telemetry_buffer_health(&telemetry),
                exporters: remote_telemetry_export::export_remote_telemetry(
                    &remote_telemetry_export::RemoteTelemetryExportConfig::default(),
                    &[],
                ),
                trace_context,
                immutable_log: remote_build::remote_observability_adapter_health(
                    remote_telemetry_export::RemoteTelemetryAdapterStatus::Disabled,
                    "remote-observability-log-not-requested",
                ),
                non_claim: remote_build::REMOTE_OBSERVABILITY_NON_CLAIM.to_string(),
            },
            immutable_log: None,
        };
        remote_build::RemoteClientBuildReport {
            schema: REMOTE_CLIENT_BUILD_REPORT_SCHEMA.to_string(),
            builder: "builder-1".to_string(),
            store_prefix: "/mantle/store".to_string(),
            priority_decisions: vec![priority.evidence],
            imported: vec![remote_build::RemoteClientImportedBuild {
                label: "root".to_string(),
                request_id: "request-1".to_string(),
                imported: remote_build::RemoteOutputImportReport {
                    request_id: "request-1".to_string(),
                    store_prefix: "/mantle/store".to_string(),
                    outputs: vec![remote_build::RemoteImportedOutput {
                        name: "out".to_string(),
                        logical_path: "/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-fixture".to_string(),
                        path_info_signing_key_id: "builder-key".to_string(),
                        artifact_attestation_digest_blake3: blake3::hash(b"artifact").to_hex().to_string(),
                        artifact_attestation_path: "/tmp/remote-state/attestations/artifacts/out.json".to_string(),
                    }],
                    transfer: remote_build::RemoteTransferReport {
                        mode: remote_build::RemoteTransferMode::Full,
                        mode_label: "full".to_string(),
                        transferred_bytes: TEST_REMOTE_TRANSFERRED_BYTES,
                        reused_bytes: TEST_REMOTE_REUSED_BYTES,
                        fallback_reason: Some("delta-transfer-failed".to_string()),
                        verified_builder_key: "builder-key".to_string(),
                    },
                },
                observability,
            }],
        }
    }

    #[test]
    fn default_store_prefix_is_mantle() {
        let args = parse_args_with_cli_test_stack(Vec::from(["mantle", "doctor"])).expect("CLI parser test");
        assert_eq!(resolve_store_prefix(&args), "/mantle/store");
    }

    #[test]
    fn store_backend_is_explicitly_selectable_and_unknown_names_fail_to_parse() {
        let default = parse_args_with_cli_test_stack(Vec::from(["mantle", "store", "list"])).unwrap();
        assert_eq!(default.store_backend, crunch_store::StoreBackend::Snix);
        let casita =
            parse_args_with_cli_test_stack(Vec::from(["mantle", "--store-backend", "casita", "store", "list"]))
                .unwrap();
        assert_eq!(casita.store_backend, crunch_store::StoreBackend::Casita);
        assert!(
            parse_args_with_cli_test_stack(Vec::from(["mantle", "--store-backend", "tape", "store", "list",])).is_err()
        );
    }

    #[tokio::test]
    async fn pathinfo_action_result_reopens_without_rust_cache_dependency() {
        use snix_store::nar::NarCalculationService;
        use tokio::io::AsyncWriteExt;

        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("unopened-state");
        let store = root.path().join("unopened-store");
        let context = RunContext {
            store: store.clone(),
            resolved_state_dir: state.clone(),
            resolved_log_dir: state.join("logs"),
            store_prefix: "/nix/store".to_string(),
            store_backend: crunch_store::StoreBackend::Snix,
            remote_binding_config: None,
            remote_endpoint_admission: None,
            verbose: false,
            json: false,
            base_state_dirs: Vec::new(),
        };

        let config = || {
            crunch_store::StoreConfig::new(
                context.store_backend,
                context.resolved_state_dir.clone(),
                context.store.clone(),
                context.store_prefix.clone(),
            )
        };
        let selected_store = crunch_store::StoreHandle::open(config()).await.unwrap();
        let content = b"PathInfo-backed action result survives process reopen";
        let mut writer = selected_store.blob_service().open_write().await;
        writer.write_all(content).await.unwrap();
        let digest = writer.close().await.unwrap();
        let node = snix_castore::Node::File {
            digest,
            size: content.len() as u64,
            executable: false,
        };
        let (nar_size, nar_sha256) =
            snix_store::nar::SimpleRenderer::new(selected_store.blob_service(), selected_store.directory_service())
                .calculate_nar(&node)
                .await
                .unwrap();
        let store_path =
            nix_compat::store_path::StorePath::from_name_and_digest_fixed("no-rust-cache-output", [41_u8; 20]).unwrap();
        let raw_key = ed25519_dalek::SigningKey::from_bytes(&[43_u8; 32]);
        let verifying_key =
            nix_compat::narinfo::VerifyingKey::new("no-rust-cache-output".to_string(), raw_key.verifying_key());
        let signing_key = nix_compat::narinfo::SigningKey::new("no-rust-cache-output".to_string(), raw_key);
        let mut path_info = snix_store::pathinfoservice::PathInfo {
            store_path: store_path.clone(),
            node,
            references: vec![],
            nar_size,
            nar_sha256,
            signatures: vec![],
            deriver: None,
            ca: None,
        };
        let path_ref = path_info.store_path.as_ref();
        let refs: Vec<nix_compat::store_path::StorePathRef> =
            path_info.references.iter().map(|reference| reference.as_ref()).collect();
        let fingerprint = nix_compat::narinfo::fingerprint_with_store_dir(
            &path_ref,
            &path_info.nar_sha256,
            path_info.nar_size,
            refs.iter(),
            &context.store_prefix,
        );
        path_info.signatures.push(signing_key.sign(fingerprint.as_bytes()).to_owned());
        selected_store.pathinfo_service().put(path_info.clone()).await.unwrap();

        let to_ref = |prefix: &str, bytes: &[u8]| format!("{prefix}{}", blake3::hash(bytes).to_hex());
        let object_ref =
            to_ref(crunch_action_result_core::OBJECT_REF_PREFIX, &serde_json::to_vec(&path_info.node).unwrap());
        let reference_scan_ref = to_ref(
            crunch_action_result_core::REFERENCE_SCAN_REF_PREFIX,
            &serde_json::to_vec(&serde_json::json!({
                "schema": "mantle-action-result-reference-scan-v1",
                "output_name": "out",
                "object_ref": object_ref,
                "references": path_info.references,
                "status": "accepted",
            }))
            .unwrap(),
        );
        let record =
            crunch_action_result_core::canonical_action_result(crunch_action_result_core::ActionResultRecordInput {
                action_ref: to_ref(crunch_action_result_core::ACTION_REF_PREFIX, content),
                outputs: vec![crunch_action_result_core::ActionResultOutput {
                    name: "out".to_string(),
                    object_ref,
                    store_path: store_path.to_absolute_path_with_prefix(&context.store_prefix),
                    path_info_ref: to_ref(
                        crunch_action_result_core::PATH_INFO_REF_PREFIX,
                        &serde_json::to_vec(&path_info).unwrap(),
                    ),
                }],
                action_receipt_ref: to_ref(crunch_action_result_core::ACTION_RECEIPT_REF_PREFIX, content),
                reference_scan_refs: vec![reference_scan_ref],
                sandbox_policy_ref: to_ref(crunch_action_result_core::SANDBOX_POLICY_REF_PREFIX, b"offline"),
                network_policy_ref: to_ref(crunch_action_result_core::NETWORK_POLICY_REF_PREFIX, b"none"),
                producer_identity: "no-rust-cache-output".to_string(),
                producer_policy_ref: to_ref(crunch_action_result_core::PRODUCER_POLICY_REF_PREFIX, b"local"),
                signature_refs: vec![to_ref(
                    crunch_action_result_core::SIGNATURE_REF_PREFIX,
                    path_info.signatures[0].to_string().as_bytes(),
                )],
                publication_policy_ref: to_ref(crunch_action_result_core::PUBLICATION_POLICY_REF_PREFIX, b"local"),
                non_claims: vec![
                    "ca-mapping-presence-is-not-output-trust".to_string(),
                    "executor-correctness".to_string(),
                    "index-presence-is-not-output-trust".to_string(),
                ],
            })
            .unwrap();
        let record_signature = signing_key.sign(record.result_ref.as_bytes()).to_string();
        let signed = crunch_action_result_core::SignedActionResultRecord {
            record,
            record_signatures: vec![crunch_action_result_core::DetachedRecordSignature {
                key_name: "no-rust-cache-output".to_string(),
                signature: record_signature,
            }],
        };
        let action_results = selected_store.into_builder_store_parts().action_results;
        let publication = action_results.publish_local(&signed).await.unwrap();
        assert_eq!(publication[0].record_status, crunch_store::ActionResultPublicationStatus::Published);
        assert_eq!(publication[0].index_status, crunch_store::ActionResultPublicationStatus::Published);
        drop(action_results);

        let reopened = crunch_store::StoreHandle::open(config()).await.unwrap();
        let action_results = reopened.into_builder_store_parts().action_results;
        let discovery = action_results.discover(&signed.record.action_ref).await;
        assert!(discovery.diagnostics.is_empty(), "{:?}", discovery.diagnostics);
        let discovered = discovery
            .lookups
            .iter()
            .flat_map(|lookup| &lookup.records)
            .find(|candidate| candidate.record.result_ref == signed.record.result_ref)
            .expect("published action record must remain discoverable after reopening the selected store");
        let detached = &discovered.record_signatures[0];
        let signature = nix_compat::narinfo::Signature::<String>::parse(&detached.signature).unwrap();
        assert_eq!(detached.key_name, "no-rust-cache-output");
        assert!(verifying_key.verify(&discovered.record.result_ref, &signature.as_ref()));
        let probe = action_results.probe_outputs(&discovered.record).await.unwrap();
        assert_eq!(probe.outputs.get("out"), Some(&path_info));
        assert_eq!(probe.reused_nar_bytes, nar_size);
        assert_eq!(probe.transferred_nar_bytes, 0);
        drop(action_results);

        let mut reopened = crunch_store::StoreHandle::open(config()).await.unwrap();
        assert_eq!(reopened.export_cached_path_info(&store_path).await.unwrap(), Some(path_info));
        assert_eq!(fs::read(store.join(store_path.to_string())).unwrap(), content);
    }

    #[test]
    fn local_remote_builder_child_uses_selected_backend_for_worker_identity_preflight() {
        let root = tempfile::tempdir().unwrap();
        let ctx = RunContext {
            store: root.path().join("coordinator-store"),
            resolved_state_dir: root.path().join("coordinator-state"),
            resolved_log_dir: root.path().join("coordinator-state/logs"),
            store_prefix: "/mantle/store".to_string(),
            store_backend: crunch_store::StoreBackend::Casita,
            remote_binding_config: None,
            remote_endpoint_admission: None,
            verbose: false,
            json: false,
            base_state_dirs: Vec::new(),
        };
        let worker_state = local_remote_worker_root(&ctx, "builder-1").join("state");
        let worker_store = local_remote_worker_root(&ctx, "builder-1").join("store");
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(crunch_store::StoreHandle::open(crunch_store::StoreConfig::new(
                crunch_store::StoreBackend::Snix,
                worker_state.clone(),
                worker_store,
                ctx.store_prefix.clone(),
            )))
            .unwrap();
        let identity_path = worker_state.join("store-identity.json");
        let identity_before = fs::read(&identity_path).unwrap();
        let state_entries_before = fs::read_dir(&worker_state).unwrap().count();
        let secret_request = remote_service_secrets::RemoteServiceSecretRequest {
            manifest_path: root.path().join("missing-secretspec.toml"),
            profile: "bootstrap".to_string(),
            provider: "systemd".to_string(),
        };
        let (_, child_args) = remote_stdio_builder_command("builder-1", None, &[], &secret_request, &ctx).unwrap();
        let argv = std::iter::once(OsString::from("mantle"))
            .chain(child_args.into_iter().map(OsString::from))
            .collect::<Vec<_>>();
        let parsed = std::thread::Builder::new()
            .stack_size(crate::command_input::test_support::CLI_PARSE_TEST_STACK_BYTES)
            .spawn(move || Args::try_parse_from(argv))
            .unwrap()
            .join()
            .unwrap()
            .unwrap();
        let error = crunch_store::StoreConfig::preflight_backend_identity_for(
            parsed.store_backend,
            &worker_state,
            &ctx.store_prefix,
            &[],
            None,
        )
        .unwrap_err();
        assert!(error.to_string().contains("store-backend-mismatch: requested casita, state declares snix"));
        assert_eq!(fs::read(&identity_path).unwrap(), identity_before);
        assert_eq!(fs::read_dir(&worker_state).unwrap().count(), state_entries_before);
        assert!(!secret_request.manifest_path.exists());
    }

    #[test]
    fn undeclared_cli_capabilities_fail_before_state_access() {
        let base =
            parse_args_with_cli_test_stack(vec!["mantle", "--base-store", "/unopened/base", "store", "list"]).unwrap();
        let mut profile = base.store_backend.profile();
        profile.overlay_composition = false;
        assert!(
            preflight_store_cli_capabilities(&base, profile)
                .unwrap_err()
                .to_string()
                .contains("snix-overlay-unsupported")
        );
        assert!(preflight_store_cli_capabilities(&base, base.store_backend.profile()).is_ok());

        let nario = parse_args_with_cli_test_stack(vec![
            "mantle",
            "--store-backend",
            "casita",
            "store",
            "archive",
            "import",
            "--format",
            "nario-v2",
            "--from",
            "/unopened/archive",
        ])
        .unwrap();
        let mut profile = nario.store_backend.profile();
        profile.atomic_batch_import = false;
        assert!(
            preflight_store_cli_capabilities(&nario, profile)
                .unwrap_err()
                .to_string()
                .contains("casita-atomic-batch-import-unsupported")
        );

        let rust = parse_args_with_cli_test_stack(vec![
            "mantle",
            "rust-cache",
            "serve",
            "--policy",
            "/unopened/policy",
            "--receipt-dir",
            "/unopened/receipts",
            "--once",
        ])
        .unwrap();
        let mut profile = rust.store_backend.profile();
        profile.rust_unit_cache = false;
        assert!(
            preflight_store_cli_capabilities(&rust, profile)
                .unwrap_err()
                .to_string()
                .contains("snix-rust-cache-unsupported")
        );

        let rust_plan = parse_args_with_cli_test_stack(vec![
            "mantle",
            "rust-plan",
            "--execute-first-supported-unit",
            "--local-rust-cache",
            "read",
        ])
        .unwrap();
        let mut profile = rust_plan.store_backend.profile();
        profile.rust_unit_cache = false;
        assert!(
            preflight_store_cli_capabilities(&rust_plan, profile)
                .unwrap_err()
                .to_string()
                .contains("snix-rust-cache-unsupported")
        );

        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("operator-state");
        let output = root.path().join("unopened-output");
        fs::create_dir(&state).unwrap();
        let marker = state.join("keep");
        fs::write(&marker, b"operator-owned").unwrap();
        for (argv, expected_execute) in [
            (
                vec![
                    "mantle",
                    "store",
                    "repair-final-nar",
                    "/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-test",
                ],
                false,
            ),
            (
                vec![
                    "mantle",
                    "store",
                    "repair-final-nar",
                    "/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-test",
                    "--execute",
                ],
                true,
            ),
        ] {
            let mut repair = parse_args_with_cli_test_stack(argv).unwrap();
            assert!(matches!(
                &repair.command,
                Command::Store {
                    action: StoreAction::RepairFinalNar { execute, .. }
                } if *execute == expected_execute
            ));
            repair.state_dir = Some(state.clone());
            repair.store = output.clone();
            let mut profile = repair.store_backend.profile();
            profile.core = &[];
            assert!(
                preflight_store_cli_capabilities(&repair, profile)
                    .unwrap_err()
                    .to_string()
                    .contains("snix-repair-final-nar-unsupported")
            );
            assert_eq!(fs::read(&marker).unwrap(), b"operator-owned");
            assert_eq!(fs::read_dir(&state).unwrap().count(), 1);
            assert!(!output.exists());
        }

        let unsigned = parse_args_with_cli_test_stack(vec!["mantle", "store", "verify", "--trust-unsigned"]).unwrap();
        let mut profile = unsigned.store_backend.profile();
        profile.unsigned_admission = false;
        assert!(
            preflight_store_cli_capabilities(&unsigned, profile)
                .unwrap_err()
                .to_string()
                .contains("snix-trust-unsigned-unsupported")
        );
    }

    #[test]
    fn rust_cache_serve_cli_binds_global_store_and_state() {
        let args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "--store",
            "/tmp/mantle-store",
            "--state-dir",
            "/tmp/mantle-state",
            "rust-cache",
            "serve",
            "--policy",
            "/tmp/policy.json",
            "--receipt-dir",
            "/tmp/receipts",
            "--once",
        ]))
        .expect("rust-cache serve CLI should parse");
        assert_eq!(args.store, PathBuf::from("/tmp/mantle-store"));
        assert_eq!(args.state_dir, Some(PathBuf::from("/tmp/mantle-state")));
        assert!(matches!(
            args.command,
            Command::RustCache {
                action: RustCacheAction::Serve {
                    policy,
                    receipt_dir,
                    once: true,
                },
            } if policy.as_path() == Path::new("/tmp/policy.json")
                && receipt_dir.as_path() == Path::new("/tmp/receipts")
        ));
    }

    #[test]
    fn rust_cache_serve_cli_requires_policy_and_receipt_directory() {
        let error = parse_args_with_cli_test_stack(Vec::from(["mantle", "rust-cache", "serve"]))
            .expect_err("rust-cache serve must reject missing required paths");
        assert_eq!(error.kind(), clap::error::ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn rust_cache_cas_serve_cli_parses_bind_and_store() {
        let args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "rust-cache",
            "cas-serve",
            "--bind",
            "100.64.0.1:7780",
            "--store",
            "/tmp/mantle-cas",
        ]))
        .expect("rust-cache cas-serve CLI should parse");
        assert!(matches!(
            args.command,
            Command::RustCache {
                action: RustCacheAction::CasServe { bind, store, .. },
            } if bind.to_string() == "100.64.0.1:7780"
                && store.as_path() == Path::new("/tmp/mantle-cas")
        ));
    }

    #[test]
    fn rust_cache_cas_serve_cli_requires_bind_and_store() {
        let error = parse_args_with_cli_test_stack(Vec::from(["mantle", "rust-cache", "cas-serve"]))
            .expect_err("rust-cache cas-serve must reject missing required arguments");
        assert_eq!(error.kind(), clap::error::ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn rust_cache_cas_fetch_cli_parses_all_flags() {
        const DIGEST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "rust-cache",
            "cas-fetch",
            "--peers",
            "/etc/mantle/peers.json",
            "--host",
            "aspen3",
            "--object",
            DIGEST,
            "--out",
            "/tmp/fetched.bin",
            "--capability",
            "rust-cache",
        ]))
        .expect("rust-cache cas-fetch CLI should parse");
        assert!(matches!(
            args.command,
            Command::RustCache {
                action: RustCacheAction::CasFetch {
                    peers,
                    host,
                    object,
                    out,
                    capability,
                },
            } if peers.as_path() == Path::new("/etc/mantle/peers.json")
                && host == "aspen3"
                && object == DIGEST
                && out.as_path() == Path::new("/tmp/fetched.bin")
                && capability.as_deref() == Some("rust-cache")
        ));
    }

    #[test]
    fn rust_cache_cas_fetch_cli_requires_mandatory_arguments() {
        let error = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "rust-cache",
            "cas-fetch",
            "--peers",
            "/etc/mantle/peers.json",
        ]))
        .expect_err("rust-cache cas-fetch must reject missing required arguments");
        assert_eq!(error.kind(), clap::error::ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn rust_cache_cas_push_cli_parses_all_flags_and_rejects_missing_required() {
        let args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "rust-cache",
            "cas-push",
            "--peers",
            "/etc/mantle/peers.json",
            "--host",
            "aspen2",
            "--file",
            "/tmp/object.bin",
            "--peer",
            "britton-desktop",
            "--capability",
            "rust-cache",
        ]))
        .expect("rust-cache cas-push CLI should parse");
        assert!(matches!(
            args.command,
            Command::RustCache {
                action: RustCacheAction::CasPush {
                    peers,
                    host,
                    file,
                    peer,
                    capability,
                },
            } if peers.as_path() == Path::new("/etc/mantle/peers.json")
                && host == "aspen2"
                && file.as_path() == Path::new("/tmp/object.bin")
                && peer.as_deref() == Some("britton-desktop")
                && capability.as_deref() == Some("rust-cache")
        ));

        let error = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "rust-cache",
            "cas-push",
            "--peers",
            "/etc/mantle/peers.json",
        ]))
        .expect_err("rust-cache cas-push must reject missing required arguments");
        assert_eq!(error.kind(), clap::error::ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn rust_cache_cas_push_and_pull_store_cli_parse_direct_iroh_and_manifest_modes() {
        let iroh_uri = "iroh://0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef@192.168.1.252:7781";
        let object_hex = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let store_path = "/nix/store/00000000000000000000000000000000-hello";

        let push_args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "--nix-compat",
            "rust-cache",
            "cas-push-store",
            "--to",
            iroh_uri,
            store_path,
        ]))
        .expect("rust-cache cas-push-store --to should parse");
        assert!(matches!(
            push_args.command,
            Command::RustCache {
                action: RustCacheAction::CasPushStore {
                    to,
                    peers: None,
                    host: None,
                    trust_unsigned: false,
                    paths,
                    ..
                },
            } if to.as_deref() == Some(iroh_uri) && paths == vec![store_path.to_string()]
        ));

        let pull_args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "--nix-compat",
            "rust-cache",
            "cas-pull-store",
            "--from",
            iroh_uri,
            "--object",
            object_hex,
            "--trusted-public-keys",
            "test-key:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
        ]))
        .expect("rust-cache cas-pull-store --from should parse");
        assert!(matches!(
            pull_args.command,
            Command::RustCache {
                action: RustCacheAction::CasPullStore {
                    from,
                    peers: None,
                    host: None,
                    object,
                    trusted_public_keys,
                    trust_unsigned: false,
                    no_materialize: false,
                    ..
                },
            } if from.as_deref() == Some(iroh_uri)
                && object == object_hex
                && trusted_public_keys == vec!["test-key:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".to_string()]
        ));

        let conflict = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "rust-cache",
            "cas-pull-store",
            "--from",
            iroh_uri,
            "--peers",
            "/etc/mantle/peers.json",
            "--host",
            "aspen2",
            "--object",
            object_hex,
        ]))
        .expect_err("combining --from and --peers must fail closed");
        assert_eq!(conflict.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn store_pull_closure_accepts_global_remote_binding_config_before_or_after_subcommand() {
        let path = "/nix/store/00000000000000000000000000000000-hello";
        for argv in [
            Vec::from([
                "mantle",
                "--nix-compat",
                "--remote-binding-config",
                "/etc/mantle/remote-bindings.json",
                "store",
                "pull",
                "--closure",
                "--from",
                "https://cache.nixos.org",
                "--trusted-public-keys",
                "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=",
                path,
            ]),
            Vec::from([
                "mantle",
                "--nix-compat",
                "store",
                "pull",
                "--closure",
                "--from",
                "http://192.168.1.239:5000",
                "--trusted-public-keys",
                "harmonia-lan-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=",
                "--remote-binding-config",
                "/etc/mantle/remote-bindings.json",
                path,
            ]),
        ] {
            let args = parse_args_with_cli_test_stack(argv).expect("store pull CLI should parse");
            assert!(args.nix_compat);
            assert_eq!(args.remote_binding_config.as_deref(), Some(Path::new("/etc/mantle/remote-bindings.json")));
            assert!(matches!(args.command, Command::Store {
                action: StoreAction::Pull { closure: true, .. },
            }));
        }
    }

    #[test]
    fn explicit_legacy_crunch_store_prefix_is_preserved() {
        let args = args_with_store_prefix("/crunch/store", false);
        assert_eq!(resolve_store_prefix(&args), "/crunch/store");
    }

    #[test]
    fn nix_compat_overrides_store_prefix_to_nix_store() {
        let args = args_with_store_prefix("/mantle/store", true);
        assert_eq!(resolve_store_prefix(&args), "/nix/store");
    }

    #[test]
    fn hermeticity_mode_selector_covers_all_modes() {
        assert_eq!(
            select_hermeticity_mode(HermeticitySelection {
                strict_hermetic: false,
                impure: false,
            })
            .unwrap(),
            crunch_pipeline::HermeticityMode::Practical
        );
        assert_eq!(
            select_hermeticity_mode(HermeticitySelection {
                strict_hermetic: true,
                impure: false,
            })
            .unwrap(),
            crunch_pipeline::HermeticityMode::Strict
        );
        assert_eq!(
            select_hermeticity_mode(HermeticitySelection {
                strict_hermetic: false,
                impure: true,
            })
            .unwrap(),
            crunch_pipeline::HermeticityMode::Impure
        );
        let err = select_hermeticity_mode(HermeticitySelection {
            strict_hermetic: true,
            impure: true,
        })
        .unwrap_err()
        .to_string();
        assert!(err.contains("--strict-hermetic and --impure are mutually exclusive"));
    }

    #[test]
    fn build_cli_rejects_strict_hermetic_with_impure() {
        let err =
            parse_args_with_cli_test_stack(Vec::from(["mantle", "build", "demo.ncl", "--strict-hermetic", "--impure"]))
                .unwrap_err();
        assert!(err.to_string().contains("cannot be used with"));
    }

    #[test]
    fn rust_plan_cache_requires_execution_but_off_allows_printing() {
        assert!(validate_rust_local_cache_mode(RustLocalCacheMode::Off, RustPlanExecutionMode::PrintOnly).is_ok());
        assert!(
            validate_rust_local_cache_mode(RustLocalCacheMode::Read, RustPlanExecutionMode::FirstSupported).is_ok()
        );
        let error = validate_rust_local_cache_mode(RustLocalCacheMode::ReadWrite, RustPlanExecutionMode::PrintOnly)
            .unwrap_err()
            .to_string();
        assert!(error.contains("requires a Rust unit execution mode"));
    }

    #[test]
    fn shared_rust_cache_requires_local_execution_and_explicit_trust() {
        let empty = Vec::<String>::new();
        let enabled_without_local = RustSharedCacheCliInput {
            mode: RustSharedCacheMode::Read,
            sources: &["/tmp/shared".to_string()],
            publish_target: None,
            trusted_keys: &["builder:key".to_string()],
            producer_policies: &["policy-v1".to_string()],
            signing_key: None,
            offline: false,
        };
        let error = validate_rust_shared_cache_cli_input(
            &enabled_without_local,
            RustLocalCacheMode::Off,
            RustPlanExecutionMode::FirstSupported,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("requires --local-rust-cache"));

        let missing_trust = RustSharedCacheCliInput {
            mode: RustSharedCacheMode::Read,
            sources: &["/tmp/shared".to_string()],
            publish_target: None,
            trusted_keys: &empty,
            producer_policies: &empty,
            signing_key: None,
            offline: false,
        };
        let error = validate_rust_shared_cache_cli_input(
            &missing_trust,
            RustLocalCacheMode::Read,
            RustPlanExecutionMode::FirstSupported,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("trusted key"));
    }

    #[test]
    fn rust_plan_cli_cache_is_explicit_and_defaults_off() {
        let default = parse_args_with_cli_test_stack(Vec::from(["mantle", "rust-plan"]))
            .expect("default rust-plan CLI should parse");
        let Command::RustPlan {
            local_rust_cache,
            shared_rust_cache,
            ..
        } = default.command
        else {
            panic!("rust-plan command should parse");
        };
        assert_eq!(local_rust_cache, RustLocalCacheMode::Off);
        assert_eq!(shared_rust_cache, RustSharedCacheMode::Off);

        let enabled = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "rust-plan",
            "--execute-first-supported-unit",
            "--local-rust-cache",
            "read-write",
        ]))
        .expect("explicit rust-plan cache CLI should parse");
        let Command::RustPlan { local_rust_cache, .. } = enabled.command else {
            panic!("rust-plan command should parse");
        };
        assert_eq!(local_rust_cache, RustLocalCacheMode::ReadWrite);

        let shared = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "rust-plan",
            "--execute-first-supported-unit",
            "--local-rust-cache",
            "read",
            "--shared-rust-cache",
            "read",
            "--shared-rust-cache-source",
            "/tmp/shared-rust",
            "--shared-rust-cache-trusted-key",
            "builder-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=",
            "--shared-rust-cache-producer-policy",
            "builder-policy-v1",
            "--shared-rust-cache-offline",
        ]))
        .expect("shared rust-plan cache CLI should parse");
        let Command::RustPlan {
            shared_rust_cache,
            shared_rust_cache_sources,
            shared_rust_cache_offline,
            ..
        } = shared.command
        else {
            panic!("rust-plan command should parse");
        };
        assert_eq!(shared_rust_cache, RustSharedCacheMode::Read);
        assert_eq!(shared_rust_cache_sources, ["/tmp/shared-rust"]);
        assert!(shared_rust_cache_offline);
    }

    #[test]
    fn build_cli_project_selector_is_not_implicit_rust_plan() {
        let args = parse_args_with_cli_test_stack(Vec::from(["mantle", "build", ".#app"])).expect("CLI parser test");
        assert!(matches!(args.command, Command::Build { .. }));
        assert!(!matches!(args.command, Command::RustPlan { .. }));
    }

    #[test]
    fn build_cli_interchange_dir_flag_parses() {
        let args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "build",
            "demo.ncl",
            "--interchange-dir",
            "/tmp/mantle-interchange",
        ]))
        .expect("CLI parser test");
        let Command::Build { interchange_dir, .. } = args.command else {
            panic!("expected build command");
        };
        assert_eq!(interchange_dir, Some(PathBuf::from("/tmp/mantle-interchange")));
    }

    #[test]
    fn build_cli_interchange_dir_defaults_to_none() {
        let args = parse_args_with_cli_test_stack(Vec::from(["mantle", "build", "demo.ncl"])).expect("CLI parser test");
        let Command::Build { interchange_dir, .. } = args.command else {
            panic!("expected build command");
        };
        assert_eq!(interchange_dir, None);
    }

    #[test]
    fn receipt_bundle_cli_accepts_trusted_public_key_flags() {
        const TEST_KEY_A: &str = "cache.example.com-1:tLAEn+EeaBUJYqEpTd2yeerr7Ic6+0vWe+aXL/vYUpE=";
        const TEST_KEY_B: &str = "cache.example.com-2:tLAEn+EeaBUJYqEpTd2yeerr7Ic6+0vWe+aXL/vYUpE=";
        let export = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "receipt",
            "bundle",
            "export",
            "--output",
            "/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-demo",
            "--to",
            "/tmp/receipt.json",
            "--trusted-public-key",
            TEST_KEY_A,
            "--trusted-public-key",
            TEST_KEY_B,
        ]))
        .expect("CLI parser test");
        let Command::Receipt {
            action:
                ReceiptAction::Bundle {
                    action:
                        ReceiptBundleAction::Export {
                            trusted_public_keys, ..
                        },
                },
        } = export.command
        else {
            panic!("expected receipt bundle export command");
        };
        assert_eq!(trusted_public_keys, vec![TEST_KEY_A.to_string(), TEST_KEY_B.to_string()]);

        let verify = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "receipt",
            "bundle",
            "verify",
            "--from",
            "/tmp/receipt.json",
            "--output",
            "/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-demo",
            "--policy-hash",
            "policy-v1",
            "--trusted-public-key",
            TEST_KEY_A,
        ]))
        .expect("CLI parser test");
        assert!(matches!(verify.command, Command::Receipt {
            action: ReceiptAction::Bundle {
                action: ReceiptBundleAction::Verify { trusted_public_keys, .. },
            },
        } if trusted_public_keys == vec![TEST_KEY_A.to_string()]));

        let import = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "receipt",
            "bundle",
            "import",
            "--from",
            "/tmp/receipt.json",
            "--output",
            "/mantle/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-demo",
            "--policy-hash",
            "policy-v1",
            "--trusted-public-key",
            TEST_KEY_B,
        ]))
        .expect("CLI parser test");
        assert!(matches!(import.command, Command::Receipt {
            action: ReceiptAction::Bundle {
                action: ReceiptBundleAction::Import { trusted_public_keys, .. },
            },
        } if trusted_public_keys == vec![TEST_KEY_B.to_string()]));
    }

    #[test]
    fn build_cli_accepts_remote_builder_ticket_fd_dispatch_flags() {
        let args = parse_args_with_cli_test_stack(vec![
            "mantle",
            "build",
            "demo.ncl",
            "--builder",
            "builder-1",
            "--ticket-fd",
            TEST_REMOTE_TICKET_FD_TEXT,
            "--builder-program",
            "/bin/remote-builder",
            "--builder-arg",
            "serve",
            "--trusted-builder-key",
            "builder-key",
            "--remote-delta",
        ])
        .expect("remote builder CLI flags parse");
        let Command::Build {
            builder,
            ticket_fd,
            builder_program,
            builder_args,
            trusted_builder_keys,
            remote_delta,
            ..
        } = args.command
        else {
            panic!("expected build command");
        };

        assert_eq!(builder.as_deref(), Some("builder-1"));
        assert_eq!(ticket_fd, Some(TEST_REMOTE_TICKET_FD));
        assert_eq!(builder_program.as_deref(), Some(Path::new("/bin/remote-builder")));
        assert_eq!(builder_args, vec!["serve".to_string()]);
        assert_eq!(trusted_builder_keys, vec!["builder-key".to_string()]);
        assert!(remote_delta);

        let insecure_argv = parse_args_with_cli_test_stack(vec![
            "mantle",
            "build",
            "demo.ncl",
            "--builder",
            "builder-1",
            "--ticket",
            "ticket-1:plaintext",
        ]);
        assert!(insecure_argv.is_err());
    }

    #[test]
    fn build_plan_remote_facts_are_pure_and_redacted() {
        let facts = remote_plan_facts_for_cli(Some("builder-1"), true, &["builder-key".to_string()])
            .expect("remote plan facts construct")
            .expect("remote plan facts present");
        let candidate = realization_routing::remote_builder_candidate_from_facts(&facts);
        let detail = candidate.detail.as_deref().unwrap_or_default();

        assert_eq!(candidate.route, realization_routing::RouteClass::P2pRemoteBuilder);
        assert_eq!(candidate.reason_code, "builder-capability-and-output-trust-match");
        assert!(detail.contains("endpoint=builder-1"));
        assert!(!detail.contains("super-secret"));
        assert!(!detail.contains("ticket-1"));
    }

    #[test]
    fn remote_status_cli_accepts_endpoint_and_concurrency() {
        let args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "remote",
            "status",
            "--endpoint-id",
            "builder-1",
            "--concurrency",
            TEST_REMOTE_STATUS_CONCURRENCY_TEXT,
        ]))
        .expect("CLI parser test");
        let Command::Remote {
            action: RemoteAction::Status {
                endpoint_id,
                concurrency,
            },
        } = args.command
        else {
            panic!("expected remote status command");
        };

        assert_eq!(endpoint_id, "builder-1");
        assert_eq!(concurrency, TEST_REMOTE_STATUS_CONCURRENCY);
    }

    #[test]
    fn remote_client_json_report_uses_build_report_schema_and_substitution_fields() {
        let report = remote_client_report_fixture();
        let json = remote_client_build_json_report(
            &report,
            Path::new("demo.ncl"),
            Path::new("/tmp/remote-store"),
            Path::new("/tmp/remote-state"),
        )
        .expect("remote build JSON report renders");

        assert_eq!(json["schema"], BUILD_JSON_REPORT_SCHEMA);
        assert_eq!(json["ast_grep_structural_evidence"], serde_json::json!([]));
        assert_eq!(json["ast_grep_structural_evidence_diagnostics"], serde_json::json!([]));
        assert_eq!(json["counts"]["succeeded_total"], 1);
        assert_eq!(json["counts"]["cached_total"], 1);
        assert_eq!(json["outcomes"][0]["cached"], true);
        assert_eq!(
            json["outcomes"][0]["outputs"][0]["path"],
            "/tmp/remote-store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-fixture"
        );
        assert_eq!(json["outcomes"][0]["outputs"][0]["substitution"]["mode"], "full");
        assert_eq!(json["outcomes"][0]["outputs"][0]["substitution"]["fallback_reason"], "delta-transfer-failed");
        assert_eq!(
            json["outcomes"][0]["outputs"][0]["artifact_attestation"]["path"],
            "/tmp/remote-state/attestations/artifacts/out.json"
        );
    }

    #[test]
    fn self_build_cli_accepts_impure_mode() {
        let args =
            parse_args_with_cli_test_stack(Vec::from(["mantle", "self-build", "--impure"])).expect("CLI parser test");
        assert!(matches!(args.command, Command::SelfBuild {
            impure: true,
            strict_hermetic: false,
            ..
        }));
    }

    #[test]
    fn source_root_provider_store_name_uses_nix_store_hash_shape() {
        let digest = blake3::hash(b"source-root-provider").to_hex().to_string();
        let name = source_root_provider_store_name(&digest).unwrap();
        let (hash, suffix) = name.split_once('-').unwrap();

        assert_eq!(hash.len(), NIX_BASE32_STORE_HASH_CHARS);
        assert_eq!(suffix, bootstrap_source_root::PROVIDER_NAME);
    }

    #[test]
    fn source_root_provider_store_name_rejects_bad_digest() {
        let err = source_root_provider_store_name("ABC").unwrap_err().to_string();

        assert!(err.contains("source-root provider output digest"));
    }

    #[test]
    fn bootstrap_source_root_provider_reaches_materializer_and_fails_closed_on_patches() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("store");
        fs::create_dir(&store).unwrap();
        let manifest_path = dir.path().join("source-root.json");
        let output = dir.path().join("seed.ncl");
        fs::write(&manifest_path, source_root_manifest_with_patch_json().to_string()).unwrap();

        let err = source_root_provider_flow::materialize_source_root_provider(&output, &manifest_path, &store, false)
            .unwrap_err()
            .to_string();

        assert!(err.contains("source-root provider materialization failed"));
        assert!(err.contains("patch"));
        assert!(err.contains("not implemented") || err.contains("placeholder"));
        assert!(!output.exists());
    }

    #[test]
    fn bootstrap_rust_source_provider_action_parses() {
        let args = parse_args_with_cli_test_stack(vec![
            "mantle",
            "bootstrap",
            "rust-source-provider",
            "--recipe",
            "bootstrap/rust-source.ncl",
            "--output-dir",
            "/tmp/mantle-rust-provider",
        ])
        .unwrap();

        let Command::Bootstrap {
            action:
                Some(BootstrapAction::RustSourceProvider {
                    recipe,
                    route_plan,
                    full_source_admission,
                    full_source_host_tools,
                    full_source_rust_sources,
                    import_dir,
                    smoke,
                    smoke_evidence_dir,
                    output_dir,
                    scratch_dir,
                }),
            ..
        } = args.command
        else {
            panic!("expected rust-source-provider bootstrap action");
        };
        assert_eq!(recipe, PathBuf::from("bootstrap/rust-source.ncl"));
        assert!(route_plan.is_none());
        assert!(full_source_admission.is_none());
        assert!(full_source_host_tools.is_none());
        assert!(full_source_rust_sources.is_none());
        assert!(import_dir.is_none());
        assert!(!smoke);
        assert!(smoke_evidence_dir.is_none());
        assert_eq!(output_dir, PathBuf::from("/tmp/mantle-rust-provider"));
        assert!(scratch_dir.is_none());
    }

    #[test]
    fn bootstrap_rust_source_provider_action_parses_route_plan() {
        let args = parse_args_with_cli_test_stack(vec![
            "mantle",
            "bootstrap",
            "rust-source-provider",
            "--recipe",
            "bootstrap/rust-source.ncl",
            "--route-plan",
            "bootstrap/rust-source-musl-host-plan.ncl",
            "--output-dir",
            "/tmp/mantle-rust-provider",
        ])
        .unwrap();

        let Command::Bootstrap {
            action: Some(BootstrapAction::RustSourceProvider {
                route_plan, output_dir, ..
            }),
            ..
        } = args.command
        else {
            panic!("expected rust-source-provider bootstrap action");
        };
        assert_eq!(route_plan, Some(PathBuf::from("bootstrap/rust-source-musl-host-plan.ncl")));
        assert_eq!(output_dir, PathBuf::from("/tmp/mantle-rust-provider"));
    }

    #[test]
    fn bootstrap_rust_source_provider_action_parses_persistent_scratch() {
        let args = parse_args_with_cli_test_stack(vec![
            "mantle",
            "bootstrap",
            "rust-source-provider",
            "--scratch-dir",
            "/tmp/mantle-rust-provider-work",
            "--output-dir",
            "/tmp/mantle-rust-provider",
        ])
        .unwrap();

        let Command::Bootstrap {
            action: Some(BootstrapAction::RustSourceProvider { scratch_dir, .. }),
            ..
        } = args.command
        else {
            panic!("expected rust-source-provider bootstrap action");
        };
        assert_eq!(scratch_dir, Some(PathBuf::from("/tmp/mantle-rust-provider-work")));
    }

    #[test]
    fn bootstrap_rust_source_provider_action_parses_full_source_admission() {
        let args = parse_args_with_cli_test_stack(vec![
            "mantle",
            "bootstrap",
            "rust-source-provider",
            "--route-plan",
            "bootstrap/rust-source-musl-host-plan.ncl",
            "--full-source-admission",
            "/evidence/full-source-admission.json",
            "--full-source-host-tools",
            "/evidence/full-source-host-tools.json",
            "--full-source-rust-sources",
            "/evidence/rust-sources",
            "--output-dir",
            "/tmp/mantle-rust-provider",
        ])
        .unwrap();

        let Command::Bootstrap {
            action:
                Some(BootstrapAction::RustSourceProvider {
                    full_source_admission,
                    full_source_host_tools,
                    full_source_rust_sources,
                    import_dir,
                    ..
                }),
            ..
        } = args.command
        else {
            panic!("expected rust-source-provider bootstrap action");
        };
        assert_eq!(full_source_admission, Some(PathBuf::from("/evidence/full-source-admission.json")));
        assert_eq!(full_source_host_tools, Some(PathBuf::from("/evidence/full-source-host-tools.json")));
        assert_eq!(full_source_rust_sources, Some(PathBuf::from("/evidence/rust-sources")));
        assert!(import_dir.is_none());
    }

    #[test]
    fn bootstrap_rust_source_provider_rejects_admission_without_host_tools() {
        let error = parse_args_with_cli_test_stack(vec![
            "mantle",
            "bootstrap",
            "rust-source-provider",
            "--full-source-admission",
            "/evidence/full-source-admission.json",
            "--output-dir",
            "/tmp/mantle-rust-provider",
        ])
        .unwrap_err()
        .to_string();

        assert!(error.contains("--full-source-host-tools"));
        assert!(error.contains("required"));
    }

    #[test]
    fn bootstrap_rust_source_provider_rejects_host_tools_without_admission() {
        let error = parse_args_with_cli_test_stack(vec![
            "mantle",
            "bootstrap",
            "rust-source-provider",
            "--full-source-host-tools",
            "/evidence/full-source-host-tools.json",
            "--output-dir",
            "/tmp/mantle-rust-provider",
        ])
        .unwrap_err()
        .to_string();

        assert!(error.contains("--full-source-admission"));
        assert!(error.contains("required"));
    }

    #[test]
    fn bootstrap_rust_source_provider_rejects_sources_without_admission() {
        let error = parse_args_with_cli_test_stack(vec![
            "mantle",
            "bootstrap",
            "rust-source-provider",
            "--full-source-rust-sources",
            "/evidence/rust-sources",
            "--output-dir",
            "/tmp/mantle-rust-provider",
        ])
        .unwrap_err()
        .to_string();

        assert!(error.contains("--full-source-admission"));
        assert!(error.contains("required"));
    }

    #[test]
    fn bootstrap_rust_source_provider_rejects_binding_an_imported_provider() {
        let error = parse_args_with_cli_test_stack(vec![
            "mantle",
            "bootstrap",
            "rust-source-provider",
            "--import-dir",
            "/tmp/imported-provider",
            "--full-source-admission",
            "/evidence/full-source-admission.json",
            "--full-source-host-tools",
            "/evidence/full-source-host-tools.json",
            "--output-dir",
            "/tmp/mantle-rust-provider",
        ])
        .unwrap_err()
        .to_string();

        assert!(error.contains("--import-dir"));
        assert!(error.contains("--full-source-admission"));
    }

    #[test]
    fn bootstrap_rust_source_provider_action_parses_import_dir() {
        let args = parse_args_with_cli_test_stack(vec![
            "mantle",
            "bootstrap",
            "rust-source-provider",
            "--import-dir",
            "/tmp/source-built-rust-provider",
            "--smoke",
            "--output-dir",
            "/tmp/mantle-rust-provider",
        ])
        .unwrap();

        let Command::Bootstrap {
            action:
                Some(BootstrapAction::RustSourceProvider {
                    import_dir,
                    smoke,
                    smoke_evidence_dir,
                    output_dir,
                    ..
                }),
            ..
        } = args.command
        else {
            panic!("expected rust-source-provider bootstrap action");
        };
        assert_eq!(import_dir, Some(PathBuf::from("/tmp/source-built-rust-provider")));
        assert!(smoke);
        assert!(smoke_evidence_dir.is_none());
        assert_eq!(output_dir, PathBuf::from("/tmp/mantle-rust-provider"));
    }

    #[test]
    fn bootstrap_rust_source_provider_action_parses_smoke_evidence_dir() {
        let args = parse_args_with_cli_test_stack(vec![
            "mantle",
            "bootstrap",
            "rust-source-provider",
            "--import-dir",
            "/tmp/source-built-rust-provider",
            "--smoke",
            "--smoke-evidence-dir",
            "/tmp/mantle-rust-provider-smoke-evidence",
            "--output-dir",
            "/tmp/mantle-rust-provider",
        ])
        .unwrap();

        let Command::Bootstrap {
            action:
                Some(BootstrapAction::RustSourceProvider {
                    smoke,
                    smoke_evidence_dir,
                    ..
                }),
            ..
        } = args.command
        else {
            panic!("expected rust-source-provider bootstrap action");
        };
        assert!(smoke);
        assert_eq!(smoke_evidence_dir, Some(PathBuf::from("/tmp/mantle-rust-provider-smoke-evidence")));
    }

    #[test]
    fn bootstrap_offline_source_preflight_flag_parses() {
        let args =
            parse_args_with_cli_test_stack(Vec::from(["mantle", "bootstrap", "--fetch", "--offline-source-preflight"]))
                .expect("CLI parser test");

        let Command::Bootstrap {
            fetch,
            offline_source_preflight,
            ..
        } = args.command
        else {
            panic!("expected bootstrap command");
        };
        assert!(fetch);
        assert!(offline_source_preflight);
    }

    #[test]
    fn bootstrap_rust_source_provider_rejects_smoke_evidence_without_smoke() {
        let err = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "bootstrap",
            "rust-source-provider",
            "--import-dir",
            "/tmp/source-built-rust-provider",
            "--smoke-evidence-dir",
            "/tmp/mantle-rust-provider-smoke-evidence",
            "--output-dir",
            "/tmp/mantle-rust-provider",
        ]))
        .unwrap_err();
        let rendered = err.to_string();
        assert!(rendered.contains("--smoke"));
        assert!(rendered.contains("required"));
    }

    #[test]
    fn bootstrap_full_source_rust_binding_requires_host_tool_manifest_before_route_execution() {
        let dir = tempfile::tempdir().unwrap();
        let recipe = dir.path().join("missing-recipe.ncl");
        let admission = dir.path().join("missing-admission.json");
        let output_dir = dir.path().join("rust-provider");

        let error = cmd_bootstrap_rust_source_provider(RustSourceProviderCommandRequest {
            recipe: &recipe,
            route_plan: None,
            full_source_admission: Some(&admission),
            full_source_host_tools: None,
            full_source_rust_sources: None,
            import_dir: None,
            output_dir: &output_dir,
            scratch_dir: None,
            verbose: false,
            smoke: false,
            smoke_evidence_dir: None,
        })
        .unwrap_err()
        .to_string();

        assert!(error.contains("requires --full-source-host-tools"));
        assert!(!error.contains("recipe"));
        assert!(!output_dir.exists());
    }

    #[test]
    fn bootstrap_rust_source_provider_fails_closed_without_output() {
        let dir = tempfile::tempdir().unwrap();
        let recipe = dir.path().join("rust-source.ncl");
        let output_dir = dir.path().join("rust-provider");
        let store = dir.path().join("store");
        let missing_source = dir.path().join("missing-mrustc.tar.gz");
        fs::write(&recipe, "blocked recipe\n").unwrap();
        write_fast_failing_rust_source_route(dir.path(), &missing_source);
        fs::create_dir(&store).unwrap();

        let err = cmd_bootstrap_rust_source_provider(RustSourceProviderCommandRequest {
            recipe: &recipe,
            route_plan: None,
            full_source_admission: None,
            full_source_host_tools: None,
            full_source_rust_sources: None,
            import_dir: None,
            output_dir: &output_dir,
            scratch_dir: None,
            verbose: false,
            smoke: false,
            smoke_evidence_dir: None,
        })
        .unwrap_err()
        .to_string();

        assert!(err.contains("Rust source provider materialization failed closed"));
        assert!(err.contains("mrustc-0.12.0"));
        assert!(err.contains("missing-mrustc.tar.gz"));
        assert!(err.contains("preserved_scratch="));
        assert!(!err.contains("Materialized Rust source provider"));
        assert!(!output_dir.exists());
        let preserved_scratch = preserved_scratch_from_error(&err);
        assert!(preserved_scratch.exists());
        fs::remove_dir_all(&preserved_scratch).unwrap();
    }

    fn preserved_scratch_from_error(message: &str) -> PathBuf {
        const PRESERVED_SCRATCH_FIELD: &str = "preserved_scratch=";
        let (_, value) = message.split_once(PRESERVED_SCRATCH_FIELD).unwrap();
        PathBuf::from(value.trim())
    }

    fn write_fast_failing_rust_source_route(root: &Path, missing_source: &Path) {
        const SAMPLE_SHA256_HEX: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let missing_url = url::Url::from_file_path(missing_source).unwrap().to_string();
        let text = r#"
let Source = {
  id | String,
  kind | String,
  name | String,
  version | String,
  url | String,
  sha256_hex | String,
} in
let Stage = {
  id | String,
  kind | String,
  source_ids | Array String,
  bootstrap_stage_id | String,
  rust_version | String,
  outputs | Array String,
  notes | Array String,
} in
let Output = {
  role | String,
  path | String,
} in
let Policy = {
  source_built | Bool,
  uses_prebuilt_rust | Bool,
  forbids_prebuilt_rust | Bool,
  reference | String,
} in
let Plan = {
  schema | String,
  provider_id | String,
  route | String,
  host_triple | String,
  target_triple | String,
  final_version | String,
  policy | Policy,
  sources | Array Source,
  stages | Array Stage,
  final_outputs | Array Output,
} in
{
  schema = "mantle-rust-source-provider-bootstrap-plan-v1",
  provider_id = "mantle-rust-source-provider",
  route = "mrustc-source-route",
  host_triple = "x86_64-unknown-linux-gnu",
  target_triple = "x86_64-unknown-linux-musl",
  final_version = "1.94.1",
  policy = {
    source_built = true,
    uses_prebuilt_rust = false,
    forbids_prebuilt_rust = true,
    reference = "fast failing unit route",
  },
  sources = [
    {
      id = "mrustc-0.12.0",
      kind = "tarball",
      name = "mrustc-source",
      version = "0.12.0",
      url = "__MISSING_URL__",
      sha256_hex = "__SAMPLE_SHA256__",
    },
    {
      id = "rust-1.90.0",
      kind = "tarball",
      name = "rust-compiler-source",
      version = "1.90.0",
      url = "__MISSING_URL__",
      sha256_hex = "__SAMPLE_SHA256__",
    },
    {
      id = "rust-1.94.1",
      kind = "tarball",
      name = "rust-compiler-source",
      version = "1.94.1",
      url = "__MISSING_URL__",
      sha256_hex = "__SAMPLE_SHA256__",
    },
  ],
  stages = [
    {
      id = "mrustc-to-rust-1.90.0",
      kind = "mrustc-seed",
      source_ids = ["mrustc-0.12.0", "rust-1.90.0"],
      bootstrap_stage_id = "",
      rust_version = "1.90.0",
      outputs = ["rustc", "cargo", "host-rustlib", "target-rustlib"],
      notes = ["fast failing source fetch boundary"],
    },
    {
      id = "rust-1.94.1-final",
      kind = "rustc-final",
      source_ids = ["rust-1.94.1"],
      bootstrap_stage_id = "mrustc-to-rust-1.90.0",
      rust_version = "1.94.1",
      outputs = ["rustc", "cargo", "rustdoc", "host-rustlib", "target-rustlib", "provider-receipt"],
      notes = ["install provider metadata and receipts"],
    },
  ],
  final_outputs = [
    { role = "rustc", path = "bin/rustc" },
    { role = "cargo", path = "bin/cargo" },
    { role = "rustdoc", path = "bin/rustdoc" },
    { role = "host-rustlib", path = "lib/rustlib/x86_64-unknown-linux-gnu/lib" },
    { role = "target-rustlib", path = "lib/rustlib/x86_64-unknown-linux-musl/lib" },
    { role = "provider-receipt", path = "share/mantle-rust-provider/receipts/build.json" },
  ],
} | Plan
"#
        .replace("__MISSING_URL__", &missing_url)
        .replace("__SAMPLE_SHA256__", SAMPLE_SHA256_HEX);
        fs::write(root.join("rust-source-plan.ncl"), text).unwrap();
    }

    fn source_root_manifest_with_patch_json() -> serde_json::Value {
        let digest_a = blake3::hash(b"artifact").to_hex().to_string();
        let digest_b = blake3::hash(b"patch").to_hex().to_string();
        let digest_c = blake3::hash(b"output").to_hex().to_string();
        let patch_name = "fix.patch";
        let artifacts: Vec<_> = crate::source_root_provider::REQUIRED_ARTIFACTS
            .iter()
            .enumerate()
            .map(|(index, name)| {
                let patches = if index == 0 { vec![patch_name] } else { Vec::new() };
                serde_json::json!({
                    "name": name,
                    "source": format!("https://example.invalid/{name}.tar.gz"),
                    "digest": {"algorithm": "blake3", "value": digest_a},
                    "extraction": {"kind": "tar.gz", "strip_prefix": name},
                    "provenance": "fixture source",
                    "patches": patches,
                })
            })
            .collect();
        let expected_outputs: Vec<_> = bootstrap_source_root::REQUIRED_PROVIDER_TOOL_ROLES
            .iter()
            .map(|role| {
                serde_json::json!({
                    "name": role,
                    "kind": "file-or-directory",
                    "digest": {"algorithm": "blake3", "value": digest_c},
                    "provenance": "fixture output",
                    "contract_role": role,
                })
            })
            .collect();
        serde_json::json!({
            "version": bootstrap_source_root::SOURCE_ROOT_MANIFEST_VERSION,
            "artifacts": artifacts,
            "patches": [{
                "name": patch_name,
                "digest": {"algorithm": "blake3", "value": digest_b},
                "provenance": "fixture patch",
                "apply_order": FIRST_SOURCE_ROOT_PATCH_ORDER,
            }],
            "network_trust_roots": [],
            "trust_notes": [],
            "expected_outputs": expected_outputs,
        })
    }

    #[test]
    fn bootstrap_capabilities_is_discoverable_and_self_build_source_root_is_not_advertised() {
        let capabilities = parse_args_with_cli_test_stack(vec!["mantle", "bootstrap", "capabilities"]);
        let unsupported =
            parse_args_with_cli_test_stack(vec!["mantle", "self-build", "--source-root", "/tmp/source-root.json"]);

        assert!(capabilities.is_ok());
        assert!(unsupported.is_err());
    }

    // r[verify mantle.release_provenance.chapter_transport.optional]
    #[test]
    fn release_transport_commands_parse() {
        let pack = parse_args_with_cli_test_stack(vec![
            "mantle",
            "release",
            "transport",
            "pack",
            "/tmp/release-bundle",
            "--to",
            "/tmp/release-transport",
        ])
        .unwrap();
        let inspect =
            parse_args_with_cli_test_stack(vec!["mantle", "release", "transport", "inspect", "/tmp/release-transport"])
                .unwrap();
        let unpack = parse_args_with_cli_test_stack(vec![
            "mantle",
            "release",
            "transport",
            "unpack",
            "/tmp/release-transport",
            "--to",
            "/tmp/unpacked-release",
        ])
        .unwrap();

        assert!(matches!(pack.command, Command::Release {
            action: ReleaseAction::Transport {
                action: ReleaseTransportAction::Pack { .. }
            }
        }));
        assert!(matches!(inspect.command, Command::Release {
            action: ReleaseAction::Transport {
                action: ReleaseTransportAction::Inspect { .. }
            }
        }));
        assert!(matches!(unpack.command, Command::Release {
            action: ReleaseAction::Transport {
                action: ReleaseTransportAction::Unpack { .. }
            }
        }));
    }

    #[test]
    fn release_create_accepts_cairn_handoff_flag() {
        let args = parse_args_with_cli_test_stack(vec![
            "mantle",
            "release",
            "create",
            "--release-id",
            "mantle-0.1.0-rc1",
            "--binary",
            "/tmp/mantle",
            "--proof-bundle",
            "/tmp/self-hosting-proof",
            "--cairn-handoff",
            "/tmp/cairn-handoff.json",
        ])
        .unwrap();
        assert!(matches!(args.command, Command::Release {
            action: ReleaseAction::Create {
                cairn_handoff: Some(_),
                ..
            }
        }));
    }

    #[test]
    fn release_create_accepts_provider_fixed_point_proof_flag() {
        let args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "release",
            "create",
            "--release-id",
            "mantle-0.1.0-rc1",
            "--binary",
            "/tmp/mantle",
            "--proof-bundle",
            "/tmp/self-hosting-proof",
            "--provider-fixed-point-proof",
            "/tmp/provider-fixed-point-proof",
        ]))
        .expect("CLI parser test");
        assert!(matches!(args.command, Command::Release {
            action: ReleaseAction::Create {
                provider_fixed_point_proof: Some(_),
                ..
            }
        }));
    }

    #[test]
    fn release_content_bound_requirement_flags_parse() {
        let create = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "release",
            "create",
            "--release-id",
            "mantle-content-bound",
            "--binary",
            "/tmp/mantle",
            "--proof-bundle",
            "/tmp/self-hosting-proof",
            "--requirement-evidence-root",
            "/tmp/requirement-evidence",
            "--requirement-evidence-input",
            "input.json",
        ]))
        .expect("content-bound release create arguments must parse");
        assert!(matches!(create.command, Command::Release {
            action: ReleaseAction::Create {
                requirement_evidence_root: Some(_),
                requirement_evidence_input: Some(_),
                ..
            }
        }));

        let verify = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "release",
            "verify",
            "/tmp/release-bundle",
            "--requirement-coverage",
            "required",
        ]))
        .expect("strict requirement coverage arguments must parse");
        assert!(matches!(
            verify.command,
            Command::Release {
                action: ReleaseAction::Verify {
                    requirement_coverage,
                    ..
                }
            } if requirement_coverage == "required"
        ));
    }

    #[test]
    fn release_create_accepts_source_acquisition_url_flag() {
        let source_url = "https://example.invalid/releases/mantle-src.tar";
        let args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "release",
            "create",
            "--release-id",
            "mantle-0.1.0-rc1",
            "--binary",
            "/tmp/mantle",
            "--proof-bundle",
            "/tmp/self-hosting-proof",
            "--source-acquisition-url",
            source_url,
        ]))
        .expect("CLI parser test");
        let Command::Release {
            action:
                ReleaseAction::Create {
                    source_acquisition_url: Some(url),
                    ..
                },
        } = args.command
        else {
            panic!("expected release create with source acquisition URL");
        };
        assert_eq!(url, source_url);
    }

    #[test]
    fn release_create_accepts_external_evidence_flags() {
        let args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "release",
            "create",
            "--release-id",
            "mantle-0.1.0-rc1",
            "--binary",
            "/tmp/mantle",
            "--proof-bundle",
            "/tmp/self-hosting-proof",
            "--external-evidence",
            "/tmp/stack-provenance.json",
            "--external-evidence-role",
            "stack-provenance-trace",
            "--external-evidence-schema",
            "valence.stack-provenance-adapter.v1",
            "--external-evidence-claim-scope",
            "identity-linkage-sidecar",
            "--external-evidence-non-claim",
            "not semantic validation by Mantle",
        ]))
        .expect("CLI parser test");
        let Command::Release {
            action:
                ReleaseAction::Create {
                    external_evidence,
                    external_evidence_role,
                    external_evidence_schema,
                    external_evidence_claim_scope,
                    external_evidence_non_claim,
                    ..
                },
        } = args.command
        else {
            panic!("expected release create with external evidence flags");
        };
        assert_eq!(external_evidence, vec![PathBuf::from("/tmp/stack-provenance.json")]);
        assert_eq!(external_evidence_role, vec!["stack-provenance-trace".to_string()]);
        assert_eq!(external_evidence_schema, vec!["valence.stack-provenance-adapter.v1".to_string()]);
        assert_eq!(external_evidence_claim_scope, vec!["identity-linkage-sidecar".to_string()]);
        assert_eq!(external_evidence_non_claim, vec!["not semantic validation by Mantle".to_string()]);
    }

    #[test]
    fn release_create_accepts_kani_toolchain_evidence_flag() {
        let args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "release",
            "create",
            "--release-id",
            "mantle-0.1.0-rc1",
            "--binary",
            "/tmp/mantle",
            "--proof-bundle",
            "/tmp/self-hosting-proof",
            "--kani-toolchain-evidence",
            "/tmp/kani-toolchain.json",
        ]))
        .expect("CLI parser test");
        let Command::Release {
            action: ReleaseAction::Create {
                kani_toolchain_evidence,
                ..
            },
        } = args.command
        else {
            panic!("expected release create with Kani toolchain evidence");
        };
        assert_eq!(kani_toolchain_evidence, vec![PathBuf::from("/tmp/kani-toolchain.json")]);
    }

    #[test]
    fn release_verify_accepts_required_external_evidence_role() {
        let args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "release",
            "verify",
            "/tmp/release-bundle",
            "--require-external-evidence-role",
            "stack-provenance-trace",
        ]))
        .expect("CLI parser test");
        let Command::Release {
            action:
                ReleaseAction::Verify {
                    require_external_evidence_role,
                    ..
                },
        } = args.command
        else {
            panic!("expected release verify with external evidence role");
        };
        assert_eq!(require_external_evidence_role, vec!["stack-provenance-trace".to_string()]);
    }

    #[test]
    fn release_function_address_bind_accepts_typed_artifact_selection() {
        let args = parse_args_with_cli_test_stack(vec![
            "mantle",
            "release",
            "function-address-bind",
            "/tmp/release-bundle",
            "--mode",
            "required",
            "--sidecar",
            "external/sidecar.json",
            "--valence-receipt",
            "external/valence.json",
            "--kamacite-receipt",
            "external/kamacite.json",
            "--release-binary",
            "binaries/mantle",
            "--receipt-out",
            "/tmp/mantle-binding.json",
        ])
        .expect("function-address binding arguments must parse");
        let Command::Release {
            action:
                ReleaseAction::FunctionAddressBind {
                    mode,
                    from_preserves_binding,
                    sidecar,
                    valence_receipt,
                    kamacite_receipt,
                    release_binary,
                    receipt_out,
                    ..
                },
        } = args.command
        else {
            panic!("expected release function-address-bind");
        };
        assert_eq!(mode, "required");
        assert!(!from_preserves_binding);
        assert_eq!(sidecar.as_deref(), Some("external/sidecar.json"));
        assert_eq!(valence_receipt.as_deref(), Some("external/valence.json"));
        assert_eq!(kamacite_receipt.as_deref(), Some("external/kamacite.json"));
        assert_eq!(release_binary.as_deref(), Some("binaries/mantle"));
        assert_eq!(receipt_out, PathBuf::from("/tmp/mantle-binding.json"));
    }

    #[test]
    fn release_function_address_bind_accepts_preserves_manifest_selection() {
        let args = parse_args_with_cli_test_stack(vec![
            "mantle",
            "release",
            "function-address-bind",
            "/tmp/release-bundle",
            "--mode",
            "required",
            "--from-preserves-binding",
            "--receipt-out",
            "/tmp/mantle-preserves-binding.json",
        ])
        .expect("Preserves binding arguments must parse");
        let Command::Release {
            action:
                ReleaseAction::FunctionAddressBind {
                    from_preserves_binding,
                    sidecar,
                    valence_receipt,
                    kamacite_receipt,
                    release_binary,
                    ..
                },
        } = args.command
        else {
            panic!("expected Preserves release function-address binding");
        };

        assert!(from_preserves_binding);
        assert!(sidecar.is_none());
        assert!(valence_receipt.is_none());
        assert!(kamacite_receipt.is_none());
        assert!(release_binary.is_none());
    }

    #[test]
    fn release_verify_accepts_onix_stack_release_profile() {
        let args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "release",
            "verify",
            "/tmp/release-bundle",
            "--release-profile",
            "onix-stack",
        ]))
        .expect("CLI parser test");
        let Command::Release {
            action:
                ReleaseAction::Verify {
                    release_profile,
                    stack_provenance,
                    ..
                },
        } = args.command
        else {
            panic!("expected release verify with Onix stack profile");
        };
        assert_eq!(release_profile, "onix-stack");
        assert_eq!(stack_provenance, "optional");
    }

    #[test]
    fn release_create_accepts_git_source_flags() {
        let args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "release",
            "create",
            "--release-id",
            "mantle-0.1.0-rc1",
            "--binary",
            "/tmp/mantle",
            "--proof-bundle",
            "/tmp/self-hosting-proof",
            "--git-source-url",
            "file:///tmp/mantle-origin.git",
            "--git-source-commit",
            "0123456789abcdef0123456789abcdef01234567",
            "--git-source-ref",
            "refs/heads/main",
            "--git-source-tag",
            "v0.1.0",
        ]))
        .expect("CLI parser test");
        let Command::Release {
            action:
                ReleaseAction::Create {
                    git_source_url: Some(url),
                    git_source_commit: Some(commit),
                    git_source_ref: Some(reference),
                    git_source_tag: Some(tag),
                    ..
                },
        } = args.command
        else {
            panic!("expected release create with Git source flags");
        };
        assert_eq!(url, "file:///tmp/mantle-origin.git");
        assert_eq!(commit, "0123456789abcdef0123456789abcdef01234567");
        assert_eq!(reference, "refs/heads/main");
        assert_eq!(tag, "v0.1.0");
    }

    #[test]
    fn release_gauntlet_continuous_accepts_track_inputs() {
        let args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "release",
            "gauntlet",
            "continuous",
            "--context",
            "/tmp/context.json",
            "--track",
            "/tmp/repeatability.json",
            "--report-path",
            "/tmp/report.json",
        ]))
        .expect("CLI parser test");
        assert!(matches!(args.command, Command::Release {
            action: ReleaseAction::Gauntlet {
                action: ReleaseGauntletAction::Continuous { track, .. },
            }
        } if track.len() == EXPECTED_RUN_OUTCOME_COUNT));
    }

    #[test]
    fn release_gauntlet_canonicalize_accepts_report_kind() {
        let args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "release",
            "gauntlet",
            "canonicalize",
            "--kind",
            "substitution-cache-attack",
            "/tmp/report.json",
        ]))
        .expect("CLI parser test");
        assert!(matches!(args.command, Command::Release {
            action: ReleaseAction::Gauntlet {
                action: ReleaseGauntletAction::Canonicalize {
                    kind: GauntletReportKind::SubstitutionCacheAttack,
                    ..
                },
            }
        }));
    }

    #[test]
    fn release_gauntlet_accepts_strict_hermeticity_regression_inputs() {
        let args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "release",
            "gauntlet",
            "strict-hermeticity-regression",
            "--run-id",
            "run-a",
            "--plan",
            "/tmp/plan.json",
            "--evidence",
            "/tmp/evidence.json",
            "--report-path",
            "/tmp/report.json",
        ]))
        .expect("CLI parser test");
        assert!(matches!(args.command, Command::Release {
            action: ReleaseAction::Gauntlet {
                action: ReleaseGauntletAction::StrictHermeticityRegression { evidence, .. },
            }
        } if evidence.len() == EXPECTED_RUN_OUTCOME_COUNT));
    }

    #[test]
    fn release_witness_rebuild_accepts_require_independent_source_flag() {
        let args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "release",
            "witness-rebuild",
            "/tmp/witness-request",
            "--require-independent-source",
            "--check",
        ]))
        .expect("CLI parser test");
        assert!(matches!(args.command, Command::Release {
            action: ReleaseAction::WitnessRebuild {
                require_independent_source: true,
                check: true,
                ..
            }
        }));
    }

    #[test]
    fn release_witness_rebuild_accepts_require_git_source_flag() {
        let args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "release",
            "witness-rebuild",
            "/tmp/witness-request",
            "--require-git-source",
            "--check",
        ]))
        .expect("CLI parser test");
        assert!(matches!(args.command, Command::Release {
            action: ReleaseAction::WitnessRebuild {
                require_git_source: true,
                check: true,
                ..
            }
        }));
    }

    #[test]
    fn release_witness_rebuild_rejects_conflicting_source_replay_modes() {
        let result = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "release",
            "witness-rebuild",
            "/tmp/witness-request",
            "--require-independent-source",
            "--require-git-source",
        ]));
        assert!(result.is_err());
    }

    #[test]
    fn release_verify_accepts_provider_fixed_point_proof_flags() {
        let args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "release",
            "verify",
            "/tmp/release-bundle",
            "--provider-fixed-point-proof",
            "/tmp/provider-fixed-point-proof",
            "--require-provider-fixed-point-proof",
        ]))
        .expect("CLI parser test");
        assert!(matches!(args.command, Command::Release {
            action: ReleaseAction::Verify {
                provider_fixed_point_proof: Some(_),
                require_provider_fixed_point_proof: true,
                ..
            }
        }));
    }

    #[test]
    fn self_build_cli_accepts_source_built_fixed_point_authority() {
        const DIGEST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "self-build",
            "--source-built-fixed-point",
            "--source-profile",
            "/tmp/source-profile.json",
            "--expected-source-profile-blake3",
            DIGEST,
            "--expected-stagex-lineage-blake3",
            DIGEST,
            "--expected-native-provider-blake3",
            DIGEST,
            "--proof-bwrap",
            "/tmp/bwrap",
            "--proof-sandbox-shell",
            "/tmp/busybox",
            "--out",
            "/tmp/source-built-proof",
        ]))
        .expect("CLI parser test");

        assert!(matches!(args.command, Command::SelfBuild {
            source_built_fixed_point: true,
            cargo_free: false,
            source_profile: Some(_),
            out: Some(_),
            ..
        }));
    }

    #[test]
    fn self_build_cli_accepts_dev_cache_flags_without_promoting_cold_path() {
        const DIGEST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "self-build",
            "--source-built-fixed-point",
            "--source-profile",
            "/tmp/source-profile.json",
            "--expected-source-profile-blake3",
            DIGEST,
            "--expected-stagex-lineage-blake3",
            DIGEST,
            "--expected-native-provider-blake3",
            DIGEST,
            "--proof-bwrap",
            "/tmp/bwrap",
            "--proof-sandbox-shell",
            "/tmp/busybox",
            "--out",
            "/tmp/source-built-proof",
            "--dev-provider-cache",
            "/tmp/dev-cache",
            "--dev-resume",
            "--dev-fast-fail",
        ]))
        .expect("CLI parser test");

        assert!(matches!(args.command, Command::SelfBuild {
            source_built_fixed_point: true,
            dev_provider_cache: Some(_),
            dev_resume: true,
            dev_fast_fail: true,
            out: Some(_),
            ..
        }));
    }

    #[test]
    fn self_build_cli_rejects_resume_without_explicit_cache_authority() {
        let error = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "self-build",
            "--source-built-fixed-point",
            "--dev-resume",
        ]))
        .expect_err("resume requires an explicitly owned persistent cache");
        assert_eq!(error.kind(), clap::error::ErrorKind::MissingRequiredArgument);
        assert!(error.to_string().contains("--dev-provider-cache"));
    }

    #[test]
    fn source_program_preparation_requires_source_built_authority() {
        let error = parse_args_with_cli_test_stack(Vec::from(["mantle", "self-build", "--prepare-source-programs"]))
            .expect_err("preparation cannot select the legacy self-build path");
        assert_eq!(error.kind(), clap::error::ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn source_program_preparation_rejects_development_cache_modes() {
        for conflict in [
            &["--dev-provider-cache", "/tmp/dev-cache"][..],
            &["--dev-resume"][..],
            &["--dev-fast-fail"][..],
        ] {
            let mut args = Vec::from([
                "mantle",
                "self-build",
                "--source-built-fixed-point",
                "--prepare-source-programs",
            ]);
            args.extend_from_slice(conflict);
            let error = parse_args_with_cli_test_stack(args)
                .expect_err("source preparation cannot consume development proof state");
            assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
    }

    #[test]
    fn self_build_cli_rejects_source_built_and_legacy_cargo_free_modes_together() {
        let result = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "self-build",
            "--source-built-fixed-point",
            "--cargo-free",
        ]));

        assert!(result.is_err());
    }

    #[test]
    fn self_build_cli_accepts_cargo_free_out_dir() {
        let args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "self-build",
            "--cargo-free",
            "--out",
            "/tmp/mantle-out",
        ]))
        .expect("CLI parser test");
        assert!(matches!(args.command, Command::SelfBuild {
            cargo_free: true,
            fixed_point: false,
            out: Some(_),
            ..
        }));
    }

    #[test]
    fn self_build_cli_accepts_cargo_free_fixed_point_out_dir() {
        let args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "self-build",
            "--cargo-free",
            "--fixed-point",
            "--out",
            "/tmp/mantle-fixed-point",
        ]))
        .expect("CLI parser test");
        assert!(matches!(args.command, Command::SelfBuild {
            cargo_free: true,
            fixed_point: true,
            out: Some(_),
            ..
        }));
    }

    #[test]
    fn self_build_cli_accepts_cargo_free_toolchain_closure_manifest() {
        let args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "self-build",
            "--cargo-free",
            "--out",
            "/tmp/mantle-out",
            "--toolchain-closure",
            "/tmp/toolchain.json",
        ]))
        .expect("CLI parser test");
        assert!(matches!(args.command, Command::SelfBuild {
            cargo_free: true,
            toolchain_closure: Some(_),
            ..
        }));
    }

    #[test]
    fn self_build_cli_accepts_cargo_free_rust_source_provider() {
        let args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "self-build",
            "--cargo-free",
            "--out",
            "/tmp/mantle-out",
            "--rust-source-provider",
            "/tmp/rust-source-provider",
        ]))
        .expect("CLI parser test");
        assert!(matches!(args.command, Command::SelfBuild {
            cargo_free: true,
            rust_source_provider: Some(_),
            ..
        }));
    }

    #[test]
    fn self_build_cli_accepts_cargo_free_target_triple() {
        let args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "self-build",
            "--cargo-free",
            "--out",
            "/tmp/mantle-out",
            "--target",
            "x86_64-unknown-linux-musl",
        ]))
        .expect("CLI parser test");
        assert!(matches!(args.command, Command::SelfBuild {
            cargo_free: true,
            targets,
            ..
        } if targets == vec!["x86_64-unknown-linux-musl".to_string()]));
    }

    #[test]
    fn self_build_cli_rejects_toolchain_closure_without_cargo_free() {
        let err = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "self-build",
            "--toolchain-closure",
            "/tmp/toolchain.json",
        ]))
        .unwrap_err();
        let rendered = err.to_string();
        assert!(rendered.contains("--cargo-free"));
        assert!(rendered.contains("required"));
    }

    #[test]
    fn self_build_cli_rejects_rust_source_provider_without_cargo_free() {
        let err = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "self-build",
            "--rust-source-provider",
            "/tmp/rust-source-provider",
        ]))
        .unwrap_err();
        let rendered = err.to_string();
        assert!(rendered.contains("--cargo-free"));
        assert!(rendered.contains("required"));
    }

    #[test]
    fn self_build_cli_rejects_fixed_point_without_cargo_free() {
        let err = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "self-build",
            "--fixed-point",
            "--out",
            "/tmp/mantle-out",
        ]))
        .unwrap_err();
        let rendered = err.to_string();
        assert!(rendered.contains("--cargo-free"));
        assert!(rendered.contains("required"));
    }

    #[test]
    fn cargo_free_fixed_point_accepts_strict_hermetic_mode() {
        let args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "self-build",
            "--cargo-free",
            "--fixed-point",
            "--strict-hermetic",
            "--out",
            "/tmp/mantle-fixed-point",
        ]))
        .expect("CLI parser test");

        assert!(matches!(args.command, Command::SelfBuild {
            cargo_free: true,
            fixed_point: true,
            strict_hermetic: true,
            impure: false,
            ..
        }));
    }

    #[test]
    fn cargo_free_fixed_point_rejects_impure_mode() {
        let args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "self-build",
            "--cargo-free",
            "--fixed-point",
            "--impure",
            "--out",
            "/tmp/mantle-fixed-point",
        ]))
        .expect("CLI parser test");
        let ctx = build_run_context(&args).expect("valid CLI state directory");
        let err = run_self_build_from_command(&ctx, &args.command).unwrap_err();

        assert!(err.to_string().contains("cannot be combined with legacy stage0/store self-build options"));
    }

    #[test]
    fn cargo_free_fixed_point_rejects_legacy_options() {
        let args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "self-build",
            "--cargo-free",
            "--fixed-point",
            "--out",
            "/tmp/mantle-fixed-point",
            "--jobs",
            "1",
        ]))
        .expect("CLI parser test");

        let err = run(args).unwrap_err();

        assert_eq!(
            err.to_string(),
            "error: build failed\n--cargo-free self-build cannot be combined with legacy stage0/store self-build options"
        );
    }

    #[test]
    fn cargo_free_self_build_rejects_legacy_options() {
        let err = validate_cargo_free_legacy_self_build_args(CargoFreeLegacyOptions {
            jobs: Some(1),
            no_substitute: false,
            no_verify: false,
            signing_key: None,
            trusted_public_keys: &[],
            trust_unsigned: false,
            impure: false,
            no_host_tools: false,
            stage0_inventory: None,
            source_store_path: None,
            bootstrap_bwrap_path: None,
            bootstrap_busybox_path: None,
            offline_source_manifest_blake3: None,
            offline_source_state_dir: None,
        })
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "error: build failed\n--cargo-free self-build cannot be combined with legacy stage0/store self-build options"
        );
    }

    #[test]
    fn no_host_tools_requires_stage0_inventory_before_host_bwrap_lookup() {
        let err = validate_stage0_inventory_args(true, None).unwrap_err();

        assert_eq!(
            err.to_string(),
            "error: build failed\n--no-host-tools requires --stage0-inventory <path> before any host bwrap lookup"
        );
    }

    #[test]
    fn stage0_inventory_requires_no_host_tools_mode() {
        let path = Path::new("/tmp/stage0-inventory.ncl");
        let err = validate_stage0_inventory_args(false, Some(path)).unwrap_err();

        assert_eq!(err.to_string(), "error: build failed\n--stage0-inventory requires --no-host-tools");
    }

    #[test]
    fn run_target_resolves_selectors_before_file_suffix() {
        let target = name_to_build_target(Some(".#foo.ncl"));
        assert!(matches!(target, project_build::BuildTarget::Selector(_)));
        assert!(!matches!(target, project_build::BuildTarget::File(_)));
    }

    #[test]
    fn run_target_resolves_explicit_files_and_bare_packages() {
        assert!(matches!(name_to_build_target(Some("tool.ncl")), project_build::BuildTarget::File(_)));
        assert!(matches!(name_to_build_target(Some("./tool")), project_build::BuildTarget::File(_)));
        assert!(matches!(name_to_build_target(Some("tool")), project_build::BuildTarget::Selector(_)));
        assert!(matches!(name_to_build_target(None), project_build::BuildTarget::ProjectDefault));
    }

    #[test]
    fn self_build_cli_accepts_reclaim_attempts_and_keep_cohorts() {
        let args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "self-build",
            "--reclaim-attempts",
            "/tmp/source-built-runs",
            "--keep-cohorts",
            "2",
        ]))
        .expect("CLI parser test");
        assert!(matches!(args.command, Command::SelfBuild {
            reclaim_attempts: Some(_),
            keep_cohorts: 2,
            ..
        }));
    }

    #[test]
    fn parse_build_remote_flags_rejects_empty_remote_secret_profile_without_panicking() {
        let args = parse_args_with_cli_test_stack(Vec::from([
            "mantle",
            "build",
            "--builder",
            "foo",
            "--remote-secret-profile",
            "",
        ]))
        .expect("CLI parser test");

        let err = match parse_build_remote_flags(&args.command) {
            Ok(_) => panic!("empty --remote-secret-profile must fail validation"),
            Err(err) => err,
        };
        assert!(matches!(err, RunError::Build(_)));
        assert!(err.to_string().contains("--remote-secret-profile must not be empty"));
    }
}

#[cfg(test)]
mod remote_import_evidence_tests {
    use super::*;

    /// Build one imported remote output with the given evidence fields.
    fn output(
        logical_path: &str,
        signing_key_id: &str,
        attestation_digest: &str,
    ) -> remote_build::RemoteImportedOutput {
        remote_build::RemoteImportedOutput {
            name: "out".to_string(),
            logical_path: logical_path.to_string(),
            path_info_signing_key_id: signing_key_id.to_string(),
            artifact_attestation_digest_blake3: attestation_digest.to_string(),
            artifact_attestation_path: "/tmp/attestation.json".to_string(),
        }
    }

    #[test]
    fn a_fully_evidenced_output_passes_the_predicate() {
        assert!(is_evidenced_remote_output(&output("/mantle/store/aaa", "outer-key", "digest")));
    }

    #[test]
    fn an_output_missing_any_evidence_field_fails_the_predicate() {
        assert!(!is_evidenced_remote_output(&output("", "outer-key", "digest")));
        assert!(!is_evidenced_remote_output(&output("/mantle/store/aaa", "", "digest")));
        assert!(!is_evidenced_remote_output(&output("/mantle/store/aaa", "outer-key", "")));
    }

    #[test]
    fn missing_requested_remote_outputs_are_rejected() {
        let report = remote_build::RemoteClientBuildReport {
            schema: "mantle-remote-client-build-report-v1".to_string(),
            builder: "local-builder".to_string(),
            store_prefix: "/mantle/store".to_string(),
            priority_decisions: Vec::new(),
            imported: Vec::new(),
        };
        let plan = remote_build::operation::plan(remote_build::operation::RemoteOperation::Build).unwrap();
        assert!(classify_remote_build_imports(&report, &plan, 1).is_err());
    }
}

#[cfg(test)]
mod eval_cache_cli_tests {
    use clap::Parser;

    use super::*;

    fn parse_eval_args(argv: &[&str]) -> Result<Args, clap::Error> {
        let owned: Vec<String> = argv.iter().map(|arg| (*arg).to_string()).collect();
        std::thread::Builder::new()
            .stack_size(crate::command_input::test_support::CLI_PARSE_TEST_STACK_BYTES)
            .spawn(move || Args::try_parse_from(owned))
            .expect("spawn CLI parser test thread")
            .join()
            .expect("join CLI parser test thread")
    }

    #[test]
    fn eval_without_cache_dir_parses_as_none() {
        let args = parse_eval_args(&["mantle", "eval", "entry.ncl"]).expect("eval without cache dir must parse");
        match args.command {
            Command::Eval {
                file, eval_cache_dir, ..
            } => {
                assert_eq!(file, PathBuf::from("entry.ncl"));
                assert_eq!(eval_cache_dir, None);
            }
            other => panic!("expected Command::Eval, got {other:?}"),
        }
    }

    #[test]
    fn eval_with_cache_dir_parses_path() {
        let args = parse_eval_args(&[
            "mantle",
            "eval",
            "entry.ncl",
            "--eval-cache-dir",
            "/tmp/mantle-eval-cache",
        ])
        .expect("eval with --eval-cache-dir must parse");
        match args.command {
            Command::Eval {
                file, eval_cache_dir, ..
            } => {
                assert_eq!(file, PathBuf::from("entry.ncl"));
                assert_eq!(eval_cache_dir, Some(PathBuf::from("/tmp/mantle-eval-cache")));
            }
            other => panic!("expected Command::Eval, got {other:?}"),
        }
    }

    #[test]
    fn eval_cache_dir_conflicts_with_budget_policy_in_cli_parser() {
        let err = parse_eval_args(&[
            "mantle",
            "eval",
            "entry.ncl",
            "--eval-cache-dir",
            "/tmp/mantle-eval-cache",
            "--budget-policy",
            "policy.json",
            "--budget-report",
            "report.json",
        ])
        .expect_err("--eval-cache-dir and --budget-policy must conflict at CLI parse time");
        assert!(err.to_string().contains("--eval-cache-dir"));
    }

    #[test]
    fn eval_daemon_serve_parses_defaults_and_overrides() {
        let default_args =
            parse_eval_args(&["mantle", "eval-daemon", "serve"]).expect("eval-daemon serve defaults must parse");
        match default_args.command {
            Command::EvalDaemon(daemon_args) => match daemon_args.action {
                eval_daemon_cmd::EvalDaemonAction::Serve(serve) => {
                    assert_eq!(serve.max_sessions, eval_daemon_cmd::DEFAULT_MAX_SESSIONS);
                    assert_eq!(serve.max_sessions, 256);
                    assert!(eval_daemon_cmd::validate_serve_args(&serve).is_ok());
                }
                other => panic!("expected EvalDaemonAction::Serve, got {other:?}"),
            },
            other => panic!("expected Command::EvalDaemon, got {other:?}"),
        }

        let max_args = parse_eval_args(&["mantle", "eval-daemon", "serve", "--max-sessions", "1024"])
            .expect("eval-daemon serve max sessions must parse");
        match max_args.command {
            Command::EvalDaemon(daemon_args) => match daemon_args.action {
                eval_daemon_cmd::EvalDaemonAction::Serve(serve) => {
                    assert_eq!(serve.max_sessions, eval_daemon_cmd::MAX_MAX_SESSIONS);
                    assert!(eval_daemon_cmd::validate_serve_args(&serve).is_ok());
                }
                other => panic!("expected EvalDaemonAction::Serve, got {other:?}"),
            },
            other => panic!("expected Command::EvalDaemon, got {other:?}"),
        }

        let args = parse_eval_args(&[
            "mantle",
            "eval-daemon",
            "serve",
            "--listen",
            "127.0.0.1:41234",
            "--max-requests",
            "10",
            "--max-sessions",
            "64",
            "--json",
        ])
        .expect("eval-daemon serve must parse");
        assert!(args.json);
        match args.command {
            Command::EvalDaemon(daemon_args) => match daemon_args.action {
                eval_daemon_cmd::EvalDaemonAction::Serve(serve) => {
                    assert_eq!(serve.listen, "127.0.0.1:41234".parse().expect("addr"));
                    assert!(!serve.allow_non_loopback);
                    assert_eq!(serve.max_requests, Some(10));
                    assert_eq!(serve.max_sessions, 64);
                    assert!(serve.prewarm.is_empty());
                    assert_eq!(serve.prewarm_attr, None);
                }
                other => panic!("expected EvalDaemonAction::Serve, got {other:?}"),
            },
            other => panic!("expected Command::EvalDaemon, got {other:?}"),
        }
    }

    #[test]
    fn eval_daemon_serve_parses_prewarm_and_prewarm_attr() {
        let args = parse_eval_args(&[
            "mantle",
            "eval-daemon",
            "serve",
            "--listen",
            "127.0.0.1:41234",
            "--max-sessions",
            "16",
            "--prewarm",
            "hosts/a.ncl",
            "--prewarm",
            "hosts/b.ncl",
            "--prewarm-attr",
            "packages.default",
        ])
        .expect("eval-daemon serve with --prewarm must parse");
        match args.command {
            Command::EvalDaemon(daemon_args) => match daemon_args.action {
                eval_daemon_cmd::EvalDaemonAction::Serve(serve) => {
                    assert_eq!(serve.prewarm, vec![PathBuf::from("hosts/a.ncl"), PathBuf::from("hosts/b.ncl")]);
                    assert_eq!(serve.prewarm_attr.as_deref(), Some("packages.default"));
                    assert!(eval_daemon_cmd::validate_serve_args(&serve).is_ok());
                }
                other => panic!("expected EvalDaemonAction::Serve, got {other:?}"),
            },
            other => panic!("expected Command::EvalDaemon, got {other:?}"),
        }
    }

    #[test]
    fn eval_daemon_query_parses_server_file_attr_and_format() {
        let args = parse_eval_args(&[
            "mantle",
            "eval-daemon",
            "query",
            "--server",
            "127.0.0.1:41234",
            "--attr",
            "packages.hello",
            "--format",
            "json",
            "entry.ncl",
        ])
        .expect("eval-daemon query must parse");
        match args.command {
            Command::EvalDaemon(daemon_args) => match daemon_args.action {
                eval_daemon_cmd::EvalDaemonAction::Query(query) => {
                    assert_eq!(query.server, "127.0.0.1:41234".parse().expect("addr"));
                    assert_eq!(query.file, PathBuf::from("entry.ncl"));
                    assert_eq!(query.attr.as_deref(), Some("packages.hello"));
                    assert_eq!(query.format, eval_daemon_cmd::EvalDaemonQueryFormat::Json);
                }
                other => panic!("expected EvalDaemonAction::Query, got {other:?}"),
            },
            other => panic!("expected Command::EvalDaemon, got {other:?}"),
        }
    }

    #[test]
    fn eval_daemon_ping_parses_server() {
        let args = parse_eval_args(&["mantle", "eval-daemon", "ping", "--server", "127.0.0.1:41234"])
            .expect("eval-daemon ping must parse");
        match args.command {
            Command::EvalDaemon(daemon_args) => match daemon_args.action {
                eval_daemon_cmd::EvalDaemonAction::Ping { server } => {
                    assert_eq!(server, "127.0.0.1:41234".parse().expect("addr"));
                }
                other => panic!("expected EvalDaemonAction::Ping, got {other:?}"),
            },
            other => panic!("expected Command::EvalDaemon, got {other:?}"),
        }
    }

    #[test]
    fn shell_and_develop_parse_from_devenv_auto_and_direnv_install() {
        for subcmd in ["shell", "develop"] {
            let devenv_args = parse_eval_args(&["mantle", subcmd, "--from-devenv", ".", "--print-env", "sh"])
                .expect("from-devenv must parse");
            match devenv_args.command {
                Command::Shell {
                    from_devenv,
                    auto,
                    direnv_install,
                    ..
                }
                | Command::Develop {
                    from_devenv,
                    auto,
                    direnv_install,
                    ..
                } => {
                    assert_eq!(from_devenv, Some(PathBuf::from(".")));
                    assert!(!auto);
                    assert_eq!(direnv_install, None);
                }
                other => panic!("expected Shell or Develop, got {other:?}"),
            }

            let install_default =
                parse_eval_args(&["mantle", subcmd, "--direnv-install"]).expect("bare --direnv-install must parse");
            match install_default.command {
                Command::Shell { direnv_install, .. } | Command::Develop { direnv_install, .. } => {
                    assert_eq!(direnv_install, Some(None));
                }
                other => panic!("expected Shell or Develop, got {other:?}"),
            }

            let install_explicit = parse_eval_args(&["mantle", subcmd, "--direnv-install", "/tmp/mantle-direnv.sh"])
                .expect("--direnv-install with explicit path must parse");
            match install_explicit.command {
                Command::Shell { direnv_install, .. } | Command::Develop { direnv_install, .. } => {
                    assert_eq!(direnv_install, Some(Some(PathBuf::from("/tmp/mantle-direnv.sh"))));
                }
                other => panic!("expected Shell or Develop, got {other:?}"),
            }

            let auto_args = parse_eval_args(&["mantle", subcmd, "--auto"]).expect("--auto must parse");
            match auto_args.command {
                Command::Shell { auto, .. } | Command::Develop { auto, .. } => {
                    assert!(auto);
                }
                other => panic!("expected Shell or Develop, got {other:?}"),
            }

            let cmd_args = parse_eval_args(&["mantle", subcmd, "-c", "/bin/sh", "-c", "echo hi", "--flag"])
                .expect("-c with trailing hyphenated args must parse");
            match cmd_args.command {
                Command::Shell { command, .. } | Command::Develop { command, .. } => {
                    assert_eq!(command, vec![
                        OsString::from("/bin/sh"),
                        OsString::from("-c"),
                        OsString::from("echo hi"),
                        OsString::from("--flag"),
                    ]);
                }
                other => panic!("expected Shell or Develop, got {other:?}"),
            }

            // Mutual exclusion between --from-devenv and other --from-* flags.
            assert!(parse_eval_args(&["mantle", subcmd, "--from-devenv", ".", "--from-flake-lock", "a.json"]).is_err());
            assert!(
                parse_eval_args(&["mantle", subcmd, "--from-devenv", ".", "--from-nix-dev-env", "a.json"]).is_err()
            );
            assert!(
                parse_eval_args(&["mantle", subcmd, "--from-devenv", ".", "--from-foreign-drv", "a.json"]).is_err()
            );

            // Ad-hoc `-p` / `--packages` zero-Nix shell parsing.
            let adhoc_short = parse_eval_args(&["mantle", subcmd, "-p", "ripgrep", "jq", "-c", "rg", "--version"])
                .expect("-p with multiple packages and -c must parse");
            match adhoc_short.command {
                Command::Shell { packages, command, .. } | Command::Develop { packages, command, .. } => {
                    assert_eq!(packages, vec!["ripgrep".to_string(), "jq".to_string()]);
                    assert_eq!(command, vec![OsString::from("rg"), OsString::from("--version")]);
                }
                other => panic!("expected Shell or Develop, got {other:?}"),
            }

            let adhoc_long =
                parse_eval_args(&["mantle", subcmd, "--packages", "nixpkgs#jq", "fd"]).expect("--packages must parse");
            match adhoc_long.command {
                Command::Shell { packages, .. } | Command::Develop { packages, .. } => {
                    assert_eq!(packages, vec!["nixpkgs#jq".to_string(), "fd".to_string()]);
                }
                other => panic!("expected Shell or Develop, got {other:?}"),
            }
        }
    }

    #[test]
    fn run_parses_adhoc_nixpkgs_and_trailing_args() {
        let parsed = parse_eval_args(&["mantle", "run", "nixpkgs#jq", "--", "-n", "1 + 1"])
            .expect("mantle run nixpkgs#jq -- -n '1 + 1' must parse");
        match parsed.command {
            Command::Run { name, run_args, .. } => {
                assert_eq!(name.as_deref(), Some("nixpkgs#jq"));
                assert_eq!(run_args, vec!["-n".to_string(), "1 + 1".to_string()]);
            }
            other => panic!("expected Command::Run, got {other:?}"),
        }

        let bare = parse_eval_args(&["mantle", "run", "jq", "--", "--version"]).expect("bare run must parse");
        match bare.command {
            Command::Run { name, run_args, .. } => {
                assert_eq!(name.as_deref(), Some("jq"));
                assert_eq!(run_args, vec!["--version".to_string()]);
            }
            other => panic!("expected Command::Run, got {other:?}"),
        }
    }

    #[test]
    fn compat_subcommands_parse_verbatim_including_help_and_version() {
        let devenv_help =
            parse_eval_args(&["mantle", "compat", "devenv", "--help"]).expect("compat devenv --help must pass through");
        match devenv_help.command {
            Command::Compat {
                command: CompatCommand::Devenv { args },
            } => assert_eq!(args, vec![OsString::from("--help")]),
            other => panic!("expected CompatCommand::Devenv, got {other:?}"),
        }

        let devenv_ver = parse_eval_args(&["mantle", "compat", "devenv", "--version"])
            .expect("compat devenv --version must pass through");
        match devenv_ver.command {
            Command::Compat {
                command: CompatCommand::Devenv { args },
            } => assert_eq!(args, vec![OsString::from("--version")]),
            other => panic!("expected CompatCommand::Devenv, got {other:?}"),
        }

        let devenv_json = parse_eval_args(&["mantle", "compat", "devenv", "print-dev-env", "--json"])
            .expect("compat devenv print-dev-env --json must pass through");
        match devenv_json.command {
            Command::Compat {
                command: CompatCommand::Devenv { args },
            } => assert_eq!(args, vec![OsString::from("print-dev-env"), OsString::from("--json")]),
            other => panic!("expected CompatCommand::Devenv, got {other:?}"),
        }

        let nix_ver =
            parse_eval_args(&["mantle", "compat", "nix", "--version"]).expect("compat nix --version must pass through");
        match nix_ver.command {
            Command::Compat {
                command: CompatCommand::Nix { args },
            } => assert_eq!(args, vec![OsString::from("--version")]),
            other => panic!("expected CompatCommand::Nix, got {other:?}"),
        }

        let nix_print_json = parse_eval_args(&["mantle", "compat", "nix", "print-dev-env", "--json"])
            .expect("compat nix print-dev-env --json must pass through");
        match nix_print_json.command {
            Command::Compat {
                command: CompatCommand::Nix { args },
            } => assert_eq!(args, vec![OsString::from("print-dev-env"), OsString::from("--json")]),
            other => panic!("expected CompatCommand::Nix, got {other:?}"),
        }

        let nix_shell = parse_eval_args(&[
            "mantle",
            "compat",
            "nix-shell",
            "-p",
            "ripgrep",
            "jq",
            "--pure",
            "--run",
            "rg --version",
        ])
        .expect("compat nix-shell -p must parse");
        match nix_shell.command {
            Command::Compat {
                command: CompatCommand::NixShell { args },
            } => assert_eq!(args, vec![
                OsString::from("-p"),
                OsString::from("ripgrep"),
                OsString::from("jq"),
                OsString::from("--pure"),
                OsString::from("--run"),
                OsString::from("rg --version"),
            ]),
            other => panic!("expected CompatCommand::NixShell, got {other:?}"),
        }

        let install_default = parse_eval_args(&["mantle", "compat", "install"]).expect("compat install must parse");
        match install_default.command {
            Command::Compat {
                command: CompatCommand::Install { bin_dir, force, .. },
            } => {
                assert_eq!(bin_dir, None);
                assert!(!force);
            }
            other => panic!("expected CompatCommand::Install, got {other:?}"),
        }

        let install_custom = parse_eval_args(&["mantle", "compat", "install", "--bin-dir", "/tmp/shims", "--force"])
            .expect("compat install with flags must parse");
        match install_custom.command {
            Command::Compat {
                command: CompatCommand::Install { bin_dir, force, .. },
            } => {
                assert_eq!(bin_dir, Some(PathBuf::from("/tmp/shims")));
                assert!(force);
            }
            other => panic!("expected CompatCommand::Install, got {other:?}"),
        }
    }

    #[test]
    fn direnv_export_and_hook_subcommands_parse() {
        let default_export = parse_eval_args(&["mantle", "direnv", "export"]).expect("direnv export must parse");
        match default_export.command {
            Command::Direnv {
                command:
                    DirenvCommand::Export {
                        format,
                        selector,
                        from_flake_lock,
                        from_devenv,
                        no_cache,
                        extra_args,
                    },
            } => {
                assert_eq!(format, "sh");
                assert_eq!(selector, None);
                assert_eq!(from_flake_lock, None);
                assert_eq!(from_devenv, None);
                assert!(!no_cache);
                assert!(extra_args.is_empty());
            }
            other => panic!("expected DirenvCommand::Export, got {other:?}"),
        }

        let full_export = parse_eval_args(&[
            "mantle",
            "--nix-compat",
            "direnv",
            "export",
            "--format",
            "json",
            "--selector",
            "dev",
            "--from-flake-lock",
            ".mantle/devshell-lock/dev.json",
            "--no-cache",
        ])
        .expect("direnv export with flags must parse");
        assert!(full_export.nix_compat);
        match full_export.command {
            Command::Direnv {
                command:
                    DirenvCommand::Export {
                        format,
                        selector,
                        from_flake_lock,
                        from_devenv,
                        no_cache,
                        extra_args,
                    },
            } => {
                assert_eq!(format, "json");
                assert_eq!(selector.as_deref(), Some("dev"));
                assert_eq!(from_flake_lock, Some(PathBuf::from(".mantle/devshell-lock/dev.json")));
                assert_eq!(from_devenv, None);
                assert!(no_cache);
                assert!(extra_args.is_empty());
            }
            other => panic!("expected DirenvCommand::Export, got {other:?}"),
        }

        let devenv_export = parse_eval_args(&["mantle", "direnv", "export", "--format", "sh", "--from-devenv", "."])
            .expect("direnv export --from-devenv . must parse");
        match devenv_export.command {
            Command::Direnv {
                command: DirenvCommand::Export { from_devenv, .. },
            } => assert_eq!(from_devenv, Some(PathBuf::from("."))),
            other => panic!("expected DirenvCommand::Export, got {other:?}"),
        }

        for shell in ["nu", "zsh", "fish", "bash", "sh"] {
            let hook = parse_eval_args(&["mantle", "direnv", "hook", shell]).expect("direnv hook must parse");
            match hook.command {
                Command::Direnv {
                    command: DirenvCommand::Hook { shell: parsed_shell },
                } => assert_eq!(parsed_shell, shell),
                other => panic!("expected DirenvCommand::Hook, got {other:?}"),
            }
        }
    }

    #[test]
    fn store_serve_grpc_subcommand_parses_defaults_and_flags() {
        let default_grpc =
            parse_eval_args(&["mantle", "store", "serve-grpc"]).expect("store serve-grpc defaults must parse");
        match default_grpc.command {
            Command::Store {
                action:
                    StoreAction::ServeGrpc {
                        bind,
                        host_store,
                        substituters,
                        trusted_public_keys,
                        trusted,
                        build_logs_dir,
                        emit_systemd_user,
                        quorum_threshold,
                        quorum_peers,
                        offload_mode,
                        peer_timeout_secs,
                    },
            } => {
                assert_eq!(bind, "127.0.0.1:50051".parse::<SocketAddr>().unwrap());
                assert_eq!(host_store, None);
                assert!(substituters.is_empty());
                assert!(trusted_public_keys.is_empty());
                assert!(!trusted);
                assert_eq!(build_logs_dir, None);
                assert!(!emit_systemd_user);
                assert_eq!(quorum_threshold, 1);
                assert!(quorum_peers.is_empty());
                assert_eq!(offload_mode, MeshOffloadModeArg::LocalOnly);
                assert_eq!(peer_timeout_secs, 120);
            }
            other => panic!("expected StoreAction::ServeGrpc, got {other:?}"),
        }

        let full_grpc = parse_eval_args(&[
            "mantle",
            "store",
            "serve-grpc",
            "--bind",
            "0.0.0.0:50052",
            "--host-store",
            "/nix/store",
            "--substituter",
            "https://cache.nixos.org",
            "--substituter",
            "http://127.0.0.1:5000",
            "--trusted-public-key",
            "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=",
            "--trusted",
            "--build-logs-dir",
            "/var/log/nix/drvs",
            "--emit-systemd-user",
            "--quorum-threshold",
            "2",
            "--quorum-peer",
            "grpc://10.0.0.2:50051",
            "--quorum-peer",
            "grpc://10.0.0.3:50051",
            "--offload-mode",
            "auto",
            "--peer-timeout-secs",
            "45",
        ])
        .expect("store serve-grpc with all flags must parse");
        match full_grpc.command {
            Command::Store {
                action:
                    StoreAction::ServeGrpc {
                        bind,
                        host_store,
                        substituters,
                        trusted_public_keys,
                        trusted,
                        build_logs_dir,
                        emit_systemd_user,
                        quorum_threshold,
                        quorum_peers,
                        offload_mode,
                        peer_timeout_secs,
                    },
            } => {
                assert_eq!(bind, "0.0.0.0:50052".parse::<SocketAddr>().unwrap());
                assert_eq!(host_store, Some(PathBuf::from("/nix/store")));
                assert_eq!(substituters, vec![
                    "https://cache.nixos.org".to_string(),
                    "http://127.0.0.1:5000".to_string(),
                ]);
                assert_eq!(trusted_public_keys, vec![
                    "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=".to_string()
                ]);
                assert!(trusted);
                assert_eq!(build_logs_dir, Some(PathBuf::from("/var/log/nix/drvs")));
                assert!(emit_systemd_user);
                assert_eq!(quorum_threshold, 2);
                assert_eq!(quorum_peers, vec![
                    "grpc://10.0.0.2:50051".to_string(),
                    "grpc://10.0.0.3:50051".to_string(),
                ]);
                assert_eq!(offload_mode, MeshOffloadModeArg::Auto);
                assert_eq!(peer_timeout_secs, 45);
            }
            other => panic!("expected StoreAction::ServeGrpc, got {other:?}"),
        }
    }

    #[test]
    fn compat_nix_store_and_nix_prefetch_url_parse_verbatim() {
        let nix_store_query = parse_eval_args(&[
            "mantle",
            "compat",
            "nix-store",
            "--query",
            "--requisites",
            "/nix/store/00000000000000000000000000000000-hello",
        ])
        .expect("compat nix-store --query must parse");
        match nix_store_query.command {
            Command::Compat {
                command: CompatCommand::NixStore { args },
            } => assert_eq!(args, vec![
                OsString::from("--query"),
                OsString::from("--requisites"),
                OsString::from("/nix/store/00000000000000000000000000000000-hello"),
            ]),
            other => panic!("expected CompatCommand::NixStore, got {other:?}"),
        }

        let nix_store_help = parse_eval_args(&["mantle", "compat", "nix-store", "--help"])
            .expect("compat nix-store --help must pass through");
        match nix_store_help.command {
            Command::Compat {
                command: CompatCommand::NixStore { args },
            } => assert_eq!(args, vec![OsString::from("--help")]),
            other => panic!("expected CompatCommand::NixStore, got {other:?}"),
        }

        let prefetch = parse_eval_args(&[
            "mantle",
            "compat",
            "nix-prefetch-url",
            "--type",
            "sha256",
            "--unpack",
            "--print-path",
            "https://example.invalid/archive.tar.gz",
        ])
        .expect("compat nix-prefetch-url must parse");
        match prefetch.command {
            Command::Compat {
                command: CompatCommand::NixPrefetchUrl { args },
            } => assert_eq!(args, vec![
                OsString::from("--type"),
                OsString::from("sha256"),
                OsString::from("--unpack"),
                OsString::from("--print-path"),
                OsString::from("https://example.invalid/archive.tar.gz"),
            ]),
            other => panic!("expected CompatCommand::NixPrefetchUrl, got {other:?}"),
        }

        let prefetch_help = parse_eval_args(&["mantle", "compat", "nix-prefetch-url", "--help"])
            .expect("compat nix-prefetch-url --help must pass through");
        match prefetch_help.command {
            Command::Compat {
                command: CompatCommand::NixPrefetchUrl { args },
            } => assert_eq!(args, vec![OsString::from("--help")]),
            other => panic!("expected CompatCommand::NixPrefetchUrl, got {other:?}"),
        }
    }

    #[test]
    fn nixpkgs_index_sync_parses_catalogs_and_attrs() {
        let minimal =
            parse_eval_args(&["mantle", "nixpkgs-index", "sync"]).expect("nixpkgs-index sync defaults must parse");
        match minimal.command {
            Command::NixpkgsIndex {
                command:
                    NixpkgsIndexCommand::Sync {
                        system,
                        catalogs,
                        output,
                        offline,
                        attrs,
                    },
            } => {
                assert_eq!(system, None);
                assert!(catalogs.is_empty());
                assert_eq!(output, None);
                assert!(!offline);
                assert!(attrs.is_empty());
            }
            other => panic!("expected NixpkgsIndexCommand::Sync, got {other:?}"),
        }

        let full = parse_eval_args(&[
            "mantle",
            "nixpkgs-index",
            "sync",
            "--system",
            "x86_64-linux",
            "--catalog",
            "/etc/onixos/packages.json",
            "--catalog",
            "/tmp/extra-catalog.json",
            "--output",
            "/tmp/index.json",
            "--offline",
            "ripgrep",
            "fastfetch",
            "cowsay",
        ])
        .expect("nixpkgs-index sync with all flags must parse");
        match full.command {
            Command::NixpkgsIndex {
                command:
                    NixpkgsIndexCommand::Sync {
                        system,
                        catalogs,
                        output,
                        offline,
                        attrs,
                    },
            } => {
                assert_eq!(system.as_deref(), Some("x86_64-linux"));
                assert_eq!(catalogs, vec![
                    PathBuf::from("/etc/onixos/packages.json"),
                    PathBuf::from("/tmp/extra-catalog.json"),
                ]);
                assert_eq!(output, Some(PathBuf::from("/tmp/index.json")));
                assert!(offline);
                assert_eq!(attrs, vec!["ripgrep".to_string(), "fastfetch".to_string(), "cowsay".to_string()]);
            }
            other => panic!("expected NixpkgsIndexCommand::Sync, got {other:?}"),
        }
    }

    #[test]
    fn store_serve_nix_daemon_parses_defaults_and_flags() {
        let default_daemon = parse_eval_args(&["mantle", "store", "serve-nix-daemon"])
            .expect("store serve-nix-daemon defaults must parse");
        match default_daemon.command {
            Command::Store {
                action:
                    StoreAction::ServeNixDaemon {
                        socket,
                        host_store,
                        substituters,
                        trusted_public_keys,
                        trusted,
                        build_logs_dir,
                        quorum_threshold,
                        quorum_peers,
                        offload_mode,
                        peer_timeout_secs,
                    },
            } => {
                assert_eq!(socket, None);
                assert_eq!(host_store, None);
                assert!(substituters.is_empty());
                assert!(trusted_public_keys.is_empty());
                assert!(!trusted);
                assert_eq!(build_logs_dir, None);
                assert_eq!(quorum_threshold, 1);
                assert!(quorum_peers.is_empty());
                assert_eq!(offload_mode, MeshOffloadModeArg::LocalOnly);
                assert_eq!(peer_timeout_secs, 120);
            }
            other => panic!("expected StoreAction::ServeNixDaemon, got {other:?}"),
        }

        let full_daemon = parse_eval_args(&[
            "mantle",
            "store",
            "serve-nix-daemon",
            "--socket",
            "/run/user/1000/mantle-nix-daemon.sock",
            "--host-store",
            "/nix/store",
            "--substituter",
            "https://cache.nixos.org",
            "--trusted-public-key",
            "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=",
            "--trusted",
            "--build-logs-dir",
            "/tmp/nix-logs",
            "--quorum-threshold",
            "2",
            "--quorum-peer",
            "grpc://10.0.0.2:50051",
            "--offload-mode",
            "always",
            "--peer-timeout-secs",
            "60",
        ])
        .expect("store serve-nix-daemon with flags must parse");
        match full_daemon.command {
            Command::Store {
                action:
                    StoreAction::ServeNixDaemon {
                        socket,
                        host_store,
                        substituters,
                        trusted_public_keys,
                        trusted,
                        build_logs_dir,
                        quorum_threshold,
                        quorum_peers,
                        offload_mode,
                        peer_timeout_secs,
                    },
            } => {
                assert_eq!(socket, Some(PathBuf::from("/run/user/1000/mantle-nix-daemon.sock")));
                assert_eq!(host_store, Some(PathBuf::from("/nix/store")));
                assert_eq!(substituters, vec!["https://cache.nixos.org".to_string()]);
                assert_eq!(trusted_public_keys, vec![
                    "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=".to_string()
                ]);
                assert!(trusted);
                assert_eq!(build_logs_dir, Some(PathBuf::from("/tmp/nix-logs")));
                assert_eq!(quorum_threshold, 2);
                assert_eq!(quorum_peers, vec!["grpc://10.0.0.2:50051".to_string()]);
                assert_eq!(offload_mode, MeshOffloadModeArg::Always);
                assert_eq!(peer_timeout_secs, 60);
            }
            other => panic!("expected StoreAction::ServeNixDaemon, got {other:?}"),
        }
    }

    #[test]
    fn leapfrog_cli_subcommands_parse_and_command_debug_assert_passes() {
        use clap::CommandFactory;
        std::thread::Builder::new()
            .stack_size(8 * 1024 * 1024)
            .spawn(|| Args::command().debug_assert())
            .expect("spawn debug_assert thread")
            .join()
            .expect("Args::command().debug_assert() must pass");

        // 1. store lazy-mount
        let lazy_mount = parse_eval_args(&[
            "mantle",
            "store",
            "lazy-mount",
            "--mountpoint",
            "/tmp/lazy-nix-store",
            "--substituter",
            "https://cache.nixos.org",
            "--trusted-public-key",
            "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=",
            "--threads",
            "8",
            "--prefetch-background",
            "/nix/store/00000000000000000000000000000000-hello",
        ])
        .expect("store lazy-mount must parse");
        match lazy_mount.command {
            Command::Store {
                action:
                    StoreAction::LazyMount {
                        mountpoint,
                        substituters,
                        trusted_public_keys,
                        threads,
                        prefetch_background,
                        store_paths,
                    },
            } => {
                assert_eq!(mountpoint, PathBuf::from("/tmp/lazy-nix-store"));
                assert_eq!(substituters, vec!["https://cache.nixos.org".to_string()]);
                assert_eq!(trusted_public_keys, vec![
                    "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=".to_string()
                ]);
                assert_eq!(threads, 8);
                assert!(prefetch_background);
                assert_eq!(store_paths, vec!["/nix/store/00000000000000000000000000000000-hello".to_string()]);
            }
            other => panic!("expected StoreAction::LazyMount, got {other:?}"),
        }

        // 2. rust-cache activate
        let activate = parse_eval_args(&[
            "mantle",
            "rust-cache",
            "activate",
            "--format",
            "fish",
            "--peer",
            "http://100.64.0.10:7780",
            "--peer",
            "http://100.64.0.11:7780",
            "--no-early-cutoff",
            "--no-canonical-elf",
            "--quorum-peers",
            "2",
        ])
        .expect("rust-cache activate must parse");
        match activate.command {
            Command::RustCache {
                action:
                    RustCacheAction::Activate {
                        format,
                        peers,
                        no_early_cutoff,
                        no_canonical_elf,
                        quorum_peers,
                    },
            } => {
                assert_eq!(format, "fish");
                assert_eq!(peers, vec![
                    "http://100.64.0.10:7780".to_string(),
                    "http://100.64.0.11:7780".to_string(),
                ]);
                assert!(no_early_cutoff);
                assert!(no_canonical_elf);
                assert_eq!(quorum_peers, 2);
            }
            other => panic!("expected RustCacheAction::Activate, got {other:?}"),
        }

        // 3. rust-cache fleet-status
        let fleet_status = parse_eval_args(&[
            "mantle",
            "--json",
            "rust-cache",
            "fleet-status",
            "--peer",
            "http://100.64.0.10:7780",
        ])
        .expect("rust-cache fleet-status must parse");
        assert!(fleet_status.json);
        match fleet_status.command {
            Command::RustCache {
                action: RustCacheAction::FleetStatus { peers },
            } => {
                assert_eq!(peers, vec!["http://100.64.0.10:7780".to_string()]);
            }
            other => panic!("expected RustCacheAction::FleetStatus, got {other:?}"),
        }
    }

    #[test]
    fn store_lazy_hydrate_and_publish_user_store_parse_flags() {
        let lazy = parse_eval_args(&[
            "mantle",
            "store",
            "lazy-hydrate",
            "--substituter",
            "https://cache.nixos.org",
            "--trusted-public-key",
            "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=",
            "--mount-plan",
            "/tmp/lazy-store",
            "--json",
            "/nix/store/00000000000000000000000000000000-hello",
            "/nix/store/11111111111111111111111111111111-world",
        ])
        .expect("store lazy-hydrate must parse");
        assert!(lazy.json);
        match lazy.command {
            Command::Store {
                action:
                    StoreAction::LazyHydrate {
                        substituters,
                        trusted_public_keys,
                        mount_plan,
                        store_paths,
                    },
            } => {
                assert_eq!(substituters, vec!["https://cache.nixos.org".to_string()]);
                assert_eq!(trusted_public_keys, vec![
                    "cache.nixos.org-1:6NCHdD59X431o0gWypbMrAURkbJ16ZPMQFGspcDShjY=".to_string()
                ]);
                assert_eq!(mount_plan, Some(PathBuf::from("/tmp/lazy-store")));
                assert_eq!(store_paths, vec![
                    "/nix/store/00000000000000000000000000000000-hello".to_string(),
                    "/nix/store/11111111111111111111111111111111-world".to_string(),
                ]);
            }
            other => panic!("expected StoreAction::LazyHydrate, got {other:?}"),
        }

        let publish = parse_eval_args(&[
            "mantle",
            "store",
            "publish-user-store",
            "--cache-dir",
            "/tmp/lan-cache",
            "--signing-key",
            "/tmp/cache.sec",
            "/nix/store/00000000000000000000000000000000-hello",
        ])
        .expect("store publish-user-store must parse");
        match publish.command {
            Command::Store {
                action:
                    StoreAction::PublishUserStore {
                        cache_dir,
                        signing_key,
                        paths,
                    },
            } => {
                assert_eq!(cache_dir, PathBuf::from("/tmp/lan-cache"));
                assert_eq!(signing_key, Some(PathBuf::from("/tmp/cache.sec")));
                assert_eq!(paths, vec!["/nix/store/00000000000000000000000000000000-hello".to_string()]);
            }
            other => panic!("expected StoreAction::PublishUserStore, got {other:?}"),
        }
    }

    #[test]
    fn store_add_path_and_adopt_parse_flags() {
        let add_path = parse_eval_args(&[
            "mantle",
            "store",
            "add-path",
            "--name",
            "source-tree",
            "/tmp/src",
            "--export",
            "--assert-static-elf64",
            "--verify-elf-arch",
            "x86_64",
            "--stamp-provenance",
            "--json",
        ])
        .expect("store add-path must parse");
        assert!(add_path.json);
        match add_path.command {
            Command::Store {
                action:
                    StoreAction::AddPath {
                        name,
                        export,
                        assert_static_elf64,
                        verify_elf_arch,
                        stamp_provenance,
                        path,
                    },
            } => {
                assert_eq!(name.as_deref(), Some("source-tree"));
                assert!(export);
                assert!(assert_static_elf64);
                assert_eq!(verify_elf_arch, Some(crunch_store::Elf64TargetArch::X86_64));
                assert!(stamp_provenance);
                assert_eq!(path, PathBuf::from("/tmp/src"));
            }
            other => panic!("expected StoreAction::AddPath, got {other:?}"),
        }

        let adopt = parse_eval_args(&[
            "mantle",
            "store",
            "adopt",
            "/nix/store/00000000000000000000000000000000-a",
            "/nix/store/11111111111111111111111111111111-b",
            "--json",
        ])
        .expect("store adopt must parse");
        assert!(adopt.json);
        match adopt.command {
            Command::Store {
                action: StoreAction::Adopt { paths },
            } => {
                assert_eq!(paths, vec![
                    "/nix/store/00000000000000000000000000000000-a".to_string(),
                    "/nix/store/11111111111111111111111111111111-b".to_string(),
                ]);
            }
            other => panic!("expected StoreAction::Adopt, got {other:?}"),
        }

        let relocate = parse_eval_args(&[
            "mantle",
            "store",
            "relocate",
            "/nix/store/0000000000000000000000000000000a-demo",
            "--dest-store",
            "/mantle/store",
            "--stamp-hw-kind",
            "tpm2",
            "--preserve-basename",
            "--state-dir",
            "/tmp/mantle-state",
            "--json",
        ])
        .expect("store relocate must parse");
        assert!(relocate.json);
        assert_eq!(relocate.state_dir, Some(PathBuf::from("/tmp/mantle-state")));
        match relocate.command {
            Command::Store {
                action:
                    StoreAction::Relocate {
                        source_path,
                        dest_store,
                        stamp_hw_kind,
                        preserve_basename,
                        ..
                    },
            } => {
                assert_eq!(source_path, PathBuf::from("/nix/store/0000000000000000000000000000000a-demo"));
                assert_eq!(dest_store, PathBuf::from("/mantle/store"));
                assert_eq!(stamp_hw_kind.as_deref(), Some("tpm2"));
                assert!(preserve_basename);
            }
            other => panic!("expected StoreAction::Relocate, got {other:?}"),
        }

        let relocate_alias = parse_eval_args(&[
            "mantle",
            "store",
            "relocate-closure",
            "/nix/store/0000000000000000000000000000000a-demo",
        ])
        .expect("store relocate-closure alias must parse");
        assert!(matches!(relocate_alias.command, Command::Store {
            action: StoreAction::Relocate { .. }
        }));

        let graduate = parse_eval_args(&[
            "mantle",
            "store",
            "graduate-closure",
            "/nix/store/0000000000000000000000000000000a-demo",
            "--dest-store",
            "/mantle/store",
            "--stamp-hw-kind",
            "tpm2",
            "--allowlist-out",
            "/tmp/trusted-digests.txt",
            "--jobs",
            "4",
            "--state-dir",
            "/tmp/mantle-state",
            "--json",
        ])
        .expect("store graduate-closure must parse");
        assert!(graduate.json);
        assert_eq!(graduate.state_dir, Some(PathBuf::from("/tmp/mantle-state")));
        match graduate.command {
            Command::Store {
                action:
                    StoreAction::GraduateClosure {
                        root_paths,
                        dest_store,
                        stamp_hw_kind,
                        allowlist_out,
                        jobs,
                        ..
                    },
            } => {
                assert_eq!(root_paths, vec![PathBuf::from("/nix/store/0000000000000000000000000000000a-demo")]);
                assert_eq!(dest_store, PathBuf::from("/mantle/store"));
                assert_eq!(stamp_hw_kind.as_deref(), Some("tpm2"));
                assert_eq!(allowlist_out, Some(PathBuf::from("/tmp/trusted-digests.txt")));
                assert_eq!(jobs, Some(4));
            }
            other => panic!("expected StoreAction::GraduateClosure, got {other:?}"),
        }

        let verify_tcb = parse_eval_args(&[
            "mantle",
            "store",
            "verify-tcb",
            "--ca-dir",
            "/tmp/fleet-tcb",
            "--expected-manifest-blake3",
            "1111111111111111111111111111111111111111111111111111111111111111",
            "--emit-rising-tide-receipt",
            "/tmp/tcb-receipt.json",
            "--provenance-class",
            "fresh_physical_host",
            "--host",
            "leviathan",
            "--repo-rev",
            "a5acc317f",
            "--json",
        ])
        .expect("store verify-tcb must parse");
        assert!(verify_tcb.json);
        match verify_tcb.command {
            Command::Store {
                action:
                    StoreAction::VerifyTcb {
                        ca_dir,
                        expected_manifest_blake3,
                        emit_rising_tide_receipt,
                        provenance_class,
                        host,
                        repo_rev,
                    },
            } => {
                assert_eq!(ca_dir, PathBuf::from("/tmp/fleet-tcb"));
                assert_eq!(
                    expected_manifest_blake3.as_deref(),
                    Some("1111111111111111111111111111111111111111111111111111111111111111")
                );
                assert_eq!(emit_rising_tide_receipt, Some(PathBuf::from("/tmp/tcb-receipt.json")));
                assert_eq!(provenance_class.as_deref(), Some("fresh_physical_host"));
                assert_eq!(host.as_deref(), Some("leviathan"));
                assert_eq!(repo_rev.as_deref(), Some("a5acc317f"));
            }
            other => panic!("expected StoreAction::VerifyTcb, got {other:?}"),
        }

        let verify_guest = parse_eval_args(&[
            "mantle",
            "store",
            "verify-guest-image",
            "--manifest",
            "/tmp/guest-manifest.json",
            "--emit-rising-tide-receipt",
            "/tmp/guest-receipt.json",
            "--json",
        ])
        .expect("store verify-guest-image must parse");
        assert!(verify_guest.json);
        match verify_guest.command {
            Command::Store {
                action:
                    StoreAction::VerifyGuestImage {
                        manifest,
                        store_root,
                        emit_rising_tide_receipt,
                        provenance_class,
                        host,
                        repo_rev,
                    },
            } => {
                assert_eq!(manifest, PathBuf::from("/tmp/guest-manifest.json"));
                assert!(store_root.is_none());
                assert_eq!(emit_rising_tide_receipt, Some(PathBuf::from("/tmp/guest-receipt.json")));
                assert!(provenance_class.is_none());
                assert!(host.is_none());
                assert!(repo_rev.is_none());
            }
            other => panic!("expected StoreAction::VerifyGuestImage, got {other:?}"),
        }
    }

    #[test]
    fn nix_index_subcommands_parse_locate_build_sync_and_hook() {
        let locate = parse_eval_args(&["mantle", "nix-index", "locate", "--json", "--", "rg"])
            .expect("nix-index locate must parse");
        assert!(locate.json);
        match locate.command {
            Command::NixIndex {
                command: NixIndexCommand::Locate { system, index, binary },
            } => {
                assert_eq!(system, None);
                assert_eq!(index, None);
                assert_eq!(binary, "rg");
            }
            other => panic!("expected NixIndexCommand::Locate, got {other:?}"),
        }

        let build = parse_eval_args(&[
            "mantle",
            "nix-index",
            "build",
            "--store-dir",
            "/nix/store",
            "--store-dir",
            "/tmp/user-store",
            "--catalog",
            "/etc/onixos/packages.json",
            "--output",
            "/tmp/nix-index.json",
        ])
        .expect("nix-index build must parse");
        match build.command {
            Command::NixIndex {
                command:
                    NixIndexCommand::Build {
                        store_dir,
                        catalog,
                        output,
                        system,
                    },
            } => {
                assert_eq!(store_dir, vec![PathBuf::from("/nix/store"), PathBuf::from("/tmp/user-store")]);
                assert_eq!(catalog, vec![PathBuf::from("/etc/onixos/packages.json")]);
                assert_eq!(output, Some(PathBuf::from("/tmp/nix-index.json")));
                assert_eq!(system, None);
            }
            other => panic!("expected NixIndexCommand::Build, got {other:?}"),
        }

        let sync = parse_eval_args(&[
            "mantle",
            "nix-index",
            "sync",
            "--url",
            "file:///tmp/index-x86_64-linux",
            "--output",
            "/tmp/synced.json",
        ])
        .expect("nix-index sync must parse");
        match sync.command {
            Command::NixIndex {
                command: NixIndexCommand::Sync { url, output, system },
            } => {
                assert_eq!(url.as_deref(), Some("file:///tmp/index-x86_64-linux"));
                assert_eq!(output, Some(PathBuf::from("/tmp/synced.json")));
                assert_eq!(system, None);
            }
            other => panic!("expected NixIndexCommand::Sync, got {other:?}"),
        }

        for shell in ["bash", "zsh", "fish"] {
            let hook = parse_eval_args(&["mantle", "nix-index", "hook", shell]).expect("nix-index hook must parse");
            match hook.command {
                Command::NixIndex {
                    command: NixIndexCommand::Hook { shell: parsed_shell },
                } => assert_eq!(parsed_shell, shell),
                other => panic!("expected NixIndexCommand::Hook, got {other:?}"),
            }
        }
    }

    #[test]
    fn migrate_flake_and_build_fix_hashes_parse_cleanly() {
        let migrate_default = parse_eval_args(&["mantle", "migrate-flake"]).expect("migrate-flake defaults must parse");
        match migrate_default.command {
            Command::MigrateFlake {
                output, name, force, ..
            } => {
                assert_eq!(output, None);
                assert_eq!(name, None);
                assert!(!force);
            }
            other => panic!("expected Command::MigrateFlake, got {other:?}"),
        }

        let migrate_full = parse_eval_args(&[
            "mantle",
            "migrate-flake",
            "--output",
            "custom.ncl",
            "--name",
            "dev",
            "--force",
        ])
        .expect("migrate-flake with flags must parse");
        match migrate_full.command {
            Command::MigrateFlake {
                output, name, force, ..
            } => {
                assert_eq!(output, Some(PathBuf::from("custom.ncl")));
                assert_eq!(name.as_deref(), Some("dev"));
                assert!(force);
            }
            other => panic!("expected Command::MigrateFlake, got {other:?}"),
        }

        let build_fix =
            parse_eval_args(&["mantle", "build", "pkg.ncl", "--fix-hashes"]).expect("build --fix-hashes must parse");
        match build_fix.command {
            Command::Build {
                file, fix, fix_hashes, ..
            } => {
                assert_eq!(file, Some(PathBuf::from("pkg.ncl")));
                assert!(!fix);
                assert!(fix_hashes);
            }
            other => panic!("expected Command::Build, got {other:?}"),
        }

        assert!(
            parse_eval_args(&["mantle", "build", "pkg.ncl", "--fix-hashes", "--watch"]).is_err(),
            "build --fix-hashes must conflict with --watch"
        );
        std::thread::Builder::new()
            .stack_size(8 * 1024 * 1024)
            .spawn(|| Args::command().debug_assert())
            .expect("spawn debug_assert thread")
            .join()
            .expect("Args::command().debug_assert() must pass without flag conflicts");
    }

    #[test]
    fn fzak_tier1_store_subcommands_parse_and_debug_assert() {
        let omnibin = parse_eval_args(&[
            "mantle",
            "store",
            "omnibin-mount",
            "--mountpoint",
            "/tmp/omnibin",
            "--index",
            "/tmp/index.json",
            "--mantle-bin",
            "/usr/local/bin/mantle",
            "--store-prefix",
            "/nix/store",
            "--threads",
            "2",
        ])
        .expect("store omnibin-mount must parse");
        match omnibin.command {
            Command::Store {
                action:
                    StoreAction::OmnibinMount {
                        mountpoint,
                        index,
                        mantle_bin,
                        store_prefix,
                        threads,
                    },
            } => {
                assert_eq!(mountpoint, PathBuf::from("/tmp/omnibin"));
                assert_eq!(index, Some(PathBuf::from("/tmp/index.json")));
                assert_eq!(mantle_bin, Some(PathBuf::from("/usr/local/bin/mantle")));
                assert_eq!(store_prefix, "/nix/store");
                assert_eq!(threads, 2);
            }
            other => panic!("expected StoreAction::OmnibinMount, got {other:?}"),
        }

        let sandbox_hash = parse_eval_args(&[
            "mantle",
            "--json",
            "store",
            "sandbox-hash",
            "--sandbox-mode",
            "namespace",
            "--network-mode",
            "none",
            "--mount",
            "/nix/store",
        ])
        .expect("store sandbox-hash must parse");
        assert!(sandbox_hash.json);
        match sandbox_hash.command {
            Command::Store {
                action:
                    StoreAction::SandboxHash {
                        sandbox_mode,
                        network_mode,
                        mounted_host_paths,
                    },
            } => {
                assert_eq!(sandbox_mode, "namespace");
                assert_eq!(network_mode, "none");
                assert_eq!(mounted_host_paths, vec![PathBuf::from("/nix/store")]);
            }
            other => panic!("expected StoreAction::SandboxHash, got {other:?}"),
        }

        let shrinkwrap = parse_eval_args(&[
            "mantle",
            "store",
            "elf-shrinkwrap",
            "/bin/sh",
            "--store-prefix",
            "/nix/store",
            "--storeld",
        ])
        .expect("store elf-shrinkwrap must parse");
        match shrinkwrap.command {
            Command::Store {
                action:
                    StoreAction::ElfShrinkwrap {
                        elf_path,
                        store_prefix,
                        storeld,
                    },
            } => {
                assert_eq!(elf_path, PathBuf::from("/bin/sh"));
                assert_eq!(store_prefix, "/nix/store");
                assert!(storeld);
            }
            other => panic!("expected StoreAction::ElfShrinkwrap, got {other:?}"),
        }

        let stamp = parse_eval_args(&[
            "mantle",
            "store",
            "elf-stamp-provenance",
            "/tmp/app",
            "--payload",
            "{\"drv\":\"abc\"}",
        ])
        .expect("store elf-stamp-provenance must parse");
        match stamp.command {
            Command::Store {
                action:
                    StoreAction::ElfStampProvenance {
                        elf_path,
                        payload,
                        payload_file,
                    },
            } => {
                assert_eq!(elf_path, PathBuf::from("/tmp/app"));
                assert_eq!(payload.as_deref(), Some("{\"drv\":\"abc\"}"));
                assert!(payload_file.is_none());
            }
            other => panic!("expected StoreAction::ElfStampProvenance, got {other:?}"),
        }

        assert!(
            parse_eval_args(&[
                "mantle",
                "store",
                "elf-stamp-provenance",
                "/tmp/app",
                "--payload",
                "a",
                "--payload-file",
                "/tmp/p",
            ])
            .is_err(),
            "--payload and --payload-file must conflict"
        );

        let read_prov = parse_eval_args(&["mantle", "store", "elf-read-provenance", "/tmp/app"])
            .expect("store elf-read-provenance must parse");
        match read_prov.command {
            Command::Store {
                action: StoreAction::ElfReadProvenance { elf_path },
            } => {
                assert_eq!(elf_path, PathBuf::from("/tmp/app"));
            }
            other => panic!("expected StoreAction::ElfReadProvenance, got {other:?}"),
        }

        std::thread::Builder::new()
            .stack_size(8 * 1024 * 1024)
            .spawn(|| Args::command().debug_assert())
            .expect("spawn debug_assert thread")
            .join()
            .expect("Args::command().debug_assert() must pass");
    }

    #[test]
    fn ux_100x_commands_parse_and_debug_assert() {
        assert!(parse_eval_args(&["mantle", "try", "rg", "--", "--version"]).is_ok());
        assert!(parse_eval_args(&["mantle", "x", "jq"]).is_ok());
        assert!(parse_eval_args(&["mantle", "search", "ripgrep", "--limit", "10"]).is_ok());
        assert!(parse_eval_args(&["mantle", "add", "jq", "ripgrep", "--init"]).is_ok());
        assert!(parse_eval_args(&["mantle", "rm", "jq"]).is_ok());
        assert!(parse_eval_args(&["mantle", "setup", "--apply", "--omnibin"]).is_ok());
        assert!(parse_eval_args(&["mantle", "status"]).is_ok());
        assert!(parse_eval_args(&["mantle", "tree", "/nix/store/demo", "--depth", "3"]).is_ok());
        assert!(parse_eval_args(&["mantle", "diff", "/nix/store/a", "/nix/store/b"]).is_ok());
        assert!(parse_eval_args(&["mantle", "mount", "omnibin", "--mountpoint", "/tmp/o"]).is_ok());
        assert!(parse_eval_args(&["mantle", "serve", "grpc", "--quorum-threshold", "2"]).is_ok());
        assert!(
            parse_eval_args(&[
                "mantle",
                "serve",
                "mesh",
                "--bind-port",
                "4433",
                "--fleet-config",
                "/etc/kiln/iroh-fleet.json",
            ])
            .is_ok()
        );
        assert!(parse_eval_args(&["mantle", "share", "./artifact.tar"]).is_ok());
        assert!(parse_eval_args(&["mantle", "pull", "blobdemo", "--out", "/tmp/out.tar"]).is_ok());
        assert!(
            parse_eval_args(&[
                "mantle",
                "pull",
                "blobdemo",
                "-o",
                "/tmp/out",
                "--range",
                "0:4096",
                "--repeats",
                "3",
            ])
            .is_ok()
        );
        assert!(parse_eval_args(&["mantle", "elf", "shrinkwrap", "/bin/sh", "--storeld"]).is_ok());
        assert!(
            parse_eval_args(&[
                "mantle",
                "elf",
                "make-relocatable",
                "--mode",
                "origin",
                "/tmp/app",
                "--json",
            ])
            .is_ok()
        );
        assert!(
            parse_eval_args(&[
                "mantle",
                "elf",
                "make-relocatable",
                "--mode",
                "prefix",
                "--dest-store",
                "/mantle/store",
                "--dir",
                "/tmp/entry",
                "--json",
            ])
            .is_ok()
        );
        assert!(
            parse_eval_args(&[
                "mantle",
                "elf",
                "storeld-emit",
                "--lib",
                "/mantle/store/a-foo/lib/libfoo.so",
                "--arch",
                "aarch64",
                "--origin-relative",
                "--out-asm",
                "/tmp/stubs.s",
                "--out-c-loader",
                "/tmp/loader.c",
                "--stamp-binary",
                "/tmp/app",
                "--json",
            ])
            .is_ok()
        );
        assert!(
            parse_eval_args(&[
                "mantle",
                "elf",
                "storeld-bench",
                "--libs",
                "2",
                "--symbols-per-lib",
                "8",
                "--json",
            ])
            .is_ok()
        );
        assert!(parse_eval_args(&["mantle", "completions", "fish"]).is_ok());
        assert!(parse_eval_args(&["mantle", "_complete", "subcommands", "se"]).is_ok());
        assert!(
            parse_eval_args(&[
                "mantle",
                "query",
                "rdeps(//..., //crates/crunch-store:crunch-store)",
                "--dot"
            ])
            .is_ok()
        );
        assert!(parse_eval_args(&["mantle", "ide", "rust-project", "--out", "/tmp/rust-project.json"]).is_ok());
        assert!(
            parse_eval_args(&[
                "mantle",
                "mount",
                "virtual",
                "--manifest",
                "/tmp/m.json",
                "--mountpoint",
                "/tmp/v"
            ])
            .is_ok()
        );
        assert!(
            parse_eval_args(&[
                "mantle",
                "mount",
                "bao-range",
                "--manifest",
                "/tmp/b.json",
                "--mountpoint",
                "/tmp/r"
            ])
            .is_ok()
        );
        assert!(parse_eval_args(&["mantle", "serve", "daemon", "--emit-systemd-user"]).is_ok());
        assert!(parse_eval_args(&["mantle", "elf", "abi", "/bin/sh"]).is_ok());
        assert!(parse_eval_args(&["mantle", "elf", "abi-diff", "/lib/a.so", "/lib/b.so"]).is_ok());
        assert!(parse_eval_args(&["mantle", "verify", "/bin/sh", "--min-quorum", "2"]).is_ok());
        assert!(parse_eval_args(&["mantle", "debug", "/tmp/replay.json", "--run", "--", "/bin/true"]).is_ok());
        assert!(parse_eval_args(&["mantle", "platform", "--service-manifest", "launchd"]).is_ok());
        assert!(parse_eval_args(&["mantle", "daemon", "status"]).is_ok());
        assert!(parse_eval_args(&["mantle", "daemon", "build", "--out", "/tmp/out", "--stamp-provenance"]).is_ok());
        assert!(parse_eval_args(&["mantle", "ide", "cargo-graph"]).is_ok());
        assert!(parse_eval_args(&["mantle", "test-cached", "--name", "smoke", "--", "/bin/true"]).is_ok());
        assert!(parse_eval_args(&["mantle", "plumbing"]).is_ok());
        // Hidden plumbing commands remain 100% callable for backwards compatibility.
        assert!(parse_eval_args(&["mantle", "migrate-flake"]).is_ok());
        assert!(parse_eval_args(&["mantle", "nix-index", "locate", "jq"]).is_ok());

        std::thread::Builder::new()
            .stack_size(8 * 1024 * 1024)
            .spawn(|| Args::command().debug_assert())
            .expect("spawn debug_assert thread")
            .join()
            .expect("Args::command().debug_assert() must pass");
    }
}
