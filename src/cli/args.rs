#![forbid(unsafe_code)]

use std::ffi::OsString;
use std::net::SocketAddr;
use std::path::PathBuf;

use clap::Parser;
use clap::Subcommand;
use clap::ValueEnum;

use super::SOURCE_BUILT_FIXED_POINT_DISK_BYTES_MAX_DEFAULT;
use super::SOURCE_BUILT_FIXED_POINT_ELAPSED_SECONDS_MAX_DEFAULT;
use super::SOURCE_BUILT_FIXED_POINT_PROTECTED_EXEC_EVENTS_MAX_DEFAULT;
use super::SOURCE_BUILT_FIXED_POINT_SOURCE_RECORDS_MAX_DEFAULT;
use crate::bootstrap_parity;
use crate::cargo_build_bundle_cmd;
use crate::cargo_import_cli;
use crate::catalog_cmd;
use crate::eval_daemon_cmd;
use crate::filegen_cmd;
use crate::foreign_import_cmd::ForeignImportAction;
use crate::frontend_artifact_export;
use crate::mantlepkgs_cmd::MantlepkgsAction;
use crate::nickel_export;
use crate::nix_free_demo_cmd::NixFreeDemoAction;
#[cfg(target_os = "linux")]
use crate::nix_gateway;
use crate::operator_diagnostics::DoctorProfile;
use crate::p2p_pool_offload;
use crate::pin_import;
use crate::profile_cli;
use crate::remote_build;
use crate::remote_service_secrets;
use crate::rust_plan;
use crate::store_delta_cmd::StoreDeltaAction;
use crate::test_cli;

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

pub(crate) type RustLocalCacheMode = mantle_application_contract::SharedCacheMode;

pub(crate) type RustSharedCacheMode = RustLocalCacheMode;

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum OperatorContractMode {
    RawDescriptors,
    Catalog,
    Reference,
    Workflow,
    Check,
}

pub(crate) type MeshOffloadModeArg = crate::nix_grpc_builder::MeshOffloadMode;

impl crate::nix_grpc_builder::MeshOffloadMode {
    pub(crate) fn into_mesh_offload_mode(self) -> crate::nix_grpc_builder::MeshOffloadMode {
        self
    }
}

fn enum_value_parser<T: Copy + Send + Sync + 'static>(
    variants: &'static [(&'static str, T)],
) -> impl clap::builder::TypedValueParser<Value = T> {
    use clap::builder::TypedValueParser as _;
    clap::builder::PossibleValuesParser::new(variants.iter().map(|(name, _)| *name)).map(move |value| {
        variants
            .iter()
            .find_map(|(name, variant)| (*name == value).then_some(*variant))
            .expect("clap validated possible value")
    })
}

fn rust_local_cache_mode_parser() -> impl clap::builder::TypedValueParser<Value = RustLocalCacheMode> {
    enum_value_parser(&[
        ("off", RustLocalCacheMode::Off),
        ("read", RustLocalCacheMode::Read),
        ("read-write", RustLocalCacheMode::ReadWrite),
    ])
}

fn mesh_offload_mode_parser() -> impl clap::builder::TypedValueParser<Value = MeshOffloadModeArg> {
    enum_value_parser(&[
        ("local-only", MeshOffloadModeArg::LocalOnly),
        ("auto", MeshOffloadModeArg::Auto),
        ("always", MeshOffloadModeArg::Always),
    ])
}

fn attest_policy_profile_parser() -> impl clap::builder::TypedValueParser<Value = AttestPolicyProfileArg> {
    enum_value_parser(&[
        ("self-proof-only", AttestPolicyProfileArg::SelfProofOnly),
        ("optional-witness", AttestPolicyProfileArg::OptionalWitness),
        ("single-witness", AttestPolicyProfileArg::SingleWitness),
        ("witness-quorum", AttestPolicyProfileArg::WitnessQuorum),
    ])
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

#[derive(clap::Args, Debug)]
pub(crate) struct BuildCommandArgs {
    /// Path to a .ncl file, or .#name selector, or omit for project default
    pub(crate) file: Option<PathBuf>,

    /// Additional import paths for Nickel
    #[arg(long = "import-path", short = 'I')]
    pub(crate) import_paths: Vec<PathBuf>,

    /// Auto-fix FOD hash mismatches by rewriting the .ncl source
    #[arg(long)]
    pub(crate) fix: bool,

    /// Automatically rewrite FOD hash mismatches in the .ncl source and retry the build (up to
    /// 3 passes)
    #[arg(long)]
    pub(crate) fix_hashes: bool,

    /// Show planned per-root actions without building or mutating local store state
    #[arg(long)]
    pub(crate) plan: bool,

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
    pub(crate) watch: bool,

    /// Reuse independent imported root evaluations within the local watch session
    #[arg(long, requires = "watch")]
    pub(crate) incremental: bool,

    /// Require imported source state for selected roots before planning or building
    #[arg(long)]
    pub(crate) offline_source_preflight: bool,

    /// Signed store catalog of all lock-driven child fixed-output sources
    #[arg(long, requires = "offline_source_manifest_blake3",
          conflicts_with_all = ["fix", "fix_hashes", "plan", "watch", "builder", "impure", "trust_unsigned", "evaluation_stream"])]
    pub(crate) offline_source_manifest: Option<PathBuf>,

    /// Out-of-band BLAKE3 of the signed, complete child-source catalog
    #[arg(long, requires = "offline_source_manifest")]
    pub(crate) offline_source_manifest_blake3: Option<String>,

    /// Directory for owner-emitted build interchange records
    #[arg(long = "interchange-dir")]
    pub(crate) interchange_dir: Option<PathBuf>,

    /// Write an opt-in causal scheduler diagnostic under the state directory logs
    #[arg(long, conflicts_with_all = ["fix", "fix_hashes", "plan", "builder", "evaluation_stream"])]
    pub(crate) causal_trace: bool,

    /// Emit the bounded mantle-evaluation-stream-v1 NDJSON contract on stdout
    #[arg(long, conflicts_with_all = ["fix", "fix_hashes", "plan", "builder"])]
    pub(crate) evaluation_stream: bool,

    /// Explicit execution-only compiler cache/socket policy JSON (local, non-proof builds only)
    #[arg(long, conflicts_with_all = ["plan", "watch", "builder", "strict_hermetic", "offline_source_manifest"])]
    pub(crate) compile_driver_runtime: Option<PathBuf>,

    /// Collect local Rust wait observations outside store/output identity
    #[arg(long, conflicts_with_all = ["plan", "watch", "builder", "strict_hermetic", "offline_source_manifest", "offline_source_preflight"])]
    pub(crate) rust_wait_diagnostics: Option<PathBuf>,

    /// Exact declared Cargo wait-wrapper executable (omit for per-unit helpers)
    #[arg(long, requires = "rust_wait_diagnostics")]
    pub(crate) rust_wait_wrapper: Option<PathBuf>,

    /// Maximum number of concurrent builds (default: CPU count, max 16)
    #[arg(short, long)]
    pub(crate) jobs: Option<u32>,

    /// Opt-in binary cache URLs for substitution (comma-separated; none by default)
    #[arg(long, default_value = "")]
    pub(crate) substituters: String,

    /// Disable remote binary cache substitution
    #[arg(long)]
    pub(crate) no_substitute: bool,

    /// Path to a Nix-format ed25519 signing keypair file.
    /// If omitted, auto-generates one at $CRUNCH_CONFIG_DIR/signing-key.
    #[arg(long)]
    pub(crate) signing_key: Option<PathBuf>,

    /// Trusted public keys for signature verification (name:base64).
    /// Overrides the default set (which includes cache.nixos.org-1).
    #[arg(long, value_delimiter = ',')]
    pub(crate) trusted_public_keys: Vec<String>,

    /// Accept unsigned/unverified PathInfo on cache hits.
    /// Escape hatch for migrating from unsigned stores.
    #[arg(long)]
    pub(crate) trust_unsigned: bool,

    /// Reject degraded hermetic behavior once strict-mode blockers exist.
    #[arg(long, conflicts_with = "impure")]
    pub(crate) strict_hermetic: bool,

    /// Permit ambient host dependencies; outputs are not proof-eligible.
    #[arg(long, conflicts_with = "strict_hermetic")]
    pub(crate) impure: bool,

    /// Remote builder endpoint id for stdio remote-build dispatch.
    #[arg(long)]
    pub(crate) builder: Option<String>,

    /// Caller-owned non-terminal descriptor that provides one bearer credential
    #[arg(long, requires = "builder")]
    pub(crate) ticket_fd: Option<i32>,

    /// Program to spawn for stdio remote-build dispatch. Defaults to this mantle binary.
    #[arg(long)]
    pub(crate) builder_program: Option<PathBuf>,

    /// Argument passed to --builder-program; repeat to pass multiple arguments.
    #[arg(long = "builder-arg")]
    pub(crate) builder_args: Vec<String>,

    /// Trusted remote builder signing key name; repeat for multiple keys.
    #[arg(long = "trusted-builder-key")]
    pub(crate) trusted_builder_keys: Vec<String>,

    /// Canonical quantified remote requirement JSON; never inferred from jobs or history.
    #[arg(long, conflicts_with = "watch")]
    pub(crate) remote_resource_requirements: Option<PathBuf>,

    /// SecretSpec metadata manifest for the local remote service
    #[arg(long, default_value = "secretspec.toml", requires = "builder")]
    pub(crate) remote_secret_manifest: PathBuf,

    /// Explicit SecretSpec profile for the local remote service
    #[arg(
        long,
        default_value = remote_service_secrets::REMOTE_SECRET_PRODUCTION_PROFILE,
        requires = "builder"
    )]
    pub(crate) remote_secret_profile: String,

    /// Explicit bounded SecretSpec provider for the local remote service
    #[arg(
        long,
        default_value = remote_service_secrets::REMOTE_SYSTEMD_CREDENTIAL_PROVIDER,
        requires = "builder"
    )]
    pub(crate) remote_secret_provider: String,

    /// Remote request build-time limit in seconds.
    #[arg(long, default_value_t = remote_build::DEFAULT_TICKET_BUILD_TIME_SECS)]
    pub(crate) remote_build_time_secs: u64,

    /// Offer bounded delta transfer with full-NAR streaming fallback to the remote builder.
    #[arg(long)]
    pub(crate) remote_delta: bool,

    /// Typed Nickel configuration for disabled-by-default remote telemetry and trace
    /// propagation.
    #[arg(long, requires = "builder")]
    pub(crate) remote_observability_config: Option<PathBuf>,

    /// Explicitly selected native worker pool for ready-goal dispatch
    #[arg(
        long,
        conflicts_with_all = [
            "builder", "watch", "impure", "strict_hermetic",
            "evaluation_stream", "compile_driver_runtime", "rust_wait_diagnostics",
            "offline_source_preflight", "fix", "fix_hashes",
        ]
    )]
    pub(crate) builder_pool: Option<String>,

    /// Evaluated Nickel remote-builders configuration for pool selection
    #[arg(long, requires = "builder_pool")]
    pub(crate) builder_config: Option<PathBuf>,

    /// Caller-owned bearer descriptor for one pool endpoint; repeat per endpoint
    #[arg(long = "builder-ticket-fd", value_name = "ENDPOINT=FD", requires = "builder_pool")]
    pub(crate) builder_ticket_fds: Vec<String>,
}

