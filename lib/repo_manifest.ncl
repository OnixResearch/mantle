# Canonical unified repository manifest contract (`mantle.repo.v1`).
#
# Replaces fragmented `flake.nix`, `devenv.nix`, and ad-hoc CI scripts with a
# single typed, algebraically mergeable Nickel contract unifying:
# - repository identity (`repo`)
# - zero-Nix declarative developer shell (`devShell`)
# - hermetic buildable package targets (`packages`)
# - zero-Nix repository verification gates (`checks`)
# - monotonic quality, TCB, and Nix-elimination ceilings (`ratchets`)
# - reusable Lattice workflow references (`workflows`)

{
  NonEmptyString
    | doc "A non-empty string."
    = std.contract.from_validator (fun value =>
      if std.is_string value && std.string.length value > 0 then
        'Ok
      else
        'Error { message = "expected a non-empty string, got: %{std.serialize 'Json value}" }
    ),

  SafeIdent
    | doc "A non-empty identifier without path separators or traversal segments."
    = std.contract.from_validator (fun value =>
      if std.is_string value
        && std.string.length value > 0
        && std.string.length value <= 128
        && std.string.is_match "^[A-Za-z0-9][A-Za-z0-9_.-]*$" value
        && !(std.string.contains ".." value)
      then
        'Ok
      else
        'Error { message = "invalid identifier (expected ^[A-Za-z0-9][A-Za-z0-9_.-]*$ without '..'), got: %{std.serialize 'Json value}" }
    ),

  RepoSlug
    | doc "An owner/repo slug such as 'OnixResearch/kiln'."
    = std.contract.from_validator (fun value =>
      if std.is_string value
        && std.string.is_match "^[A-Za-z0-9][A-Za-z0-9_.-]*/[A-Za-z0-9][A-Za-z0-9_.-]*$" value
        && !(std.string.contains ".." value)
      then
        'Ok
      else
        'Error { message = "expected an 'owner/repo' slug without '..', got: %{std.serialize 'Json value}" }
    ),

  RelNickelPath
    | doc "A repository-relative path ending in '.ncl' with no '..' traversal."
    = std.contract.from_validator (fun value =>
      if std.is_string value
        && std.string.is_match "^[A-Za-z0-9_.-]+(/[A-Za-z0-9_.-]+)*\\.ncl$" value
        && !(std.string.contains ".." value)
      then
        'Ok
      else
        'Error { message = "expected a relative '.ncl' path without '..', got: %{std.serialize 'Json value}" }
    ),

  StorePrefix
    | doc "An absolute store root prefix such as '/mantle/store' or '/nix/store'."
    = std.contract.from_validator (fun value =>
      if std.is_string value
        && std.string.is_match "^/[A-Za-z0-9._+-]+(/[A-Za-z0-9._+-]+)*$" value
        && !(std.string.contains ".." value)
      then
        'Ok
      else
        'Error { message = "expected an absolute store prefix without '..', got: %{std.serialize 'Json value}" }
    ),

  RustEdition
    | doc "Supported Rust language edition string."
    = std.contract.from_validator (fun value =>
      if value == "2015" || value == "2018" || value == "2021" || value == "2024" then
        'Ok
      else
        'Error { message = "expected Rust edition '2015', '2018', '2021', or '2024', got: %{std.serialize 'Json value}" }
    ),

  TargetArch
    | doc "Canonical target architecture tuple."
    = std.contract.from_validator (fun value =>
      if value == "x86_64-linux"
        || value == "aarch64-linux"
        || value == "x86_64-darwin"
        || value == "aarch64-darwin"
      then
        'Ok
      else
        'Error { message = "expected target arch in {x86_64-linux, aarch64-linux, x86_64-darwin, aarch64-darwin}, got: %{std.serialize 'Json value}" }
    ),

  NonNegInt
    | doc "An integer >= 0."
    = std.contract.from_validator (fun value =>
      if std.is_number value && std.number.is_integer value && value >= 0 then
        'Ok
      else
        'Error { message = "expected a non-negative integer, got: %{std.serialize 'Json value}" }
    ),

  PositiveInt
    | doc "An integer > 0."
    = std.contract.from_validator (fun value =>
      if std.is_number value && std.number.is_integer value && value > 0 then
        'Ok
      else
        'Error { message = "expected a positive integer (> 0), got: %{std.serialize 'Json value}" }
    ),

  ZeroNixCap
    | doc "Strict zero-Nix invocation ceiling (must equal 0)."
    = std.contract.from_validator (fun value =>
      if std.is_number value && value == 0 then
        'Ok
      else
        'Error { message = "nix_invocations_cap must equal 0 for zero-Nix repository checks, got: %{std.serialize 'Json value}" }
    ),

  ZeroNixCommand
    | doc "Non-empty argv array whose executable is not a legacy Nix CLI binary."
    = std.contract.from_validator (fun value =>
      if !(std.is_array value) || std.array.length value == 0 then
        'Error { message = "check command must be a non-empty Array String" }
      else if !(std.array.all (fun arg => std.is_string arg && std.string.length arg > 0) value) then
        'Error { message = "every element of check command must be a non-empty String" }
      else
        let exe = std.array.first value in
        if exe == "nix" || exe == "nix-build" || exe == "nix-shell" || exe == "nix-store" || exe == "nix-instantiate" then
          'Error { message = "zero-Nix check command cannot invoke legacy Nix CLI executable: %{exe}" }
        else
          'Ok
    ),

  ToolSpec
    | doc "Declarative resolution spec for a required or optional devShell binary."
    = {
      bin
        | doc "Executable binary name to resolve"
        | NonEmptyString,
      description
        | doc "Human-readable role of this tool in the devShell"
        | NonEmptyString,
      store_name_prefixes
        | doc "Store entry name prefixes scanned under store_roots"
        | Array NonEmptyString,
      exclude_patterns
        | doc "Store entry substrings excluded during resolution"
        | Array NonEmptyString
        | default = [".drv", "-musl-", "-aarch64-", "-doc", "-man", "-nls", "-dev"],
      version_args
        | doc "Arguments used to probe the resolved binary's version"
        | Array NonEmptyString
        | default = ["--version"],
    },

  PkgConfigSpec
    | doc "Declarative pkg-config metadata resolution spec for native dependencies."
    = {
      package
        | doc "pkg-config package name"
        | NonEmptyString,
      pc_file
        | doc "Expected .pc filename inside subdir"
        | NonEmptyString,
      description
        | doc "Human-readable purpose of the native dependency"
        | NonEmptyString,
      store_name_prefixes
        | doc "Store entry name prefixes scanned under store_roots"
        | Array NonEmptyString,
      required_suffix
        | doc "Optional required store entry suffix (e.g. '-dev')"
        | String
        | default = "",
      exclude_patterns
        | doc "Store entry substrings excluded during resolution"
        | Array NonEmptyString
        | default = [".drv", "-musl-", "-aarch64-"],
      subdir
        | doc "Relative subdirectory containing .pc files"
        | NonEmptyString
        | default = "lib/pkgconfig",
    },

  EnvPolicy
    | doc "Canonical environment variable policy enforced by the zero-Nix devShell."
    = {
      RUSTC_WRAPPER
        | doc "Default RUSTC_WRAPPER value (empty string disables implicit wrapper)"
        | String
        | default = "",
      RUSTC_WRAPPER_OPT_IN
        | doc "Documented opt-in command enabling Mantle rust-cache acceleration"
        | String
        | default = "mantle rust-cache cargo-accel",
      CARGO_INCREMENTAL
        | doc "Cargo incremental compilation toggle (pinned to '0' for deterministic caching)"
        | std.contract.Equal "0"
        | default = "0",
      TMPDIR
        | doc "Temporary directory root keeping build/test artifacts off repo disks"
        | NonEmptyString
        | default = "/tmp",
      OPENSSL_PKG_CONFIG_AUTO
        | doc "Automatically populate PKG_CONFIG_PATH for openssl-sys discovery"
        | Bool
        | default = true,
    },

  LinkerPolicy
    | doc "Canonical native C/Rust linker policy for the devShell."
    = {
      linker
        | doc "Linker driver binary name (e.g. 'clang')"
        | NonEmptyString
        | default = "clang",
      mold_flag
        | doc "Linker flag enabling mold (e.g. '-fuse-ld=mold')"
        | NonEmptyString
        | default = "-fuse-ld=mold",
    },

  DevShellSpec
    | doc "Zero-Nix declarative developer shell specification (compatible with mantle.devshell.v1)."
    = {
      schema
        | doc "DevShell schema identifier; must equal 'mantle.devshell.v1'"
        | std.contract.Equal "mantle.devshell.v1"
        | default = "mantle.devshell.v1",
      repo
        | doc "Optional owner/repo slug inherited from standalone mantle.devshell.ncl"
        | RepoSlug
        | optional,
      nix_invocations_allowed
        | doc "Maximum Nix CLI invocations permitted during devShell setup (must be 0)"
        | std.contract.Equal 0
        | default = 0,
      store_roots
        | doc "Ordered store root prefixes searched when resolving tools directly"
        | Array StorePrefix
        | default = ["/mantle/store", "/nix/store"],
      required_tools
        | doc "Map of mandatory devShell tools"
        | { _ : ToolSpec },
      optional_tools
        | doc "Map of optional verification or formatting tools"
        | { _ : ToolSpec }
        | default = {},
      pkgconfig_deps
        | doc "Map of native pkg-config dependencies"
        | { _ : PkgConfigSpec }
        | default = {},
      env_policy
        | doc "Deterministic environment policy for builds and tests"
        | EnvPolicy
        | default = {},
      linker_policy
        | doc "Linker driver and fast-linker flag policy"
        | LinkerPolicy
        | default = {},
    },

  RepoIdentity
    | doc "Canonical repository identity metadata."
    = {
      org
        | doc "Organization or owner name"
        | SafeIdent,
      name
        | doc "Repository name"
        | SafeIdent,
      edition
        | doc "Rust language edition for workspace builds"
        | RustEdition
        | default = "2024",
    },

  PackageSpec
    | doc "Declarative package build target specification."
    = {
      bin
        | doc "Output executable binary name"
        | SafeIdent,
      crate
        | doc "Cargo package/crate name providing the binary"
        | SafeIdent,
      arch
        | doc "Target platform architecture"
        | TargetArch
        | default = "x86_64-linux",
      store_prefix
        | doc "Content-addressed store prefix for materialized outputs"
        | StorePrefix
        | default = "/mantle/store",
      hermetic_sandbox
        | doc "Require Mantle hermetic kernel/namespace sandbox execution"
        | Bool
        | default = true,
    },

  CheckSpec
    | doc "Declarative zero-Nix repository verification check."
    = {
      command
        | doc "Non-empty command argv executed by Mantle/Lattice (zero Nix CLI)"
        | ZeroNixCommand,
      timeout_secs
        | doc "Finite wall-clock timeout in seconds (> 0)"
        | PositiveInt,
      nix_invocations_cap
        | doc "Hard ceiling on Nix CLI invocations during this check (must equal 0)"
        | ZeroNixCap
        | default = 0,
      description
        | doc "Optional human-readable description of what the check enforces"
        | NonEmptyString
        | optional,
    },

  RatchetSpec
    | doc "Monotonic zero-headroom ceilings governing repository hygiene, TCB, and performance."
    = {
      max_nix_files
        | doc "Monotonic ceiling on remaining .nix files in the repository"
        | NonNegInt,
      max_allow_suppressions
        | doc "Monotonic ceiling on #[allow(...)] lint suppressions in TCB scope"
        | NonNegInt,
      max_remove_dir_all_sites
        | doc "Monotonic ceiling on recursive remove_dir_all call sites in TCB scope"
        | NonNegInt,
      min_verus_proofs
        | doc "Monotonic floor on verified Verus proof obligations (--no-cheating)"
        | NonNegInt,
      max_devshell_wall_ms
        | doc "Monotonic wall-clock latency ceiling (ms) for zero-Nix devShell checks"
        | PositiveInt,
    },

  WorkflowRef
    | doc "Reference to a reusable Lattice Nickel workflow governing this repository."
    = {
      name
        | doc "Canonical Lattice workflow name"
        | SafeIdent,
      repo
        | doc "Owner/repo hosting the workflow definition"
        | RepoSlug,
      path
        | doc "Repository-relative path to the workflow .ncl file"
        | RelNickelPath,
    },

  MantleRepoManifest
    | doc "Canonical unified per-repository Mantle manifest contract (schema = 'mantle.repo.v1'). Supports algebraic merging (&) with overlays."
    = {
      schema
        | doc "Must equal 'mantle.repo.v1'"
        | std.contract.Equal "mantle.repo.v1",
      repo
        | doc "Repository organization, name, and Rust edition"
        | RepoIdentity,
      devShell
        | doc "Declarative zero-Nix developer shell unifying tools, pkg-config, and env policy"
        | DevShellSpec,
      packages
        | doc "Map of named buildable package specifications"
        | { _ : PackageSpec }
        | default = {},
      checks
        | doc "Map of named zero-Nix repository verification checks"
        | { _ : CheckSpec }
        | default = {},
      ratchets
        | doc "Typed monotonic quality, TCB, formal-proof, and latency ceilings"
        | RatchetSpec,
      workflows
        | doc "List of reusable Lattice workflow references"
        | Array WorkflowRef
        | default = [],
    },
}
