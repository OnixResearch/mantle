# Nix ↔ Mantle Full Interoperability & Graduated Onramp

Mantle is designed so Nix users **never hit an all-or-nothing cliff**. You can share `/nix/store`, reuse your existing `flake.nix`, `flake.lock`, `devenv.nix`, `.drv` files, and Nix binary caches on day one, and graduate at your own pace from pure acceleration to 100% zero-Nix execution.

---

## Quick Start (60 Seconds, Zero Changes to `flake.nix`)

Inspect any Nix repository to see its readiness score, which features already run natively in Mantle, which stay in Hybrid passthrough (e.g. `nixosConfigurations`), and exact copy-paste next commands:

```sh
mantle onboard
mantle onboard --rosetta
```

Nothing is modified until you pass `--apply` or run a migration command explicitly.

---

## The 4-Stage Graduated Onramp

| Stage | Goal | What Changes | Rollback |
| --- | --- | --- | --- |
| **Stage 0: Coexist & Accelerate** | Speed up your existing Nix + Cargo workflow immediately | Enable `mantle rust-cache activate`, `mantle eval-daemon`, and `mantle direnv` — **zero changes** to `flake.nix` | Unset `RUSTC_WRAPPER` |
| **Stage 1: Hybrid Shims & Dual-Stack Repo** | Use Mantle natively for fast daily `nix` / `devenv` commands while keeping upstream `nix` for NixOS & legacy flakes | `mantle compat install --mode hybrid` + `mantle migrate-flake --output mantle.ncl --dual-envrc` | `mantle compat uninstall` |
| **Stage 2: Native Mantlepkgs + Foreign `.drv` Bridge** | Author packages & devShells in typed Nickel (`mantle.ncl`) with `mantlepkgs` partial evaluation while still building legacy `.drv` closures | `mantle mantlepkgs minify`, `mantle foreign-import`, optional `mantle migrate-flake --emit-flake-shim` for Nix-only teammates | Keep `flake.nix` in repo |
| **Stage 3: Zero-Nix Strict Mode** | Run with zero upstream `nix` binary required | `mantle compat install --mode strict --force` (`MANTLE_COMPAT_MODE=strict`) | `mantle compat install --mode hybrid --force` |

---

## Loop-Safe Hybrid Compat Mode (`MANTLE_COMPAT_MODE`)

Installing Mantle's shims into `~/.local/bin` (`mantle compat install --mode hybrid`) creates guarded `# mantle-compat-shim-v1` wrappers for `nix`, `nix-shell`, `nix-store`, `nix-prefetch-url`, and `devenv`:

- **Native zero-Nix fast path:** `nix develop`, `nix print-dev-env`, `nix shell`, `nix run`, `nix search`, `nix path-info`, `nix why-depends`, `nix derivation show`, `nix hash`, `nix store ping|ls|path-info|prefetch-file|verify|sign|gc`, `nix copy`, `nix flake metadata|show`, `nix eval`, `nix build /nix/store/...drv`, `nix-store`, `nix-prefetch-url`, and `devenv` execute natively in pure Rust.
- **Automatic loop-safe upstream fallback (`hybrid`):** Any Nix-only command (`nix flake update`, `nix flake lock`, `nix build .#nixosConfigurations...`, `nix repl`) transparently scans `$PATH`, skips every `# mantle-compat-shim-v1` wrapper and `current_exe()` so infinite recursion is impossible, and runs your upstream `nix` binary with exact arguments and exit code. Set `MANTLE_ONRAMP_HINTS=1` to print a 1-line migration tip on stderr whenever fallback triggers.
- **Strict zero-Nix mode (`strict`):** Set `MANTLE_COMPAT_MODE=strict` (or install with `--mode strict`) to fail closed with Rosetta Stone hints and never invoke upstream `nix`.
- **1-command reversible uninstall:** `mantle compat uninstall` removes **only** `# mantle-compat-shim-v1` shims and never touches upstream Nix binaries.

---

## Teammate-Safe Repository Coexistence

Migrating a shared repo does not force teammates off Nix:

```sh
mantle migrate-flake --output mantle.ncl --dual-envrc --emit-flake-shim
```

This generates:
1. `mantle.ncl` — self-contained zero-Nix Nickel devShell manifest.
2. `.envrc` (`# mantle-dual-envrc-v1`) — activates via `mantle direnv export --format bash` (<20 ms) when `mantle` is installed, and falls back to `use flake` on Nix-only machines.
3. `flake.mantle-compat.nix` (`# mantle-flake-compat-shim-v1`) — bidirectional bridge helper for existing `flake.nix` consumers.

---

## Bidirectional Interop Matrix

| Boundary | Nix → Mantle | Mantle → Nix |
| --- | --- | --- |
| **Store paths** | Shared `/nix/store` + NAR + Ed25519 `.narinfo` | Mantle writes standard `/nix/store` + signed `.narinfo` / `.nar.zst` |
| **Derivations** | `nix derivation show`, `mantle foreign-import`, `nix build *.drv` | Native Nickel plans lower to Nix-compatible store paths |
| **DevShells** | `mantle develop --from-flake-lock`, `mantle direnv`, `devenv` shim | Dual-stack `.envrc` + `flake.mantle-compat.nix` |
| **Binary Caches** | `nix copy --from/--to` + HTTP binary caches | `mantle rust-cache cas-serve` (HTTP + Ed25519 Iroh QUIC `:7781`) |
| **Worker Daemon** | `mantle nix-gateway` speaks Nix worker protocol 1.37 | `mantle setup --apply --nix-daemon` user unit |

---

## Nix → Mantle Command Rosetta Stone

Run `mantle onboard --rosetta` (or `mantle --json onboard --rosetta`) anytime for the live table:

| Category | Nix | Mantle | Mode |
| --- | --- | --- | --- |
| DevShells | `nix develop` | `mantle develop` / `mantle direnv export` | Native zero-Nix |
| DevShells | `nix shell nixpkgs#rg -c rg` | `mantle try rg -- rg` | Native zero-Nix |
| DevShells | `nix run nixpkgs#jq -- --version` | `mantle try jq -- jq --version` | Native zero-Nix |
| Discovery | `nix search nixpkgs ripgrep` | `mantle search ripgrep` | Native zero-Nix |
| Store | `nix path-info -S /nix/store/...` | `mantle tree /nix/store/...` | Native zero-Nix |
| Store | `nix why-depends <pkg> <dep>` | `mantle why <pkg>` / `nix why-depends` | Native zero-Nix |
| Store | `nix derivation show /nix/store/...drv` | `mantle compat nix derivation show ...drv` | Native zero-Nix |
| Store | `nix copy --from/--to <url> <paths>` | `mantle rust-cache cas-push-store` / `nix copy` | Native zero-Nix |
| Hashes | `nix hash path` / `nix-prefetch-url` | `mantle compat nix hash` / `mantle build --fix-hashes` | Native zero-Nix |
| Profiles | `nix profile list\|install\|remove` | `mantle profile list\|install\|remove` | Native zero-Nix |
| Build | `nix build /nix/store/...drv` | `mantle foreign-import` + `mantle build` | Native zero-Nix |
| NixOS/Flakes | `nix build .#nixosConfigurations...` | `mantle compat nix` (Hybrid passthrough) | Hybrid fallback |
| Migration | `flake.nix` + `.envrc` (`use flake`) | `mantle migrate-flake --output mantle.ncl --dual-envrc` | Coexistence |