#[derive(clap::Args, Debug)]
pub(crate) struct EvalCommandArgs {
    /// Path to the .ncl file
    pub(crate) file: PathBuf,

    /// Evaluate a single dot-separated attribute path lazily (e.g. devShell or packages.mantle)
    #[arg(long = "field", conflicts_with_all = ["fields", "budget_policy", "eval_cache_dir"])]
    pub(crate) field: Option<String>,

    /// Evaluate multiple fields concurrently via Rayon (comma-separated)
    #[arg(long = "fields", value_delimiter = ',', conflicts_with_all = ["field", "budget_policy", "eval_cache_dir"])]
    pub(crate) fields: Vec<String>,

    /// Additional import paths for Nickel
    #[arg(long = "import-path", short = 'I')]
    pub(crate) import_paths: Vec<PathBuf>,

    /// Repeatable hermetic confinement root; every transitive import must reside inside one of
    /// these roots or embedded stdlib
    #[arg(long = "allow-root", conflicts_with_all = ["budget_policy", "eval_cache_dir"])]
    pub(crate) allow_roots: Vec<PathBuf>,

    /// Persistent BLAKE3 disk cache directory (defaults to
    /// $XDG_CACHE_HOME/mantle/nickel-eval-v1)
    #[arg(long = "cache-dir", conflicts_with_all = ["no_cache", "budget_policy", "eval_cache_dir"])]
    pub(crate) cache_dir: Option<PathBuf>,

    /// Bypass local disk cache for fresh cold evaluation
    #[arg(long = "no-cache", conflicts_with_all = ["cache_dir", "budget_policy", "eval_cache_dir"])]
    pub(crate) no_cache: bool,

    /// Aspen fleet CAS peers manifest for Iroh QUIC fleet eval cache
    #[arg(long = "peers", requires = "host", conflicts_with_all = ["budget_policy", "eval_cache_dir"])]
    pub(crate) peers: Option<PathBuf>,

    /// Local host name in the Aspen fleet peers manifest
    #[arg(long = "host", requires = "peers", conflicts_with_all = ["budget_policy", "eval_cache_dir"])]
    pub(crate) host: Option<String>,

    /// Emit a structured mantle.nickel-eval-receipt.v1 JSON envelope instead of bare JSON
    #[arg(long = "receipt", conflicts_with_all = ["budget_policy", "eval_cache_dir"])]
    pub(crate) receipt: bool,

    /// Checked evaluation budget policy JSON
    #[arg(long, requires = "budget_report")]
    pub(crate) budget_policy: Option<PathBuf>,

    /// Write the bounded evaluation budget report to this path
    #[arg(long, requires = "budget_policy")]
    pub(crate) budget_report: Option<PathBuf>,

    /// Force one selected top-level root; repeat for multiple roots
    #[arg(long = "root", requires = "budget_policy", conflicts_with = "all_roots")]
    pub(crate) roots: Vec<String>,

    /// Discover and force all top-level roots through the bounded worker
    #[arg(long, requires = "budget_policy")]
    pub(crate) all_roots: bool,

    /// Legacy persistent content-addressed incremental evaluation cache directory
    #[arg(long = "eval-cache-dir", conflicts_with = "budget_policy")]
    pub(crate) eval_cache_dir: Option<PathBuf>,
}

#[derive(clap::Args, Debug)]
pub(crate) struct BootstrapCommandArgs {
    #[command(subcommand)]
    pub(crate) action: Option<BootstrapAction>,

    /// Output file path, or an absent absolute provider directory in StageX mode.
    #[arg(short, long, default_value = "seed.ncl")]
    pub(crate) output: PathBuf,

    /// Fetch the shared bootstrap seed provider instead of querying Nix.
    /// Builds the reduced normalized seed from the pinned musl.cc tarball,
    /// persists it in --store, and writes seed.ncl. No Nix required.
    #[arg(long)]
    pub(crate) fetch: bool,

    /// Validate a full-source root manifest and select the source-root provider path.
    #[arg(long)]
    pub(crate) source_root: Option<PathBuf>,

    /// Materialize from one explicit absolute StageX lineage manifest.
    #[arg(long)]
    pub(crate) stagex_lineage: Option<PathBuf>,

    /// Import one explicit absolute, complete protected StageX transition root.
    #[arg(long, requires = "stagex_lineage")]
    pub(crate) stagex_transition_root: Option<PathBuf>,

    /// Require imported/pinned bootstrap source state before fetch-mode source acquisition.
    #[arg(long)]
    pub(crate) offline_source_preflight: bool,

    /// Packages to include (nixpkgs attribute names, ignored with --fetch)
    #[arg(default_values_t = [
        "bash".to_string(),
        "coreutils".to_string(),
        "gcc".to_string(),
        "gnumake".to_string(),
        "binutils".to_string(),
    ])]
    pub(crate) packages: Vec<String>,
}

#[derive(clap::Args, Debug)]
pub(crate) struct SelfBuildCommandArgs {
    /// Maximum concurrent builds (default: CPU count, max 16)
    #[arg(short, long)]
    pub(crate) jobs: Option<u32>,

    /// Disable remote binary cache substitution
    #[arg(long)]
    pub(crate) no_substitute: bool,

    /// Skip verification of the output binary
    #[arg(long)]
    pub(crate) no_verify: bool,

    /// Path to a Nix-format ed25519 signing keypair file
    #[arg(long)]
    pub(crate) signing_key: Option<PathBuf>,

    /// Trusted public keys for signature verification (name:base64)
    #[arg(long, value_delimiter = ',')]
    pub(crate) trusted_public_keys: Vec<String>,

