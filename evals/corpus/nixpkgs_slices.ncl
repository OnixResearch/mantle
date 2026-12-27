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
  closure_graduation_targets | Array NonEmptyString,
  delta_bump_targets | Array NonEmptyString,
  failure_taxonomy_classes | Array NonEmptyString,
  ratchet_floors | {
    min_top100_manifest_count | PositiveNumber,
    min_pilot_count | PositiveNumber,
    min_devshell_speedup_x | PositiveNumber,
    min_nixpkgs_eval_speedup_x | PositiveNumber,
    min_iroh_wire_reduction_x | PositiveNumber,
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
    closure_graduation_targets = [
      "gcc",
      "clang",
      "openssl",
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
    ],
    ratchet_floors = {
      min_top100_manifest_count = 100,
      min_pilot_count = 20,
      min_devshell_speedup_x = 5.0,
      min_nixpkgs_eval_speedup_x = 10.0,
      min_iroh_wire_reduction_x = 100.0,
      max_nix_invocations_in_mantle_path = 0,
    },
  }
) | NixpkgsSlicesContract
