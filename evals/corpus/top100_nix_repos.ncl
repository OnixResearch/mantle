# Typed Nickel corpus manifest: Top 100 Popular Nix GitHub Repositories.
#
# Stratified across 3 ecosystem categories to prevent cherry-picking:
#   - framework (15): flake frameworks, builders, toolchains, formatters
#   - infra_os  (20): NixOS/nix-darwin/deployment/secrets/VM modules
#   - app       (65): high-star real-world applications (not every app repo ships a
#                     root flake.nix; the runner records `has_flake` per cloned repo and
#                     never counts a flake-less repo as a migration success or failure)
#
# All 20 `pilot = true` repos were verified to ship a root flake.nix.
#
# Refresh the pinned commit SHAs in `evals/corpus/top100_pins.json` (pure Rust, no Nushell):
#   mantle-corpus-eval pin-top100 --pilot-only   # fast 20-repo pilot
#   mantle-corpus-eval pin-top100                # full 100-repo corpus
let NonEmptyString =
  std.contract.from_predicate (fun s => std.is_string s && std.string.length s > 0)
in
let Category =
  std.contract.from_predicate (fun s =>
    s == "framework" || s == "infra_os" || s == "app"
  )
in
let FlakePattern =
  std.contract.from_predicate (fun s =>
    s == "mkShell"
    || s == "flake-utils"
    || s == "flake-parts"
    || s == "crane"
    || s == "naersk"
    || s == "devenv"
    || s == "nixos-module"
    || s == "custom-overlay"
  )