    /// Accept unsigned/unverified PathInfo on cache hits
    #[arg(long)]
    pub(crate) trust_unsigned: bool,

    /// Reject degraded hermetic behavior once strict-mode blockers exist.
    #[arg(long, conflicts_with = "impure")]
    pub(crate) strict_hermetic: bool,

    /// Permit ambient host dependencies; outputs are not proof-eligible.
    #[arg(long, conflicts_with = "strict_hermetic")]
    pub(crate) impure: bool,

    /// Require stage0 to use only declared inventory seed tools.
    #[arg(long)]
    pub(crate) no_host_tools: bool,

    /// Stage0 executable/source seed inventory for --no-host-tools.
    #[arg(long)]
    pub(crate) stage0_inventory: Option<PathBuf>,

    /// Internal: reuse an exact staged source tree from a prior self-build.
    #[arg(long, hide = true)]
    pub(crate) source_store_path: Option<PathBuf>,

    /// Internal: reuse the exact stage0-produced bwrap binary in later proof stages.
    #[arg(long, hide = true)]
    pub(crate) bootstrap_bwrap_path: Option<PathBuf>,

    /// Internal: reuse the exact stage0-produced busybox binary in later proof stages.
    #[arg(long, hide = true)]
    pub(crate) bootstrap_busybox_path: Option<PathBuf>,

    /// Require all builtin fetches to resolve from this pinned full-proof source manifest
    /// BLAKE3.
    #[arg(long, requires = "offline_source_state_dir")]
    pub(crate) offline_source_manifest_blake3: Option<String>,

    /// Read the pinned full-proof source closure from this independently hydrated source-only
    /// state.
    #[arg(long, requires = "offline_source_manifest_blake3")]
    pub(crate) offline_source_state_dir: Option<PathBuf>,

    /// Construct the full source lineage and prove the Cargo-free Mantle fixed point.
    #[arg(long, conflicts_with = "cargo_free")]
    pub(crate) source_built_fixed_point: bool,

    /// Publish a new authenticated source-program cohort without executing a proof.
    #[arg(long, requires = "source_built_fixed_point", conflicts_with_all = ["dev_provider_cache", "dev_resume", "dev_fast_fail"])]
    pub(crate) prepare_source_programs: bool,

    /// Reclaim superseded prepared cohorts and unpublished staging directories under a run
    /// root.
    #[arg(long, conflicts_with_all = ["cargo_free", "source_built_fixed_point"])]
    pub(crate) reclaim_attempts: Option<PathBuf>,

    /// Number of most recent prepared cohorts to retain during --reclaim-attempts.
    #[arg(long, default_value_t = 1, requires = "reclaim_attempts")]
    pub(crate) keep_cohorts: usize,

    /// Authenticated source-built-fixed-point source profile.
    #[arg(long, requires = "source_built_fixed_point")]
    pub(crate) source_profile: Option<PathBuf>,

    /// Independently authenticated BLAKE3 of --source-profile.
    #[arg(long, requires = "source_built_fixed_point")]
    pub(crate) expected_source_profile_blake3: Option<String>,

    /// Independently authenticated StageX lineage-manifest BLAKE3.
    #[arg(long, requires = "source_built_fixed_point")]
    pub(crate) expected_stagex_lineage_blake3: Option<String>,

    /// Independently authenticated normalized native-provider tree BLAKE3.
    #[arg(long, requires = "source_built_fixed_point")]
    pub(crate) expected_native_provider_blake3: Option<String>,

    /// Explicit bubblewrap executable used by the native construction shell.
    #[arg(long, requires = "source_built_fixed_point")]
    pub(crate) proof_bwrap: Option<PathBuf>,

    /// Explicit static sandbox shell used by native derivations.
    #[arg(long, requires = "source_built_fixed_point")]
    pub(crate) proof_sandbox_shell: Option<PathBuf>,

    /// Maximum proof elapsed time recorded in the immutable plan.
    #[arg(long, default_value_t = SOURCE_BUILT_FIXED_POINT_ELAPSED_SECONDS_MAX_DEFAULT, requires = "source_built_fixed_point")]
    pub(crate) proof_elapsed_seconds_max: u64,

    /// Maximum proof disk bytes recorded in the immutable plan.
    #[arg(long, default_value_t = SOURCE_BUILT_FIXED_POINT_DISK_BYTES_MAX_DEFAULT, requires = "source_built_fixed_point")]
    pub(crate) proof_disk_bytes_max: u64,

    /// Maximum protected exec decisions recorded in the immutable plan.
    #[arg(long, default_value_t = SOURCE_BUILT_FIXED_POINT_PROTECTED_EXEC_EVENTS_MAX_DEFAULT, requires = "source_built_fixed_point")]
    pub(crate) proof_exec_events_max: u32,

    /// Maximum native source records recorded in the immutable plan.
    #[arg(long, default_value_t = SOURCE_BUILT_FIXED_POINT_SOURCE_RECORDS_MAX_DEFAULT, requires = "source_built_fixed_point")]
    pub(crate) proof_source_records_max: u32,

    /// Opt-in dev-only provider-output cache and store snapshot directory.
    #[arg(long, requires = "source_built_fixed_point")]
    pub(crate) dev_provider_cache: Option<PathBuf>,

    /// Resume a dev run from verified bundles in the explicit dev provider-cache directory.
    #[arg(long, requires_all = ["source_built_fixed_point", "dev_provider_cache"])]
    pub(crate) dev_resume: bool,

    /// Fast-fail a dev run when the current source profile is unchanged.
    #[arg(long, requires = "source_built_fixed_point")]
    pub(crate) dev_fast_fail: bool,

    /// Build Mantle through native Rust topology execution without invoking Cargo.
    #[arg(long)]
    pub(crate) cargo_free: bool,

    /// Run the bounded Cargo-free stage1/stage2 fixed-point proof.
    #[arg(long, requires = "cargo_free")]
    pub(crate) fixed_point: bool,

    /// Output directory for evidence, or a new source cohort with --prepare-source-programs.
    #[arg(long)]
    pub(crate) out: Option<PathBuf>,

    /// rustc executable for --cargo-free topology execution.
    #[arg(long, default_value = "rustc", requires = "cargo_free")]
    pub(crate) rustc: PathBuf,

    /// Source-built toolchain closure manifest for --cargo-free proof input validation.
    #[arg(long, requires = "cargo_free")]
    pub(crate) toolchain_closure: Option<PathBuf>,

    /// Validated source-built Rust provider directory for --cargo-free rustc binding.
    #[arg(long, requires = "cargo_free")]
    pub(crate) rust_source_provider: Option<PathBuf>,

    /// Target triple for --cargo-free rust-plan execution; repeatable.
    #[arg(long = "target", requires = "cargo_free")]
    pub(crate) targets: Vec<String>,
}

#[derive(clap::Args, Debug)]
pub(crate) struct RustPlanCommandArgs {
    /// Rust workspace root (default: current directory)
    #[arg(long)]
    pub(crate) root: Option<PathBuf>,

    /// Cargo executable to invoke for metadata and unit-graph capture
    #[arg(long, default_value = "cargo")]
    pub(crate) cargo: PathBuf,

    /// rustc executable to invoke for verbose toolchain identity
    #[arg(long, default_value = "rustc")]
    pub(crate) rustc: PathBuf,

    /// Compiler-policy mode for Rust unit execution: plain, audit, deny, or required
    #[arg(long, default_value = "plain")]
    pub(crate) compiler_policy_mode: String,

    /// Compiler-policy provider manifest JSON consumed at the rustc invocation boundary
    #[arg(long)]
    pub(crate) compiler_policy_provider_manifest: Option<PathBuf>,

    /// Expected BLAKE3 digest for the compiler-policy provider manifest
    #[arg(long)]
    pub(crate) compiler_policy_provider_manifest_digest: Option<String>,

    /// Target triple to pass to Cargo; repeatable
    #[arg(long = "target")]
    pub(crate) targets: Vec<String>,

    /// Cargo profile for unit graph capture
    #[arg(long, default_value_t = rust_plan::default_profile())]
    pub(crate) profile: String,

    /// Comma-separated features to enable
    #[arg(long, value_delimiter = ',')]
    pub(crate) features: Vec<String>,

    /// Enable all Cargo features
    #[arg(long, conflicts_with = "features")]
    pub(crate) all_features: bool,

    /// Disable default Cargo features
    #[arg(long)]
    pub(crate) no_default_features: bool,

