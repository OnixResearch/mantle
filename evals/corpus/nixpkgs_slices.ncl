# Typed Nickel contract for NixOS/nixpkgs trial slices and monotonic corpus ratchet floors.
let NonEmptyString =
  std.contract.from_predicate (fun s => std.is_string s && std.string.length s > 0)
in
let PositiveNumber =
  std.contract.from_predicate (fun n => std.is_number n && n > 0)
in
let NonNegativeNumber =
  std.contract.from_predicate (fun n => std.is_number n && n >= 0)
in
let NixpkgsSlicesContract = {
  schema | std.contract.Equal "mantle.corpus-nixpkgs-slices.v1",
  eval_top50_packages | Array NonEmptyString,
  eval_top100_packages | Array NonEmptyString,
  closure_graduation_targets | Array NonEmptyString,
  delta_bump_targets | Array NonEmptyString,
  failure_taxonomy_classes | Array NonEmptyString,
  ratchet_floors | {
    min_top100_manifest_count | PositiveNumber,
    min_pilot_count | PositiveNumber,
    min_trial_cloned | PositiveNumber,
    min_real_devshell_migrations | PositiveNumber,
    min_devshell_activation_speedup_x | PositiveNumber,
    min_search_exact_hits | PositiveNumber,
    min_try_pinned_version_parity | NonNegativeNumber,
    min_catalog_eval_cold_speedup_x | PositiveNumber,
    min_catalog_eval_warm_speedup_x | PositiveNumber,
    min_iroh_range_payload_ratio_x | PositiveNumber,
    max_nix_invocations_in_mantle_path | NonNegativeNumber,
  },
}
in
(
  {
    schema = "mantle.corpus-nixpkgs-slices.v1",
    eval_top50_packages = [
      "ripgrep", "fd", "jq", "git", "curl", "openssl", "zlib", "zstd", "lz4", "xz",
      "bash", "coreutils", "findutils", "gnugrep", "gnused", "gawk", "gnumake", "cmake", "ninja", "pkg-config",
      "gcc", "clang", "lld", "mold", "rustc", "cargo", "go", "zig", "python3", "nodejs",
      "neovim", "tmux", "nushell", "nickel", "helix", "bat", "eza", "zoxide", "starship", "fzf",
      "sqlite", "postgresql", "redis", "caddy", "nginx", "ffmpeg", "imagemagick", "graphviz", "protobuf", "capnproto",
    ],
    eval_top100_packages = [
      # First 50 (core CLI, compilers, runtimes, databases, services)
      "ripgrep", "fd", "jq", "git", "curl", "openssl", "zlib", "zstd", "lz4", "xz",
      "bash", "coreutils", "findutils", "gnugrep", "gnused", "gawk", "gnumake", "cmake", "ninja", "pkg-config",
      "gcc", "clang", "lld", "mold", "rustc", "cargo", "go", "zig", "python3", "nodejs",
      "neovim", "tmux", "nushell", "nickel", "helix", "bat", "eza", "zoxide", "starship", "fzf",
      "sqlite", "postgresql", "redis", "caddy", "nginx", "ffmpeg", "imagemagick", "graphviz", "protobuf", "capnproto",
      # Second 50 (modern dev tools, networking, security, compression, build infra)
      "delta", "hyperfine", "tokei", "bottom", "procs", "dust", "sd", "choose", "xh", "tealdeer",
      "git-lfs", "gh", "lazygit", "jujutsu", "direnv", "just", "watchexec", "entr", "sccache", "ccache",
      "uv", "ruff", "bun", "deno", "pnpm", "yarn", "eslint", "typescript", "lua", "luajit",
      "ruby", "perl", "elixir", "erlang", "ocaml", "ghc", "cabal-install", "jdk", "gradle", "maven",
      "openssh", "gnupg", "age", "sops", "wireguard-tools", "nmap", "tcpdump", "iperf3", "rsync", "rclone",
    ],
    closure_graduation_targets = [
      "ripgrep",
      "jq",
      "fd",
      "bat",
      "zoxide",
      "starship",
      "curl",
      "git",
      "nickel",
      "nushell",
    ],
    delta_bump_targets = [
      "zlib",
      "openssl",
      "zstd",
    ],
    failure_taxonomy_classes = [
      "UnsupportedIFD",
      "ImpureEnvRequired",
      "UnmappedFlakePartsModule",
      "CustomShellHook",
      "MissingNativeTool",
      "ParityMismatch",
      "BuildTimeout",
      "NetworkFetchRequired",
      "NixBaselineFailed",
    ],
    ratchet_floors = {
      min_top100_manifest_count = 100,
      min_pilot_count = 20,
      # Floors sit at ~50% of the observed live values so they catch real regressions
      # (gated ratios are like-for-like only; see evals/results/CORPUS_SCOREBOARD.md).
      min_trial_cloned = 36,
      min_real_devshell_migrations = 10,
      min_devshell_activation_speedup_x = 4.0,
      min_search_exact_hits = 90,
      min_try_pinned_version_parity = 4,
      min_catalog_eval_cold_speedup_x = 1.5,
      min_catalog_eval_warm_speedup_x = 3.5,
      min_iroh_range_payload_ratio_x = 1.5,
      max_nix_invocations_in_mantle_path = 0,
    },
  }
) | NixpkgsSlicesContract
