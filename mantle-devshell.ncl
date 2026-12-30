# Native zero-Nix developer shell for OnixResearch/mantle (`mantle.devshell.v1`).
#
# Evaluated directly by `mantle direnv export` using Mantle's built-in Nickel
# evaluator (`crunch-eval`) with zero `nix` binary and zero `flake.nix`, and
# cached under `${XDG_CACHE_HOME:-$HOME/.cache}/mantle/direnv` for <5ms warm hits.
let DevShell = {
  schema | std.contract.Equal "mantle.devshell.v1",
  name | String,
  packages | Array String | default = [],
  env | { _ : String } | default = {},
  path_prepend | Array String | default = [],
  unset | Array String | default = [],
}
in

{
  schema = "mantle.devshell.v1",
  name = "mantle-dev",
  packages = [],
  env = {
    CARGO_INCREMENTAL = "0",
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER = "cc",
    MANTLE_ZERO_NIX_DEVSHELL = "1",
    RUST_BACKTRACE = "1",
    SNIX_BUILD_SANDBOX_SHELL = "/bin/sh",
    TMPDIR = "/tmp",
  },
  path_prepend = [
    "/run/current-system/sw/bin",
  ],
  unset = [
    "RUSTC_WRAPPER",
  ],
} | DevShell