    /// Use Mantle's native Rust planner/executor only; do not invoke Cargo as oracle or
    /// orchestrator
    #[arg(long)]
    pub(crate) no_cargo_oracle: bool,

    /// Receipt-bound source-built C compiler route JSON for provider proof execution
    #[arg(long = "source-built-c-compiler-route-json", hide = true)]
    pub(crate) source_built_c_compiler_route_json: Option<String>,

    /// Normalize source/execution/provider paths for release replay proofs
    #[arg(long = "deterministic-release-paths", hide = true)]
    pub(crate) deterministic_release_paths: bool,

    /// Execute the first supported lib/bin unit from the captured explicit derivation graph
    #[arg(long, conflicts_with_all = ["execute_first_dependency_chain", "execute_target_topology", "execute_host_artifact_topology", "execute_topology", "execute_dev_dependency_test_topology", "execute_workspace_dependency_topology", "execute_patch_source_topology"])]
    pub(crate) execute_first_supported_unit: bool,

    /// Execute the first bounded dependency chain from the captured explicit derivation graph
    #[arg(long, conflicts_with_all = ["execute_first_supported_unit", "execute_target_topology", "execute_host_artifact_topology", "execute_topology", "execute_dev_dependency_test_topology", "execute_workspace_dependency_topology", "execute_patch_source_topology"])]
    pub(crate) execute_first_dependency_chain: bool,

    /// Execute a bounded target-only unit topology from the captured explicit derivation graph
    #[arg(long, conflicts_with_all = ["execute_first_supported_unit", "execute_first_dependency_chain", "execute_host_artifact_topology", "execute_topology", "execute_dev_dependency_test_topology", "execute_workspace_dependency_topology", "execute_patch_source_topology"])]
    pub(crate) execute_target_topology: bool,

    /// Execute a bounded host-artifact unit topology from the captured explicit derivation
    /// graph
    #[arg(long, conflicts_with_all = ["execute_first_supported_unit", "execute_first_dependency_chain", "execute_target_topology", "execute_topology", "execute_dev_dependency_test_topology", "execute_workspace_dependency_topology", "execute_patch_source_topology"])]
    pub(crate) execute_host_artifact_topology: bool,

    /// Execute a bounded unified host+target unit topology from the captured explicit
    /// derivation graph
    #[arg(long, conflicts_with_all = ["execute_first_supported_unit", "execute_first_dependency_chain", "execute_target_topology", "execute_host_artifact_topology", "execute_dev_dependency_test_topology", "execute_workspace_dependency_topology", "execute_patch_source_topology"])]
    pub(crate) execute_topology: bool,

    /// Execute a bounded native dev-dependency test topology from explicit receipts
    #[arg(long, conflicts_with_all = ["execute_first_supported_unit", "execute_first_dependency_chain", "execute_target_topology", "execute_host_artifact_topology", "execute_topology", "execute_workspace_dependency_topology", "execute_patch_source_topology"])]
    pub(crate) execute_dev_dependency_test_topology: bool,

    /// Execute a bounded native workspace-dependency topology from explicit receipts
    #[arg(long, conflicts_with_all = ["execute_first_supported_unit", "execute_first_dependency_chain", "execute_target_topology", "execute_host_artifact_topology", "execute_topology", "execute_dev_dependency_test_topology", "execute_patch_source_topology"])]
    pub(crate) execute_workspace_dependency_topology: bool,

    /// Execute a bounded native patch-source topology from explicit receipts
    #[arg(long, conflicts_with_all = ["execute_first_supported_unit", "execute_first_dependency_chain", "execute_target_topology", "execute_host_artifact_topology", "execute_topology", "execute_dev_dependency_test_topology", "execute_workspace_dependency_topology"])]
    pub(crate) execute_patch_source_topology: bool,

    /// Output directory for execution artifacts
    #[arg(long)]
    pub(crate) execution_output_root: Option<PathBuf>,

    /// Collect ordinary native compiler observations in a separate new private directory
    #[arg(long, requires = "execution_output_root")]
    pub(crate) rust_wait_diagnostics: Option<PathBuf>,

    /// Explicit local Rust unit cache policy
    #[arg(long, value_parser = rust_local_cache_mode_parser(), default_value = "off")]
    pub(crate) local_rust_cache: RustLocalCacheMode,

    /// Explicit shared Rust unit cache policy
    #[arg(long, value_parser = rust_local_cache_mode_parser(), default_value = "off")]
    pub(crate) shared_rust_cache: RustSharedCacheMode,

    /// Ordered shared Rust result source: an HTTP(S) base URL or directory
    #[arg(long = "shared-rust-cache-source")]
    pub(crate) shared_rust_cache_sources: Vec<String>,

    /// Shared Rust publication target: an HTTP(S) base URL or directory
    #[arg(long)]
    pub(crate) shared_rust_cache_publish_target: Option<String>,

    /// Trusted shared Rust verifier in name:base64 format; repeatable
    #[arg(long = "shared-rust-cache-trusted-key")]
    pub(crate) shared_rust_cache_trusted_keys: Vec<String>,

    /// Accepted shared Rust producer-policy identity; repeatable
    #[arg(long = "shared-rust-cache-producer-policy")]
    pub(crate) shared_rust_cache_producer_policies: Vec<String>,

    /// Nix-format Ed25519 key file for shared Rust result publication
    #[arg(long)]
    pub(crate) shared_rust_cache_signing_key: Option<PathBuf>,

    /// Keep remote shared Rust result and object sources unopened
    #[arg(long)]
    pub(crate) shared_rust_cache_offline: bool,
}

#[derive(clap::Args, Debug)]
pub(crate) struct ShellCommandArgs {
    /// Shell name or .#name selector (default: default.shell or only shell)
    pub(crate) name: Option<String>,

    /// Enter an ad-hoc zero-Nix shell with the specified nixpkgs package(s) (e.g. `-p ripgrep
    /// jq`)
    #[arg(short = 'p', long = "packages", value_name = "PKG", num_args = 1..)]
    pub(crate) packages: Vec<String>,

    /// Additional import paths for Nickel
    #[arg(long = "import-path", short = 'I')]
    pub(crate) import_paths: Vec<PathBuf>,

    /// Maximum number of concurrent builds
    #[arg(short, long)]
    pub(crate) jobs: Option<u32>,

    /// Disable remote binary cache substitution
    #[arg(long)]
    pub(crate) no_substitute: bool,

    /// Path to a Nix-format ed25519 signing keypair file
    #[arg(long)]
    pub(crate) signing_key: Option<PathBuf>,

    /// Accept unsigned/unverified PathInfo on cache hits
    #[arg(long)]
    pub(crate) trust_unsigned: bool,

    /// Execute a command inside the shell environment and exit (captures trailing args
    /// verbatim, like `nix develop -c`)
    #[arg(long, short = 'c', conflicts_with = "run_script", num_args = 1.., allow_hyphen_values = true, value_name = "CMD")]
    pub(crate) command: Vec<OsString>,

    /// Pass a script string to $SHELL -c inside the shell environment
    #[arg(long = "run", conflicts_with = "command")]
    pub(crate) run_script: Option<String>,

    /// Layer additional store paths into the shell environment
    #[arg(long = "with")]
    pub(crate) with_paths: Vec<PathBuf>,

    /// Suppress hook execution
    #[arg(long)]
    pub(crate) no_hook: bool,

    /// Make hook failure fatal (exit immediately)
    #[arg(long)]
    pub(crate) strict_hooks: bool,

    /// Clear the ambient host environment (pure shell mode, like `nix develop -i`)
    #[arg(short = 'i', long = "ignore-environment")]
    pub(crate) ignore_environment: bool,

    /// Keep specific environment variable(s) when using `-i`/`--ignore-environment`
    /// (repeatable, like `nix develop -k`)
    #[arg(short = 'k', long = "keep", value_name = "VAR")]
    pub(crate) keep_env: Vec<String>,

    /// Print shell environment exports instead of spawning a shell (`sh`, `nu`, or `json`; like
    /// `nix print-dev-env`)
    #[arg(long = "print-env", value_name = "FORMAT")]
    pub(crate) print_env: Option<String>,

    /// Print the `use_mantle()` direnv stdlib hook for `~/.config/direnv/direnvrc` and exit
    #[arg(long = "direnv-hook", alias = "direnv-stdlib")]
    pub(crate) direnv_hook: bool,

    /// Atomically install the Mantle direnv stdlib hook (default:
    /// `~/.config/direnv/lib/zz-mantle-direnv.sh`) and exit
    #[arg(long = "direnv-install", value_name = "PATH", num_args = 0..=1, require_equals = false)]
    pub(crate) direnv_install: Option<Option<PathBuf>>,