in
let RepoEntry = {
  rank | Number,
  owner | NonEmptyString,
  repo | NonEmptyString,
  category | Category,
  flake_pattern | FlakePattern,
  devshell_attr | NonEmptyString | default = "default",
  package_attr | NonEmptyString | default = "default",
  pilot | Bool | default = false,
}
in
let Top100Corpus = {
  schema | std.contract.Equal "mantle.corpus-top100-nix.v1",
  expected_count | std.contract.Equal 100,
  pilot_count | std.contract.Equal 20,
  repos | Array RepoEntry,
}
in
(
  {
    schema = "mantle.corpus-top100-nix.v1",
    expected_count = 100,
    pilot_count = 20,
    repos = [
      # --- Category 1: Flake Frameworks & Toolchains (15) ---
      { rank = 1, owner = "nix-community", repo = "home-manager", category = "framework", flake_pattern = "nixos-module", pilot = true },
      { rank = 2, owner = "cachix", repo = "devenv", category = "framework", flake_pattern = "devenv", pilot = true },
      { rank = 3, owner = "numtide", repo = "flake-utils", category = "framework", flake_pattern = "flake-utils", pilot = true },
      { rank = 4, owner = "hercules-ci", repo = "flake-parts", category = "framework", flake_pattern = "flake-parts", pilot = true },
      { rank = 5, owner = "ipetkov", repo = "crane", category = "framework", flake_pattern = "crane", pilot = true },
      { rank = 6, owner = "nix-community", repo = "fenix", category = "framework", flake_pattern = "custom-overlay", pilot = true },
      { rank = 7, owner = "oxalica", repo = "rust-overlay", category = "framework", flake_pattern = "custom-overlay" },
      { rank = 8, owner = "nix-community", repo = "naersk", category = "framework", flake_pattern = "naersk" },
      { rank = 9, owner = "nix-community", repo = "dream2nix", category = "framework", flake_pattern = "flake-parts" },
      { rank = 10, owner = "numtide", repo = "treefmt-nix", category = "framework", flake_pattern = "flake-parts" },
      { rank = 11, owner = "nix-community", repo = "nix-direnv", category = "framework", flake_pattern = "flake-utils", pilot = true },
      { rank = 12, owner = "kamadorueda", repo = "alejandra", category = "framework", flake_pattern = "flake-utils" },
      { rank = 13, owner = "nix-community", repo = "nixpkgs-fmt", category = "framework", flake_pattern = "flake-utils" },
      { rank = 14, owner = "numtide", repo = "devshell", category = "framework", flake_pattern = "mkShell" },
      { rank = 15, owner = "DeterminateSystems", repo = "flake-schemas", category = "framework", flake_pattern = "mkShell" },

      # --- Category 2: NixOS, Darwin & Infrastructure (20) ---
      { rank = 16, owner = "LnL7", repo = "nix-darwin", category = "infra_os", flake_pattern = "nixos-module", pilot = true },
      { rank = 17, owner = "nix-community", repo = "disko", category = "infra_os", flake_pattern = "nixos-module", pilot = true },
      { rank = 18, owner = "Mic92", repo = "sops-nix", category = "infra_os", flake_pattern = "nixos-module", pilot = true },
      { rank = 19, owner = "ryantm", repo = "agenix", category = "infra_os", flake_pattern = "nixos-module" },
      { rank = 20, owner = "nix-community", repo = "impermanence", category = "infra_os", flake_pattern = "nixos-module" },
      { rank = 21, owner = "serokell", repo = "deploy-rs", category = "infra_os", flake_pattern = "flake-utils" },
      { rank = 22, owner = "zhaofengli", repo = "colmena", category = "infra_os", flake_pattern = "flake-utils" },
      { rank = 23, owner = "nix-community", repo = "nixos-anywhere", category = "infra_os", flake_pattern = "flake-parts" },
      { rank = 24, owner = "nix-community", repo = "nixos-generators", category = "infra_os", flake_pattern = "nixos-module" },
      { rank = 25, owner = "astro", repo = "microvm.nix", category = "infra_os", flake_pattern = "nixos-module" },
      { rank = 26, owner = "nix-community", repo = "lanzaboote", category = "infra_os", flake_pattern = "flake-parts" },
      { rank = 27, owner = "NixOS", repo = "nixos-hardware", category = "infra_os", flake_pattern = "nixos-module" },
      { rank = 28, owner = "nix-community", repo = "NixOS-WSL", category = "infra_os", flake_pattern = "nixos-module" },
      { rank = 29, owner = "Jovian-Experiments", repo = "Jovian-NixOS", category = "infra_os", flake_pattern = "nixos-module" },
      { rank = 30, owner = "clan-lol", repo = "clan-core", category = "infra_os", flake_pattern = "flake-parts" },
      { rank = 31, owner = "nix-community", repo = "nh", category = "infra_os", flake_pattern = "crane" },
      { rank = 32, owner = "nix-community", repo = "nix-index", category = "infra_os", flake_pattern = "flake-utils" },
      { rank = 33, owner = "nix-community", repo = "nix-index-database", category = "infra_os", flake_pattern = "mkShell" },
      { rank = 34, owner = "DeterminateSystems", repo = "nix-installer", category = "infra_os", flake_pattern = "crane" },
      { rank = 35, owner = "cachix", repo = "cachix", category = "infra_os", flake_pattern = "flake-utils" },

      # --- Category 3: Top Real-World Applications with Root flake.nix (65) ---
      { rank = 36, owner = "helix-editor", repo = "helix", category = "app", flake_pattern = "crane", pilot = true },
      { rank = 37, owner = "ghostty-org", repo = "ghostty", category = "app", flake_pattern = "mkShell", pilot = true },
      { rank = 38, owner = "hyprwm", repo = "Hyprland", category = "app", flake_pattern = "mkShell", pilot = true },
      { rank = 39, owner = "YaLTeR", repo = "niri", category = "app", flake_pattern = "crane", pilot = true },
      { rank = 40, owner = "sxyazi", repo = "yazi", category = "app", flake_pattern = "mkShell", pilot = true },
      { rank = 41, owner = "jj-vcs", repo = "jj", category = "app", flake_pattern = "flake-utils", pilot = true },
      { rank = 42, owner = "atuinsh", repo = "atuin", category = "app", flake_pattern = "crane", pilot = true },
      { rank = 43, owner = "nix-community", repo = "comma", category = "app", flake_pattern = "naersk", pilot = true },
      { rank = 44, owner = "nix-community", repo = "nurl", category = "app", flake_pattern = "mkShell", pilot = true },
      { rank = 45, owner = "tweag", repo = "nickel", category = "app", flake_pattern = "flake-utils", pilot = true },
      { rank = 46, owner = "zellij-org", repo = "zellij", category = "app", flake_pattern = "flake-utils" },
      { rank = 47, owner = "wezterm", repo = "wezterm", category = "app", flake_pattern = "flake-utils" },
      { rank = 48, owner = "neovim", repo = "neovim", category = "app", flake_pattern = "mkShell" },
      { rank = 49, owner = "nushell", repo = "nushell", category = "app", flake_pattern = "flake-utils" },
      { rank = 50, owner = "starship", repo = "starship", category = "app", flake_pattern = "flake-utils" },
      { rank = 51, owner = "eza-community", repo = "eza", category = "app", flake_pattern = "flake-utils" },
      { rank = 52, owner = "ajeetdsouza", repo = "zoxide", category = "app", flake_pattern = "flake-utils" },
      { rank = 53, owner = "sharkdp", repo = "bat", category = "app", flake_pattern = "flake-utils" },
      { rank = 54, owner = "oxalica", repo = "nil", category = "app", flake_pattern = "flake-utils" },
      { rank = 55, owner = "nix-community", repo = "nixd", category = "app", flake_pattern = "flake-parts" },
      { rank = 56, owner = "typst", repo = "typst", category = "app", flake_pattern = "mkShell" },
      { rank = 57, owner = "astral-sh", repo = "uv", category = "app", flake_pattern = "flake-utils" },
      { rank = 58, owner = "astral-sh", repo = "ruff", category = "app", flake_pattern = "flake-utils" },
      { rank = 59, owner = "gleam-lang", repo = "gleam", category = "app", flake_pattern = "flake-utils" },
      { rank = 60, owner = "foundry-rs", repo = "foundry", category = "app", flake_pattern = "flake-utils" },
      { rank = 61, owner = "paradigmxyz", repo = "reth", category = "app", flake_pattern = "flake-utils" },
      { rank = 62, owner = "surrealdb", repo = "surrealdb", category = "app", flake_pattern = "flake-utils" },
      { rank = 63, owner = "qdrant", repo = "qdrant", category = "app", flake_pattern = "flake-utils" },
      { rank = 64, owner = "meilisearch", repo = "meilisearch", category = "app", flake_pattern = "flake-utils" },
      { rank = 65, owner = "tailscale", repo = "tailscale", category = "app", flake_pattern = "flake-utils" },
      { rank = 66, owner = "caddyserver", repo = "caddy", category = "app", flake_pattern = "flake-utils" },
      { rank = 67, owner = "zed-industries", repo = "zed", category = "app", flake_pattern = "flake-utils" },
      { rank = 68, owner = "lapce", repo = "lapce", category = "app", flake_pattern = "flake-utils" },
      { rank = 69, owner = "biomejs", repo = "biome", category = "app", flake_pattern = "flake-utils" },
      { rank = 70, owner = "denoland", repo = "deno", category = "app", flake_pattern = "flake-utils" },
      { rank = 71, owner = "oven-sh", repo = "bun", category = "app", flake_pattern = "flake-utils" },
      { rank = 72, owner = "ziglang", repo = "zig", category = "app", flake_pattern = "mkShell" },
      { rank = 73, owner = "mitchellh", repo = "zig-overlay", category = "app", flake_pattern = "flake-utils" },
      { rank = 74, owner = "leanprover", repo = "lean4", category = "app", flake_pattern = "flake-utils" },
      { rank = 75, owner = "roc-lang", repo = "roc", category = "app", flake_pattern = "flake-utils" },
      { rank = 76, owner = "idris-lang", repo = "Idris2", category = "app", flake_pattern = "flake-utils" },
      { rank = 77, owner = "elixir-lang", repo = "elixir", category = "app", flake_pattern = "flake-utils" },
      { rank = 78, owner = "purescript", repo = "purescript", category = "app", flake_pattern = "flake-utils" },
      { rank = 79, owner = "agda", repo = "agda", category = "app", flake_pattern = "flake-utils" },
      { rank = 80, owner = "coq", repo = "coq", category = "app", flake_pattern = "flake-utils" },
      { rank = 81, owner = "bytecodealliance", repo = "wasmtime", category = "app", flake_pattern = "flake-utils" },
      { rank = 82, owner = "spinframework", repo = "spin", category = "app", flake_pattern = "flake-utils" },
      { rank = 83, owner = "cloud-hypervisor", repo = "cloud-hypervisor", category = "app", flake_pattern = "flake-utils" },
      { rank = 84, owner = "firecracker-microvm", repo = "firecracker", category = "app", flake_pattern = "flake-utils" },
      { rank = 85, owner = "tokio-rs", repo = "tokio", category = "app", flake_pattern = "flake-utils" },
      { rank = 86, owner = "serde-rs", repo = "serde", category = "app", flake_pattern = "flake-utils" },
      { rank = 87, owner = "BurntSushi", repo = "ripgrep", category = "app", flake_pattern = "flake-utils" },
      { rank = 88, owner = "sharkdp", repo = "fd", category = "app", flake_pattern = "flake-utils" },
      { rank = 89, owner = "junegunn", repo = "fzf", category = "app", flake_pattern = "flake-utils" },
      { rank = 90, owner = "jqlang", repo = "jq", category = "app", flake_pattern = "flake-utils" },
      { rank = 91, owner = "mikefarah", repo = "yq", category = "app", flake_pattern = "flake-utils" },
      { rank = 92, owner = "dandavison", repo = "delta", category = "app", flake_pattern = "flake-utils" },
      { rank = 93, owner = "extrawurst", repo = "gitui", category = "app", flake_pattern = "flake-utils" },
      { rank = 94, owner = "jesseduffield", repo = "lazygit", category = "app", flake_pattern = "flake-utils" },
      { rank = 95, owner = "ClementTsang", repo = "bottom", category = "app", flake_pattern = "flake-utils" },
      { rank = 96, owner = "aristocratos", repo = "btop", category = "app", flake_pattern = "flake-utils" },
      { rank = 97, owner = "chmln", repo = "sd", category = "app", flake_pattern = "flake-utils" },
      { rank = 98, owner = "bootandy", repo = "dust", category = "app", flake_pattern = "flake-utils" },
      { rank = 99, owner = "Byron", repo = "gitoxide", category = "app", flake_pattern = "flake-utils" },
      { rank = 100, owner = "NixOS", repo = "nix", category = "app", flake_pattern = "flake-parts" },
    ],
  }
) | Top100Corpus