    /// Pin the active devShell closure as a retained GC root symlink (like `nix develop
    /// --profile`)
    #[arg(long = "profile", value_name = "PATH")]
    pub(crate) profile: Option<PathBuf>,

    /// Load a cached zero-Nix flake devShell lock file (`.mantle/devshell-lock/<name>.json`)
    #[arg(long = "from-flake-lock", value_name = "PATH", conflicts_with_all = ["from_nix_dev_env", "from_foreign_drv", "from_devenv", "auto"])]
    pub(crate) from_flake_lock: Option<PathBuf>,

    /// Import a `nix print-dev-env --json` file into a zero-Nix Mantle devShell
    #[arg(long = "from-nix-dev-env", value_name = "PATH", conflicts_with_all = ["from_flake_lock", "from_foreign_drv", "from_devenv", "auto"])]
    pub(crate) from_nix_dev_env: Option<PathBuf>,

    /// Import a `nix show-derivation` or foreign `.drv` JSON file into a zero-Nix Mantle
    /// devShell
    #[arg(long = "from-foreign-drv", value_name = "PATH", conflicts_with_all = ["from_flake_lock", "from_nix_dev_env", "from_devenv", "auto"])]
    pub(crate) from_foreign_drv: Option<PathBuf>,

    /// Import a `devenv` project directory (`.devenv/profile` / `devenv.nix`) or saved `devenv
    /// print-dev-env` file (JSON or shell script)
    #[arg(long = "from-devenv", value_name = "PATH", conflicts_with_all = ["from_flake_lock", "from_nix_dev_env", "from_foreign_drv", "auto"])]
    pub(crate) from_devenv: Option<PathBuf>,

    /// Auto-discover devShell in order: fresh `.mantle/devshell-lock/<name>.json`,
    /// `crunch.ncl`, then `.devenv/profile`
    #[arg(long = "auto", conflicts_with_all = ["from_flake_lock", "from_nix_dev_env", "from_foreign_drv", "from_devenv"])]
    pub(crate) auto: bool,

    /// Write imported flake devShell lock file atomically into `<DIR>/<name>.json`
    #[arg(long = "write-flake-lock", value_name = "DIR")]
    pub(crate) write_flake_lock: Option<PathBuf>,

    /// Print a standalone Nickel `devShells.<name>` snippet rendered from an imported flake
    /// devShell and exit
    #[arg(long = "emit-crunch-ncl")]
    pub(crate) emit_crunch_ncl: bool,
}

pub(crate) type DevelopCommandArgs = ShellCommandArgs;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum SbomFormatArg {
    #[value(name = "cyclonedx")]
    CycloneDx,
    #[value(name = "spdx")]
    Spdx,
}

#[derive(clap::Args, Debug)]
pub(crate) struct SbomCommandArgs {
    /// SBOM output format (`cyclonedx` for CycloneDX 1.5 or `spdx` for SPDX 2.3)
    #[arg(long, value_enum, default_value = "cyclonedx")]
    pub(crate) format: SbomFormatArg,

    /// Path to `Cargo.lock` to scan for components
    #[arg(long, default_value = "Cargo.lock")]
    pub(crate) lock: PathBuf,

    /// Optional project name recorded in SBOM metadata (inferred from lockfile directory if
    /// omitted)
    #[arg(long)]
    pub(crate) name: Option<String>,

    /// Project version recorded in SBOM metadata
    #[arg(long, default_value = env!("CARGO_PKG_VERSION"))]
    pub(crate) project_version: String,

    /// Deterministic RFC 3339 UTC timestamp recorded in SBOM metadata
    #[arg(long, default_value = "1970-01-01T00:00:00Z")]
    pub(crate) timestamp: String,

    /// Optional output file path (writes SBOM JSON to stdout when omitted)
    #[arg(short, long)]
    pub(crate) output: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum WorkflowProgressArg {
    None,
    Text,
    Jsonl,
}

#[derive(clap::Args, Debug)]
pub(crate) struct WorkflowArgs {
    #[command(subcommand)]
    pub(crate) action: WorkflowAction,
}

#[derive(Subcommand, Debug)]
pub(crate) enum WorkflowAction {
    /// Discover Lattice Nickel workflows in `workflows/`, `evals/workflows/`, and `*.workflow.ncl`
    List {
        /// Repository root directory to scan (defaults to current working directory)
        #[arg(long)]
        root: Option<PathBuf>,
    },

    /// Validate and statically lint a Lattice workflow via `lattice import --check` and `lattice
    /// lint`
    Check {
        /// Discovered workflow name or path to a `.ncl` / projected `.json` workflow file
        workflow: String,
    },

    /// Execute a Lattice workflow via `lattice run`, injecting `MANTLE_BIN` for native Mantle calls
    Run {
        /// Saved/discovered workflow name or path to a `.ncl` / projected `.json` workflow file
        workflow: String,

        /// Explicitly authorize local effectful node execution in Lattice
        #[arg(long)]
        allow_local_effects: bool,

        /// Stream live per-node progress events on stderr (`none`, `text`, `jsonl`)
        #[arg(long, value_enum, default_value = "none")]
        progress: WorkflowProgressArg,
    },

    /// Project colocated `checks` / `runs` from a Nickel file into a Lattice workflow DAG
    ProjectChecks {
        /// Path to the Nickel file declaring colocated `checks` / `runs`
        #[arg(long, default_value = "mantle.ncl")]
        file: PathBuf,

        /// Explicit workflow name recorded in `meta.name` (inferred when omitted)
        #[arg(long)]
        name: Option<String>,

        /// Optional output path (`.ncl` emits typed Lattice Nickel; otherwise emits Lattice
        /// Workflow JSON)
        #[arg(long)]
        output: Option<PathBuf>,
    },
}

#[derive(clap::Args, Debug)]
pub(crate) struct HomeArgs {
    #[command(subcommand)]
    pub(crate) action: HomeAction,
}

#[derive(Subcommand, Debug)]
pub(crate) enum HomeAction {
    /// Evaluate a home manifest and print a deterministic apply plan without mutating disk
    Plan {
        /// Path to a `.ncl` or `.json` `mantle.home-manifest.v1` manifest
        manifest: PathBuf,

        /// Override the target home directory (defaults to manifest `home_dir` or `$HOME`)
        #[arg(long)]
        home: Option<PathBuf>,

        /// Plan adopting unmanaged existing files or symlinks instead of rejecting conflicts
        #[arg(long)]
        adopt: bool,
    },

    /// Compare a home manifest against live files, user units, and the active generation ledger
    Diff {
        /// Path to a `.ncl` or `.json` `mantle.home-manifest.v1` manifest
        manifest: PathBuf,

        /// Override the target home directory (defaults to manifest `home_dir` or `$HOME`)
        #[arg(long)]
        home: Option<PathBuf>,
    },

    /// Transactionally apply a home manifest with fail-closed conflicts and automatic rollback
    Apply {
        /// Path to a `.ncl` or `.json` `mantle.home-manifest.v1` manifest
        manifest: PathBuf,

        /// Override the target home directory (defaults to manifest `home_dir` or `$HOME`)
        #[arg(long)]
        home: Option<PathBuf>,

        /// Compare-and-swap generation fence (`empty` or a positive generation number)
        #[arg(long, value_name = "N|empty")]
        expect_generation: Option<String>,

        /// Skip executing the manifest's optional Lattice `preflight_workflow`
        #[arg(long)]
        skip_preflight: bool,

        /// Skip executing reactive `reload_hooks` (for headless/boot-time activation)
        #[arg(long)]
        skip_hooks: bool,

        /// Skip materializing `aspen-vault-iroh` credentials into tmpfs (records pending
        /// credentials)
        #[arg(long)]
        skip_credentials: bool,

        /// Override the tmpfs runtime directory for credential materialization (defaults to
        /// `$XDG_RUNTIME_DIR`)
        #[arg(long, value_name = "DIR")]
        runtime_dir: Option<PathBuf>,

        /// Adopt unmanaged existing files or symlinks (backing them up for rollback)
        #[arg(long)]
        adopt: bool,
    },

    /// Atomically roll back `$HOME` to the previous or a specified generation
    Rollback {
        /// Target generation number (defaults to the active generation's predecessor)
        #[arg(long, value_name = "GEN")]
        to: Option<u64>,

        /// Override the target home directory (defaults to `$HOME`)
        #[arg(long)]
        home: Option<PathBuf>,

        /// Overwrite locally modified or unmanaged targets blocking rollback
        #[arg(long)]
        adopt: bool,
    },

    /// List recorded `mantle home` generations with active marker, BLAKE3 digest, and file counts
    Generations {
        /// Override the target home directory when resolving the default state directory
        #[arg(long)]
        home: Option<PathBuf>,
    },

    /// Report the active `mantle home` generation, ownership tier counts, and live drift
    Status {
        /// Override the target home directory (defaults to `$HOME`)
        #[arg(long)]
        home: Option<PathBuf>,
    },

    /// Import an existing Home Manager generation into a `mantle.home-manifest.v1` manifest
    ImportHm {
        /// Path to a Home Manager generation directory (auto-discovered if omitted)
        generation_dir: Option<PathBuf>,

        /// Override the target username in the generated manifest (defaults to `$USER`)
        #[arg(long)]
        user: Option<String>,

        /// Write the generated manifest atomically to this file instead of stdout
        #[arg(long, value_name = "FILE")]
        out: Option<PathBuf>,

        /// Output manifest format (`nickel` or `json`)
        #[arg(long, value_enum, default_value = "nickel")]
        format: HomeImportFormat,
    },

    /// Audit live `$HOME`, state directory permissions, ledger health, and managed drift
    Doctor {
        /// Override the target home directory (defaults to `$HOME`)
        #[arg(long)]
        home: Option<PathBuf>,

        /// Perform safe, deterministic, audited repairs (state/blob permissions, `.hm-bak` clutter,
        /// and drifted/missing immutable files from BLAKE3-verified blobs) before re-auditing
        #[arg(long)]
        fix: bool,
    },

    /// Watch a home manifest (and optional directory) by BLAKE3 digest and live-apply on change
    Watch {
        /// Path to a `.ncl` or `.json` `mantle.home-manifest.v1` manifest
        manifest: PathBuf,

        /// Override the target home directory (defaults to manifest `home_dir` or `$HOME`)
        #[arg(long)]
        home: Option<PathBuf>,

        /// Optional directory whose `.ncl` and `.json` files are included in the watched BLAKE3
        /// digest
        #[arg(long, value_name = "DIR")]
        watch_dir: Option<PathBuf>,

        /// Debounce window in milliseconds after a digest change before applying
        #[arg(long, default_value_t = 150, value_name = "MS")]
        debounce_ms: u64,

        /// Poll interval in milliseconds between BLAKE3 digest checks
        #[arg(long, default_value_t = 100, value_name = "MS")]
        poll_ms: u64,

        /// Exit cleanly after processing this many watch apply events
        #[arg(long, value_name = "N")]
        max_events: Option<usize>,

        /// Exit cleanly after processing the first manifest change event (equivalent to
        /// `--max-events 1`)
        #[arg(long)]
        once: bool,

        /// Adopt unmanaged existing files or symlinks (backing them up for rollback)
        #[arg(long)]
        adopt: bool,

        /// Skip executing the manifest's optional Lattice `preflight_workflow`
        #[arg(long)]
        skip_preflight: bool,

        /// Skip executing reactive `reload_hooks` and `systemctl --user` unit reloads
        #[arg(long)]
        skip_hooks: bool,

        /// Skip materializing `aspen-vault-iroh` credentials into tmpfs
        #[arg(long)]
        skip_credentials: bool,

        /// Override the tmpfs runtime directory for credential materialization (defaults to
        /// `$XDG_RUNTIME_DIR`)
        #[arg(long, value_name = "DIR")]
        runtime_dir: Option<PathBuf>,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, clap::ValueEnum)]
pub(crate) enum HomeImportFormat {
    Nickel,
    Json,
}

#[derive(clap::Args, Debug)]
pub(crate) struct WrapArgs {
    #[command(subcommand)]
    pub(crate) action: WrapAction,
}

#[derive(Subcommand, Debug)]
pub(crate) enum WrapAction {
    /// Inspect a `mantle.wrapper.v1` spec or sealed wrapper executable
    Inspect {
        /// Path to a `.ncl`/`.json` `mantle.wrapper.v1` spec or a built sealed wrapper executable
        target: PathBuf,

        /// Override `${CONFIG_DIR}` when inspecting an unbuilt wrapper spec
        #[arg(long, value_name = "DIR")]
        config_dir: Option<PathBuf>,
    },

    /// Build a BLAKE3-sealed single-file wrapper executable and materialized config files
    Build {
        /// Path to a `.ncl` or `.json` `mantle.wrapper.v1` wrapper specification
        spec: PathBuf,

        /// Output directory (writes `<OUT>/bin/<bin_name>` and `<OUT>/config/<rel>`)
        #[arg(long, value_name = "OUT_DIR")]
        out: PathBuf,

        /// Override the `mantle` binary path embedded in the `#!<mantle-bin> wrap-exec` shebang
        #[arg(long, value_name = "PATH")]
        mantle_bin: Option<PathBuf>,
    },

    /// Evaluate a `mantle.wrapper.v1` spec and run the wrapped executable directly
    Run {
        /// Path to a `.ncl` or `.json` `mantle.wrapper.v1` wrapper specification
        spec: PathBuf,

        /// Arguments forwarded transparently to the wrapped executable (pass after `--`)
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<OsString>,
    },

    /// Verify a sealed wrapper executable's BLAKE3 seal, target binary, and materialized config
    /// files
    Verify {
        /// Path to a built sealed wrapper executable
        sealed_bin: PathBuf,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum Command {
    /// Evaluate and build derivation(s).
    ///
    /// With no arguments: builds the default package from the compatibility-named crunch.ncl
    /// package root. With a .ncl file: builds derivations from that file.
    /// With .#name: builds a named output from the compatibility-named crunch.ncl package root.
    Build {
        #[command(flatten)]
        opts: Box<BuildCommandArgs>,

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
    Eval(Box<EvalCommandArgs>),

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
    Bootstrap(Box<BootstrapCommandArgs>),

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
        action: Box<SourceAction>,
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
        action: Box<RemoteAction>,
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
        action: Box<ArtifactAction>,
    },

    /// Attestation inspection and verification commands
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
    Check {
        /// Label check as allowing freshness probes when probe adapters are available
        #[arg(long)]
        probes: bool,

        /// Label check as allowing trust verification when trust adapters are available
        #[arg(long)]
        trust: bool,
    },

    /// Show resolved input state from the lockfile
    Show,

    /// Refresh selected or all project inputs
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
    SelfBuild(Box<SelfBuildCommandArgs>),

    /// Operate the daemon-backed Rust compiler cache.
    #[command(hide = true)]
    RustCache {
        #[command(subcommand)]
        action: Box<RustCacheAction>,
    },

    /// Capture Cargo oracle metadata and unit graph as a normalized Rust package plan receipt
    #[command(hide = true)]
    RustPlan(Box<RustPlanCommandArgs>),

    /// Enter a development shell from crunch.ncl devShells or a bridged Nix flake devShell
    Shell(Box<ShellCommandArgs>),

    /// Compatibility alias for `mantle shell` (mirroring `nix develop`)
    Develop(Box<DevelopCommandArgs>),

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
    /// `mantle.ncl` with optional dual-stack `.envrc` and `flake.nix` compat shim
    #[command(name = "migrate-flake")]
    MigrateFlake {
        /// Output Nickel file path (default: `mantle.ncl` in the current directory)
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
    #[command(hide = true)]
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
    #[command(hide = true)]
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

    /// Generate a deterministic CycloneDX 1.5 or SPDX 2.3 SBOM JSON document from `Cargo.lock`
    Sbom(SbomCommandArgs),

    /// Discover, validate, run, and project Lattice Nickel workflows
    Workflow(WorkflowArgs),

    /// Transactionally plan, diff, apply, inspect, and roll back user home environments
    Home(HomeArgs),

    /// Inspect, build, run, and verify zero-shell BLAKE3-sealed executable wrappers
    Wrap(WrapArgs),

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
        #[arg(long = "offload-mode", value_parser = mesh_offload_mode_parser(), default_value = "local-only")]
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
        #[arg(long = "offload-mode", value_parser = mesh_offload_mode_parser(), default_value = "local-only")]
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
    pub(super) fn as_str(self) -> &'static str {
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
        depth: u32,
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

#[derive(clap::Args, Debug, Clone)]
pub struct ReleaseCreateArgs {
    /// Release identifier recorded in the bundle manifest
    #[arg(long)]
    pub release_id: String,

    /// Output directory for the bundle (default: target/release-evidence/<release-id>)
    #[arg(long)]
    pub bundle_dir: Option<PathBuf>,

    /// Release binary artifact to bundle (repeat for multiple binaries)
    #[arg(long = "binary", required = true)]
    pub binary: Vec<PathBuf>,

    /// Full self-hosting proof bundle directory from ./scripts/prove-self-hosting.sh
    #[arg(long)]
    pub proof_bundle: PathBuf,

    /// Provider-backed Cargo-free fixed-point proof bundle to package as bounded
    /// release-adjacent evidence
    #[arg(long)]
    pub provider_fixed_point_proof: Option<PathBuf>,

    /// Optional canonical reproducibility report to package in the bundle
    #[arg(long)]
    pub reproducibility_report: Option<PathBuf>,

    /// External source archive URL witnesses can fetch before rebuilding
    #[arg(long, conflicts_with = "git_source_url")]
    pub source_acquisition_url: Option<String>,

    /// Optional path to a versioned source-observation binding (JSON) recorded with the release
    /// source
    #[arg(long)]
    pub source_observation: Option<PathBuf>,

    /// Git remote URL witnesses can fetch to derive the release source archive
    #[arg(long, requires = "git_source_commit")]
    pub git_source_url: Option<String>,

    /// Pinned Git commit for --git-source-url
    #[arg(long, requires = "git_source_url")]
    pub git_source_commit: Option<String>,

    /// Optional Git ref that must resolve to --git-source-commit during witness replay
    #[arg(long, requires = "git_source_url")]
    pub git_source_ref: Option<String>,

    /// Optional Git tag that must resolve to --git-source-commit during witness replay
    #[arg(long, requires = "git_source_url")]
    pub git_source_tag: Option<String>,

    /// Workflow command identity recorded in the manifest
    #[arg(long, default_value = "./scripts/prove-self-hosting.sh")]
    pub workflow_command: String,

    /// Cairn handoff descriptor whose referenced artifact and policy bytes are measured,
    /// bundled, and bound to this exact release
    #[arg(long = "cairn-handoff")]
    pub cairn_handoff: Option<PathBuf>,

    /// External evidence sidecar file to bundle opaquely (repeat with matching
    /// role/schema/scope)
    #[arg(long = "external-evidence")]
    pub external_evidence: Vec<PathBuf>,

    /// Role for each --external-evidence entry, e.g. stack-provenance-trace
    #[arg(long = "external-evidence-role")]
    pub external_evidence_role: Vec<String>,

    /// Schema identifier for each --external-evidence entry
    #[arg(long = "external-evidence-schema")]
    pub external_evidence_schema: Vec<String>,

    /// Claim scope for each --external-evidence entry
    #[arg(long = "external-evidence-claim-scope")]
    pub external_evidence_claim_scope: Vec<String>,

    /// Non-claim text applied to bundled external evidence entries
    #[arg(long = "external-evidence-non-claim")]
    pub external_evidence_non_claim: Vec<String>,

    /// Kani toolchain identity metadata JSON linked to a bundled Kani receipt
    #[arg(long = "kani-toolchain-evidence")]
    pub kani_toolchain_evidence: Vec<PathBuf>,

    /// Valence stack-provenance sidecar to package as bounded external evidence
    #[arg(long = "stack-provenance-sidecar", requires = "stack_provenance_valence_receipt")]
    pub stack_provenance_sidecar: Option<PathBuf>,

    /// Valence stack-provenance graph report/receipt for the sidecar
    #[arg(long = "stack-provenance-valence-receipt", requires = "stack_provenance_sidecar")]
    pub stack_provenance_valence_receipt: Option<PathBuf>,

    /// Release binary input this stack-provenance sidecar names; required when multiple
    /// binaries are bundled
    #[arg(long = "stack-provenance-binary", requires = "stack_provenance_sidecar")]
    pub stack_provenance_binary: Option<PathBuf>,

    /// Capability root for content-bound requirement input and evidence files
    #[arg(long = "requirement-evidence-root", requires = "requirement_evidence_input")]
    pub requirement_evidence_root: Option<PathBuf>,

    /// Capability-relative content-bound requirement creation input
    #[arg(long = "requirement-evidence-input", requires = "requirement_evidence_root")]
    pub requirement_evidence_input: Option<String>,

    /// Workflow version recorded in the manifest
    #[arg(long, default_value = "mantle-self-hosting-proof-v2")]
    pub workflow_version: String,
}

#[derive(clap::Args, Debug, Clone)]
pub struct ReleaseVerifyArgs {
    /// Bundle directory to verify
    pub bundle_dir: PathBuf,

    /// Fail unless a verified reproducibility report is present and matched
    #[arg(long)]
    pub require_reproducible: bool,

    /// Require StageX-class lineage proof with no-quorum profile
    #[arg(long)]
    pub require_stagex_no_quorum: bool,

    /// Canonical deterministic build proof artifact from `release reproduce`
    #[arg(long)]
    pub deterministic_proof: Option<PathBuf>,

    /// Canonical deterministic sandbox isolation evidence artifact from `release reproduce`
    #[arg(long)]
    pub deterministic_sandbox_isolation_evidence: Option<PathBuf>,

    /// Fail unless deterministic proof artifacts prove release-artifact determinism
    #[arg(long)]
    pub require_deterministic_release: bool,

    /// Cargo-free provider fixed-point proof bundle to validate as bounded release-adjacent
    /// evidence
    #[arg(long)]
    pub provider_fixed_point_proof: Option<PathBuf>,

    /// Fail unless a bundled external evidence entry with this role is present (repeatable)
    #[arg(long = "require-external-evidence-role")]
    pub require_external_evidence_role: Vec<String>,

    /// Fail unless a valid provider fixed-point proof bundle is supplied
    #[arg(long)]
    pub require_provider_fixed_point_proof: bool,

    /// Release verification profile; onix-stack requires Valence stack-provenance evidence
    #[arg(long = "release-profile", default_value = "generic")]
    pub release_profile: String,

    /// Stack-provenance policy for generic releases; release-profile can require a stricter
    /// mode
    #[arg(long = "stack-provenance", value_parser = ["optional", "required"], default_value = "optional")]
    pub stack_provenance: String,

    /// Content-bound requirement coverage policy for this verification
    #[arg(long = "requirement-coverage", value_parser = ["optional", "required"], default_value = "optional")]
    pub requirement_coverage: String,

    /// Trusted source-review verification policy; supplying it requires accepted source review
    #[arg(long)]
    pub source_review_policy: Option<PathBuf>,

    /// Require accepted source review under an explicitly supplied trusted policy
    #[arg(long)]
    pub require_source_review: bool,
}

#[derive(clap::Args, Debug, Clone)]
pub struct ReleaseDeterministicProofArgs {
    /// Run a repeated clean-store deterministic proof attempt after the main rebuild (0
    /// disables)
    #[arg(long, default_value_t = 0)]
    pub deterministic_proof_runs: u32,

    /// Empty directory for repeated deterministic proof run work areas
    #[arg(long)]
    pub deterministic_proof_dir: Option<PathBuf>,
}

#[derive(clap::Args, Debug, Clone)]
pub struct ReleaseReproduceArgs {
    /// Bundle directory to verify and reproduce
    pub bundle_dir: PathBuf,

    /// Empty output directory where the rebuild command writes reproduced bundle artifact paths
    #[arg(long)]
    pub rebuild_output_dir: PathBuf,

    /// Rebuild command to execute with CRUNCH_REPRODUCE_* environment variables
    #[arg(long)]
    pub rebuild_command: PathBuf,

    /// Additional argument passed to the rebuild command (repeatable)
    #[arg(long = "rebuild-arg")]
    pub rebuild_args: Vec<OsString>,

    /// Workflow version recorded in the reproducibility report
    #[arg(long, default_value = "mantle-release-reproducibility-v1")]
    pub workflow_version: String,

    /// Output path for the canonical reproducibility report
    #[arg(long)]
    pub report_path: Option<PathBuf>,

    #[command(flatten)]
    pub deterministic_proof: ReleaseDeterministicProofArgs,
}

#[derive(clap::Args, Debug, Clone)]
pub struct ReleaseNixWitnessArgs {
    /// Bundle directory whose release artifacts are the Mantle side of the comparison
    pub bundle_dir: PathBuf,

    /// Directory containing Nix-built artifacts at the same relative paths as the release
    /// bundle binaries
    #[arg(long)]
    pub nix_output_dir: PathBuf,

    /// Canonical deterministic build proof artifact proving the Mantle side first
    #[arg(long)]
    pub deterministic_proof: PathBuf,

    /// Output path for the canonical Nix cross-builder witness receipt
    #[arg(long)]
    pub receipt_path: Option<PathBuf>,

    /// Rust toolchain identity shared by the recorded policy
    #[arg(long)]
    pub rust_toolchain_identity: String,

    /// Target triple shared by the recorded policy
    #[arg(long)]
    pub target_triple: String,

    /// Ordered build flag/RUSTFLAGS entry recorded in the policy (repeatable, order-sensitive)
    #[arg(long = "build-flag", allow_hyphen_values = true)]
    pub build_flags: Vec<String>,

    /// Linker identity recorded in the policy, when known
    #[arg(long)]
    pub linker_identity: Option<String>,

    /// Strip/debug normalization policy
    #[arg(long, default_value = "recorded-release-policy")]
    pub strip_debug_policy: String,

    /// SOURCE_DATE_EPOCH normalization policy
    #[arg(long, default_value = "recorded-release-policy")]
    pub source_date_epoch_policy: String,

    /// Nix derivation identity used for the cross-builder comparison
    #[arg(long)]
    pub nix_derivation_identity: String,

    /// Nix output/store identity used for the cross-builder comparison
    #[arg(long)]
    pub nix_output_identity: String,

    /// Fail if the Nix-built artifact digest set does not exactly match the Mantle release
    /// artifacts
    #[arg(long)]
    pub require_match: bool,
}

#[derive(clap::Args, Debug, Clone)]
pub struct ReleaseWitnessRebuildArgs {
    /// Exported witness request directory produced by `crunch release witness-export`
    pub request_dir: PathBuf,

    /// Scratch root for the rebuild work area (default: $MANTLE_WITNESS_SCRATCH_DIR or
    /// <request-dir>.work)
    #[arg(long)]
    pub scratch_dir: Option<PathBuf>,

    /// Run request validation and workflow preflight only, without rebuilding or writing
    /// sidecars
    #[arg(long)]
    pub check: bool,

    /// Require source acquisition metadata and fetch the source archive independently
    /// before rebuilding
    #[arg(long, conflicts_with = "require_git_source")]
    pub require_independent_source: bool,

    /// Require Git source metadata and derive the source archive from the declared Git origin
    /// before rebuilding
    #[arg(long)]
    pub require_git_source: bool,

    /// Stable witness identity recorded in the attestation (default: signer key name)
    #[arg(long)]
    pub identity: Option<String>,

    /// Short target-system label for the rebuild environment summary
    #[arg(long)]
    pub system: Option<String>,

    /// Short toolchain label for the rebuild environment summary
    #[arg(long)]
    pub toolchain: Option<String>,

    /// Short host-class label for the rebuild environment summary
    #[arg(long)]
    pub host_class: Option<String>,

    /// Path to a Nix-format ed25519 signing keypair file
    #[arg(long)]
    pub signing_key: Option<PathBuf>,
}

#[derive(Subcommand, Debug, Clone)]
pub enum ReleaseAction {
    /// Create a release evidence bundle from local artifacts
    Create(Box<ReleaseCreateArgs>),
    /// Verify a release evidence bundle using bundle-local contents only
    Verify(Box<ReleaseVerifyArgs>),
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
    Reproduce(Box<ReleaseReproduceArgs>),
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
    NixWitness(Box<ReleaseNixWitnessArgs>),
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
    WitnessRebuild(Box<ReleaseWitnessRebuildArgs>),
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
        #[arg(long, value_parser = attest_policy_profile_parser())]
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

pub use crunch_attestation::ReleasePolicyProfile as AttestPolicyProfileArg;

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
        #[arg(long, value_parser = mesh_offload_mode_parser(), default_value = "local-only")]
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
        #[arg(long, value_parser = mesh_offload_mode_parser(), default_value = "local-only")]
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
    #[command(name = "adopt", visible_alias = "adopt-local")]
    Adopt {
        /// Zero-copy store-backed mode: hash on-disk store entries and record `PathInfo` +
        /// directory metadata without duplicating file payloads into `<state-dir>/blobs`,
        /// serving blob reads directly from `<store-prefix>`
        #[arg(long = "zero-copy")]
        zero_copy: bool,

        /// Recursively discover and adopt all transitive store references under `<store-prefix>`
        /// in parallel and commit in one atomic redb transaction
        #[arg(long)]
        closure: bool,

        /// Read additional newline-delimited store paths from a file (or `-` for stdin) for large
        /// batch adoption without hitting OS argv limits
        #[arg(long = "paths-file", value_name = "FILE")]
        paths_file: Option<PathBuf>,

        /// One or more materialized store paths strictly under `<store-prefix>`
        #[arg(num_args = 0..)]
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

        /// Run post-graduation zero-source-ref audit over every graduated ELF, symlink, and UTF-8
        /// text file, failing closed if any `/nix/store/` reference survives
        #[arg(long = "verify-zero-source-refs")]
        verify_zero_source_refs: bool,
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

#[derive(clap::Args, Debug, Clone)]
pub struct SourceBundleBootstrapProfileArgs {
    /// Profile mode: legacy-seed, source-root, self-build-proof, fresh-clone-inputs,
    /// fresh-clone-fixed-point, fresh-clone-lock-vendor-inputs,
    /// fresh-clone-lock-vendor-fixed-point, or source-built-fixed-point
    #[arg(long, default_value = "legacy-seed")]
    pub mode: String,

    /// Provider archive payload path
    #[arg(long = "provider-archive")]
    pub provider_archive: std::path::PathBuf,

    /// Provider manifest JSON path
    #[arg(long = "provider-manifest")]
    pub provider_manifest: std::path::PathBuf,

    /// Bootstrap source archive/root payload; repeat for multiple inputs
    #[arg(long = "bootstrap-source")]
    pub bootstrap_sources: Vec<std::path::PathBuf>,

    /// Exact authenticated StageX source-bundle manifest for source-built fixed-point mode
    #[arg(long = "stagex-source-bundle")]
    pub stagex_source_bundle: Option<std::path::PathBuf>,

    /// Mantle source tree for self-build and lock-vendor source profiles
    #[arg(long = "mantle-source")]
    pub mantle_source: Option<std::path::PathBuf>,

    /// Vendored Cargo input directory for self-build proof mode
    #[arg(long = "vendor-deps")]
    pub vendor_deps: Option<std::path::PathBuf>,

    /// Realized lock-vendor producer executable for the separately acquired vendor tree
    #[arg(long = "lock-vendor-producer")]
    pub lock_vendor_producer: Option<std::path::PathBuf>,

    /// Canonical selected lock-vendor hash table (not the mutable full table)
    #[arg(long = "lock-vendor-selected-table")]
    pub lock_vendor_selected_table: Option<std::path::PathBuf>,

    /// Producer output store path; verify its signature and bytes independently
    #[arg(long = "lock-vendor-output")]
    pub lock_vendor_output: Option<std::path::PathBuf>,

    /// Admitted native dynamic-plan producer derivation path from the build report
    #[arg(long = "lock-vendor-parent-drv-path")]
    pub lock_vendor_parent_drv_path: Option<String>,

    /// Accepted native dynamic-plan canonical BLAKE3 digest from the build report
    #[arg(long = "lock-vendor-plan-digest")]
    pub lock_vendor_plan_digest: Option<String>,
    /// Previously verified vendor tree omitted from the new source archive
    #[arg(long = "excluded-vendor-deps")]
    pub excluded_vendor_deps: Option<std::path::PathBuf>,

    /// Toolchain/source-root record for source-root or proof modes
    #[arg(long = "toolchain-source-root")]
    pub toolchain_source_root: Option<std::path::PathBuf>,

    /// Proof input payload; repeat for multiple proof inputs
    #[arg(long = "proof-input")]
    pub proof_inputs: Vec<std::path::PathBuf>,

    /// Materialized source bundle whose records are merged into the profile; repeat for
    /// multiple bundles
    #[arg(long = "include-bundle")]
    pub include_bundles: Vec<std::path::PathBuf>,

    /// Bundle output path. If omitted, print the profile plan report.
    #[arg(long)]
    pub to: Option<std::path::PathBuf>,

    /// Compare the generated profile with imported/pinned source state
    #[arg(long)]
    pub preflight: bool,
}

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
    BootstrapProfile(Box<SourceBundleBootstrapProfileArgs>),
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
