# Mantle command reference

Catalog BLAKE3: `7eb2279cb967384376eac4b6d4eb9aba9a87de7b5d4cd4198e6a76945d1b2d9a`

## Daily commands

### `mantle attest show`

Show an artifact attestation for a store path

- Mutation: `store-state`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle build`

Evaluate and build derivation(s)

- Mutation: `store-state`
- Network: `optional`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle check`

Validate project manifest, lockfile, and generated inputs

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle doctor`

Run operator preflight checks for a workflow profile (no-mutate unless `--repair` is passed)

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle refresh`

Refresh selected or all project inputs

- Mutation: `project-files`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle show`

Show resolved input state from the lockfile

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

## Advanced commands

### `mantle add`

Add packages to `mantle.ncl` / `crunch.ncl` devShell cleanly (like `cargo add`)

- Mutation: `project-files`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle adopt`

60-second universal on-ramp: adopt an existing ELF64 binary, Nix store entry directory, OCI layer directory, or Cargo target binary into `/mantle/store/<blake3-32>-<name>` via pure Rust `$ORIGIN` relocation + `MANTLEPROV01` provenance stamping (zero patchelf/nix-daemon)

- Mutation: `store-state`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle attest`

Attestation inspection and verification commands

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle attest closure`

Assemble and print a runtime closure attestation for one or more roots

- Mutation: `store-state`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle attest diff`

Diff two attestation documents or artifact selectors

- Mutation: `store-state`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle attest key-show`

Show the trusted public key token for an existing signing keypair

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle attest policy-init`

Initialize verifier-local policy and revocation files in a verification directory

- Mutation: `project-files`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle attest project`

Render a project attestation from crunch-project.ncl, crunch.lock, and selected roots

- Mutation: `store-state`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle attest release-show`

Show a signed release attestation from a verification directory

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle attest release-verify`

Verify a release attestation, witness set, and policy from a verification directory

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle attest verify`

Verify attestation bytes against canonical reconstruction

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle attest verify artifact`

Verify a persisted artifact attestation

- Mutation: `store-state`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle attest verify closure`

Verify a persisted runtime closure attestation

- Mutation: `store-state`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle attest verify project`

Verify a synthesized project attestation against a saved envelope/file or expected digest

- Mutation: `store-state`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle attest witness-create`

Create and sign a witness attestation under a verification directory

- Mutation: `project-files`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle attest witness-import`

Import returned witness sidecars into a verification directory

- Mutation: `project-files`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle attest witness-show`

Show witness attestations from a verification directory

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle completions`

Generate dynamic shell completion scripts (`fish`, `zsh`, `bash`, `nu`)

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle daemon`

Talk to the persistent `mantled` incremental DICE + `.rmeta` pipelining daemon (`status`, `build`, `query`, `stop`)

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle daemon build`

Build a Cargo workspace via `mantled` with true 2-stage `.rmeta` + `.rlib` pipelining and optional SLSA-4 stamping

- Mutation: `store-state`
- Network: `optional`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle daemon cargo-build`

Build a real Cargo workspace end-to-end through warm `mantled` (`build.rs`, `proc-macro`, `crates.io`, features, `.cas/`)

- Mutation: `store-state`
- Network: `optional`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle daemon cpp-build`

Build a C/C++ shared-library + binary manifest through warm `mantled` (auto-PCH + ELF ABI cutoff + sub-ms inotify no-op)

- Mutation: `store-state`
- Network: `optional`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle daemon query`

Run a graph query (`rdeps(...)`, `deps(...)`, `//...`) through the warm `mantled` daemon

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle daemon status`

Ping `mantled` and print its live epoch, watched dirs, fleet peers, and Ed25519 signing key

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle daemon stop`

Gracefully shut down `mantled` and flush its cross-restart snapshot

- Mutation: `store-state`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle dag`

Language-agnostic polyglot action DAG execution with pluggable early cutoff (Go, Zig, TypeScript, Python, Native ABI, Codegen)

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle dag build`

Execute a language-agnostic polyglot action DAG manifest with pluggable early cutoff & `.cas/`

- Mutation: `store-state`
- Network: `optional`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle debug`

Instant time-travel sandbox debugger for `mantle.flake-replay.v1` bundles and `mantle.debug-snapshot.v1` snapshots

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle diff`

Show an `nvd`-style closure diff (added, removed, changed, net delta bytes) between two store paths

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle direnv`

Sub-5ms native direnv export cache and direct zero-direnv shell hooks (`nu`, `zsh`, `fish`, `bash`, `sh`)

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle direnv export`

Fast-path content-addressed shell environment export (sub-5ms warm cache hit, zero `.direnv/` clutter)

- Mutation: `store-state`
- Network: `optional`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle direnv hook`

Emit a direct zero-direnv native shell auto-activation hook (`nu`, `zsh`, `fish`, `bash`, `sh`)

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle elf`

ELF64 Shrinkwrap, `storeld` symbol indexing, and O(1) provenance stamping

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle elf abi`

Extract canonical ELF64 `.dynsym` exported ABI surface & `mantle.elf-abi.v1` BLAKE3 digest

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle elf abi-diff`

Compare exported ELF64 `.dynsym` ABIs between two shared libraries for zero-rebuild early cutoff

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle elf composefs-emit`

Emit deterministic `mantle.composefs-image.v1` manifest + `fs-verity` SHA-256 Merkle roots backed by Aspen CAS

- Mutation: `project-files`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle elf composefs-verify`

Verify a `mantle.composefs-image.v1` manifest + every CAS object BLAKE3 and `fs-verity` SHA-256 Merkle root

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle elf cpp-build`

Build a C/C++ shared-library + binary manifest with ELF `.dynsym` ABI early cutoff & local CAS

- Mutation: `store-state`
- Network: `optional`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle elf make-relocatable`

Pure-Rust ELF64 relocator (`$ORIGIN` or store-prefix mode, zero `patchelf`/`readelf`)

- Mutation: `project-files`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle elf minify-closure`

Minify an ELF64 closure by pruning dead `.so` libs, sealing `$ORIGIN` headers, and emitting a `storeld` link plan

- Mutation: `store-state`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle elf read`

Read `.note.mantle.provenance` from an ELF64 binary in O(1) constant memory

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle elf shrinkwrap`

Inspect ELF64 `DT_NEEDED` Shrinkwrap plan and optional `storeld` symbol offset table & codegen

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle elf stamp`

Stamp `.note.mantle.provenance` into an ELF64 binary in O(1) constant memory

- Mutation: `project-files`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle elf stamp-provenance`

Stamp signed `.note.mantle.provenance` + O(1) `MANTLEPROV01` EOF trailer for Linux 7.3 BPF-LSM

- Mutation: `project-files`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle elf storeld-bench`

Benchmark `storeld` `O(store paths)` codegen and live trampoline dispatch vs `dlsym`

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle elf storeld-emit`

Emit real `O(store paths)` `storeld` assembly trampolines (`.s`) and C loader (`loader.c`)

- Mutation: `project-files`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle elf verify-provenance`

Cryptographically verify `.note.mantle.provenance` + `MANTLEPROV01` EOF trailer against trusted Ed25519 pubkey(s)

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle eval`

Evaluate a .ncl file in-process and print canonical JSON (zero nickel subprocesses)

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle graph`

Show a semantic build graph rooted at an output/proof/source identity or alias

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle home`

Transactionally plan, diff, apply, inspect, and roll back user home environments

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle home apply`

Transactionally apply a home manifest with fail-closed conflicts and automatic rollback

- Mutation: `project-and-store`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle home diff`

Compare a home manifest against live files, user units, and the active generation ledger

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle home doctor`

Audit live `$HOME`, state directory permissions, ledger health, and managed drift

- Mutation: `project-and-store`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle home generations`

List recorded `mantle home` generations with active marker, BLAKE3 digest, and file counts

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle home import-hm`

Import an existing Home Manager generation into a `mantle.home-manifest.v1` manifest

- Mutation: `project-files`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle home plan`

Evaluate a home manifest and print a deterministic apply plan without mutating disk

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle home rollback`

Atomically roll back `$HOME` to the previous or a specified generation

- Mutation: `project-and-store`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle home status`

Report the active `mantle home` generation, ownership tier counts, and live drift

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle home watch`

Watch a home manifest (and optional directory) by BLAKE3 digest and live-apply on change

- Mutation: `project-and-store`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle ide`

Zero-contention IDE project generators (`rust-project.json` for `rust-analyzer`)

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle ide cargo-build`

Build a real Cargo workspace end-to-end (build.rs, proc-macro, crates.io registry, features, and local .cas/)

- Mutation: `store-state`
- Network: `optional`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle ide cargo-graph`

Lower a real `Cargo.lock` + workspace + local registry/vendor tree into a lock-free dependency graph (with proc-macro & build.rs detection)

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle ide rust-project`

Emit a zero-contention `rust-project.json` for `rust-analyzer` directly from workspace TOMLs

- Mutation: `project-files`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle init`

Initialize a new Mantle project (manifest, lockfile, .mantle/)

- Mutation: `project-files`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle log`

Show a stored build log

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle mantlepkgs`

Generate, verify, plan, and build locked Mantlepkgs catalogs

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle mantlepkgs build`

Rebuild one verified package with Nix-free catalog consumption and no substitution

- Mutation: `store-state`
- Network: `optional`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle mantlepkgs corpus-verify`

Seal and verify one pinned external-corpus evidence record

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle mantlepkgs domain-adapt`

Adapt one verified v1 generation into one explicit domain shard

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle mantlepkgs domain-compose`

Seal typed domain identities and compose one deterministic public catalog

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle mantlepkgs generate`

Run the explicit locked Nixpkgs producer and publish one complete catalog generation

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle mantlepkgs impact`

Compare two contracted snapshots and write one deterministic impact report

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle mantlepkgs minify`

Partially evaluate and minify a verified Mantlepkgs cohort generation (Autoconf CSE, verbatim collapse, tool substitution)

- Mutation: `project-files`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle mantlepkgs minify-prove`

Execute original vs minified builds, prove bit-identical BLAKE3 output equivalence, and emit a witness receipt

- Mutation: `store-state`
- Network: `optional`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle mantlepkgs plan`

Compile one verified catalog package into the ordinary foreign executable plan

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle mantlepkgs prepare-sources`

Bind recorded foreign source paths into one explicit source bundle

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle mantlepkgs publish`

Publish previously recorded producer facts without running Nix

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle mantlepkgs update-advisory-observe`

Record one bounded OSV or Repology response or explicit failure

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle mantlepkgs update-execute`

Publish one immutable updated output tree after complete preimage validation

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle mantlepkgs update-plan`

Replay saved observations and write one deterministic dry-run update plan

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle mantlepkgs update-policy-seal`

Seal one typed update policy with its canonical BLAKE3 identity

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle mantlepkgs update-source-observe`

Record one bounded source response or explicit source failure

- Mutation: `none`
- Network: `optional`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle mantlepkgs validate`

Evaluate and validate a typed Mantlepkgs Nickel manifest without running Nix

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle mantlepkgs validation-build`

Realize one separate validation root through the ordinary foreign build boundary

- Mutation: `store-state`
- Network: `optional`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle mantlepkgs verify`

Verify one complete catalog generation and every bound artifact

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle mantlepkgs version`

Resolve historical package versions before ordinary Mantlepkgs production

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle mantlepkgs version index`

Observe one exact revision cohort and publish a compact per-system index

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle mantlepkgs version recheck`

Recheck selected revisions and emit existing Mantlepkgs manifests

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle mantlepkgs version resolve`

Replay a saved index and publish deterministic receipts and revision groups

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle migrate-flake`

Migrate a project's `flake.nix` / `devenv.nix` devShell into a self-contained zero-Nix `mantle.ncl` with optional dual-stack `.envrc` and `flake.nix` compat shim

- Mutation: `project-files`
- Network: `optional`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle mount`

Mount live FUSE 3 filesystems (`store` lazy `/nix/store`, `omnibin` zero-install `$PATH`)

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle mount bao-range`

Mount a 16 KiB Bao chunk-range-streaming FUSE 3 tree (never downloads untouched pages of huge artifacts)

- Mutation: `none`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle mount omnibin`

Mount a read-only `omnibin` FUSE 3 `$PATH` directory exposing all indexed nixpkgs binaries

- Mutation: `store-state`
- Network: `optional`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle mount store`

Mount a live read-only FUSE 3 lazy `/nix/store` filesystem (metadata-only hydration, on-demand NAR fetch)

- Mutation: `store-state`
- Network: `optional`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle mount virtual`

Mount a zero-materialization FUSE 3 virtual output tree backed by Bao/Iroh `BlobTicket`s

- Mutation: `none`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle onboard`

Guided Nix -> Mantle readiness audit, command Rosetta Stone, and graduated onramp

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle platform`

Inspect OS-agnostic host platform profile, Linux remote-offload routing, service manifests, and crate portability audits

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle plumbing`

List all advanced, compatibility, bootstrap, and internal plumbing commands

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle profile`

Compose exact admitted packages into atomic, retained user generations

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle profile generations`

Inspect retained and pending generations

- Mutation: `project-and-store`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-user-profile-report-v1`

### `mantle profile install`

Install an exact admitted package request, optionally replacing its named slot

- Mutation: `project-and-store`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-user-profile-report-v1`

### `mantle profile list`

Inspect the selected package manifest

- Mutation: `project-and-store`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-user-profile-report-v1`

### `mantle profile remove`

Remove a named slot, retaining earlier generations

- Mutation: `project-and-store`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-user-profile-report-v1`

### `mantle profile remove-generation`

Delete an inactive generation and release only its own retention pins

- Mutation: `project-and-store`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-user-profile-report-v1`

### `mantle profile rollback`

Select the preceding retained generation

- Mutation: `project-and-store`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-user-profile-report-v1`

### `mantle profile switch`

Select an existing generation after current output admission

- Mutation: `project-and-store`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-user-profile-report-v1`

### `mantle pull`

Download and Bao-verify a file from an Iroh `BlobTicket`

- Mutation: `project-files`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle query`

Query the build target graph (`//...`, `deps()`, `rdeps()`, `somepath()`, `allpaths()`, `kind()`, `+`/`-`/`^`)

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle remote`

Remote builder access, ticket, and server commands

- Mutation: `none`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle remote debug`

Inspect, plan replay, execute replay, or retain remote failure debug bundles

- Mutation: `none`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle remote debug gc`

Delete only expired unleased remote failure debug roots

- Mutation: `store-state`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle remote debug inspect`

Validate and render one bounded redacted bundle summary without executing anything

- Mutation: `none`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle remote debug replay`

Execute the stored request as a new fenced attempt through ordinary admission

- Mutation: `none`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle remote debug replay-plan`

Validate and render a side-effect-free replay plan

- Mutation: `none`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle remote gateway`

Explicitly configured owner-private Nix and asynchronous build gateway

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle remote gateway binding`

Print the exact public tuple digest which a holder invocation must sign

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle remote gateway call`

Send one bounded credential envelope without printing its credentials

- Mutation: `none`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle remote gateway nix-import-once`

Serve one exactly authorized bounded signed NAR import, never a shell

- Mutation: `store-state`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle remote gateway nix-once`

Serve one Nix connection with one explicitly signed concrete build grant

- Mutation: `store-state`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle remote gateway nix-store-read-binding`

Print the public binding for one exact store path, opcode and generation

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle remote gateway nix-store-read-once`

Serve one exact holder-authorized Nix store query on a private socket

- Mutation: `none`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle remote gateway nix-upload-binding`

Print the public operation digest for an exact NAR header and byte bound

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle remote gateway provision-quota`

Explicitly initialize an empty owner-private quota ledger, never keys

- Mutation: `store-state`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle remote gateway quota-fault-campaign`

Run the real isolated quota journal fault fixture; not a VM campaign

- Mutation: `store-state`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle remote gateway read`

Serve only verified Nix store reads on the existing private socket

- Mutation: `none`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle remote gateway serve`

Serve bounded asynchronous requests on an explicit owner-private socket

- Mutation: `store-state`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle remote live`

Serve or follow transient build facts outside build and store authority

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle remote live serve`

Serve bounded live build facts over a local Unix socket

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle remote live subscribe`

Subscribe to the current matching set and later changes as NDJSON

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-live-build-protocol-v1`

### `mantle remote pool`

Validate an explicitly selected worker pool without dispatching

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle remote pool check`

Admit a selected pool against current bindings and caller-owned descriptors

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-remote-pool-preflight-v1`

### `mantle remote pool plan`

Render the intended routes of a selected pool without credentials or side effects

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-remote-pool-plan-v1`

### `mantle remote serve`

Print remote server protocol metadata or serve one framed stdio session

- Mutation: `store-state`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle remote status`

Print redacted remote queue, worker, and ticket status

- Mutation: `none`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle remote ticket`

Ticket management

- Mutation: `none`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle remote ticket create`

Create a redacted bearer ticket record

- Mutation: `store-state`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle remote ticket inspect`

Inspect one verifier-only ticket record

- Mutation: `none`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle remote ticket list`

List verifier-only ticket records

- Mutation: `none`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle remote ticket migrate-legacy`

Invalidate every plaintext-era ticket and upgrade state to verifier-only schema

- Mutation: `none`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle remote ticket revoke`

Revoke one ticket

- Mutation: `store-state`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle remote ticket rotate-keys`

Rotate service keys and invalidate tickets tied to older verifier key ids

- Mutation: `store-state`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle rm`

Remove packages from `mantle.ncl` / `crunch.ncl` devShell

- Mutation: `project-files`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle run`

Build and run an executable from a project package or .ncl file

- Mutation: `store-state`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle sbom`

Generate a deterministic CycloneDX 1.5 or SPDX 2.3 SBOM JSON document from `Cargo.lock`

- Mutation: `project-files`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle search`

Search local store paths and indexed nixpkgs binaries/attributes in <10ms

- Mutation: `none`
- Network: `optional`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle serve`

Start Mantle daemons (`cache`, `grpc`, `nix-daemon`, `eval`, `mesh`)

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle serve cache`

Serve a Harmonia-compatible Nix HTTP binary cache

- Mutation: `none`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle serve daemon`

Start the unified `mantled` incremental DICE + Linux `inotify` + `.rmeta` Cargo pipelining daemon

- Mutation: `store-state`
- Network: `optional`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle serve eval`

Start the persistent incremental Nickel evaluation daemon

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle serve eval ping`

Probe a running eval daemon for liveness and live cache telemetry without evaluating

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle serve eval query`

Query a running persistent incremental Nickel 1.18 evaluation daemon

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle serve eval serve`

Run a persistent loopback incremental Nickel 1.18 evaluation daemon

- Mutation: `store-state`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle serve grpc`

Serve the `nix.remote.NixRemote` gRPC store & quorum mesh endpoint

- Mutation: `store-state`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle serve mesh`

Serve the unified Iroh 1.5.0 store, lookup, gossip, and eval-cache mesh

- Mutation: `store-state`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle serve nix-daemon`

Serve the native Nix worker-protocol (`nix-daemon`) Unix socket

- Mutation: `store-state`
- Network: `optional`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle setup`

One-command environment setup and verification (shims, shell hooks, nix-index, systemd user units)

- Mutation: `project-and-store`
- Network: `optional`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle share`

Share a local file over live Iroh P2P QUIC and mint a Bao-verified `BlobTicket`

- Mutation: `none`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle shell`

Enter a development shell from crunch.ncl devShells or a bridged Nix flake devShell

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle status`

One-screen live dashboard of store usage, mounts, daemons, zero-Nix mode, and project context

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store`

Inspect the store's PathInfo database

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store add-path`

Ingest a local file or directory into Mantle's local store in pure Rust (zero `nix` binary)

- Mutation: `store-state`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store adopt`

Adopt one or more materialized `<store-prefix>/<hash>-<name>` paths from disk into Mantle's local store

- Mutation: `store-state`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store archive`

Export, import, or list a Mantle-native single-file store archive

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store archive export`

Export selected store paths and recursive closure to an archive

- Mutation: `store-state`
- Network: `optional`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store archive import`

Import a Mantle-native or supported compatibility archive

- Mutation: `store-state`
- Network: `optional`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store archive list`

List archive contents without importing

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store composition`

Plan or realize an experimental frontend-neutral castore composition root

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store composition plan`

Validate a bounded generic projection and report canonical identities

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-composition-plan-v1`

### `mantle store composition realize`

Realize a validated composition from complete local castore roots

- Mutation: `store-state`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-composition-receipt-v1`

### `mantle store delta`

Plan, apply, verify, serve, pull, or sync FastCDC chunk-level delta transfers (TCP or Ed25519 QUIC)

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store delta apply`

Verify and apply a FastCDC delta envelope against a local base file

- Mutation: `project-files`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store delta plan`

Plan a verified FastCDC chunk delta envelope from a base file to a target file

- Mutation: `project-files`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store delta pull`

Pull and cryptographically verify a target blob over TCP or Ed25519-authenticated QUIC using MPR1/MPD1 FastCDC delta negotiation

- Mutation: `store-state`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store delta serve`

Serve BLAKE3-indexed blobs or live Mantle store NARs over TCP or Ed25519-authenticated QUIC using the MPR1/MPD1 FastCDC peer delta protocol

- Mutation: `none`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store delta sync`

Synchronize a manifest or OnixOS `CatalogLock` JSON of BLAKE3-indexed blobs over a single Ed25519-authenticated QUIC session (or TCP fallback) using MPR1/MPD1 FastCDC delta negotiation

- Mutation: `store-state`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store delta verify`

Dry-run cryptographic verification of a FastCDC delta envelope against a base file

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store elf-read-provenance`

Read the `.note.mantle.provenance` section from an ELF64 binary in O(1) constant memory

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store elf-shrinkwrap`

Inspect an ELF64 binary for Shrinkwrap `DT_NEEDED` resolution and optional `storeld` symbol offset indexing

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store elf-stamp-provenance`

Stamp a `.note.mantle.provenance` section into an ELF64 binary in O(1) constant memory

- Mutation: `project-files`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store gc`

Plan garbage collection, or execute one accepted unchanged plan

- Mutation: `store-state`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store graduate-closure`

Discover, immutably relocate in parallel, RUNPATH-verify, optionally TPM2-stamp & BPF-LSM-allowlist, and adopt a complete transitive store closure into `--dest-store`

- Mutation: `store-state`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store info`

Show detailed PathInfo for one or more store paths

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store lazy-hydrate`

Hydrate transitive closure metadata (`.narinfo` + `.ls` only, zero `.nar` downloads) for lazy store mounting

- Mutation: `store-state`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store lazy-mount`

Mount a live read-only FUSE 3 lazy `/nix/store` filesystem (metadata-only hydration, on-demand NAR materialization)

- Mutation: `store-state`
- Network: `optional`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store list`

List all known store paths

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store omnibin-mount`

Mount a read-only `omnibin` FUSE 3 `$PATH` directory exposing all indexed nixpkgs binaries with zero disk usage until executed

- Mutation: `store-state`
- Network: `optional`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store pin`

Pin a logical store path as a retained GC root

- Mutation: `store-state`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store publish-user-store`

Export user-store paths (and their user-store closure) as a flat Nix binary cache directory

- Mutation: `project-files`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store pull`

Pull (import) store paths from one or more binary cache directories, HTTP(S) caches, or S3/R2 buckets

- Mutation: `store-state`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store push`

Push store paths to a local binary cache directory, HTTP(S) cache, or S3/R2 bucket

- Mutation: `store-state`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store relocate`

Immutably relocate an existing `/nix/store/<32>-<name>` (or un-relocated store entry) into a brand-new read-only `<dest-store>/<new-hash>-<name>` entry without mutating the source

- Mutation: `store-state`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store repair-final-nar`

Repair stale signed final-NAR metadata for one exact local path

- Mutation: `store-state`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store roots`

List retained GC roots with provenance

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store sandbox-hash`

Compute the canonical BLAKE3 sandbox-as-input profile digest (`mantle.sandbox-profile.v1`) for this host/process

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store serve-grpc`

Serve a `nix.remote.NixRemote` gRPC store endpoint for `iets --builder grpc://...`

- Mutation: `store-state`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store serve-nix-cache`

Serve a Harmonia-compatible Nix HTTP binary cache directly from Mantle's store

- Mutation: `none`
- Network: `required`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store serve-nix-daemon`

Serve the authentic Nix worker-protocol (`nix-daemon`) Unix-domain socket backed by Mantle

- Mutation: `store-state`
- Network: `optional`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store sign`

Sign PathInfo entries with an ed25519 key

- Mutation: `store-state`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store unpin`

Remove a retained GC root

- Mutation: `store-state`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store usage`

Report bounded retained, reclaimable, shared, and unknown store usage

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store verify`

Verify NAR hash and trusted signatures of stored paths

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store verify-guest-image`

Verify a zero-Nix ChaosControl Mantle guest-image manifest (`chaoscontrol.mantle-guest-image.v1`), live-hash every pinned guest artifact on disk, and verify any referenced Fleet TCB CA dir fail-closed

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle store verify-tcb`

Verify a Mantle CA-store Fleet Security TCB directory (`fleet-tcb-pins.json` + all 4 fat `.npkg` v3 bundles) fail-closed

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle test`

Run a declared libtest target through strict signed build admission

- Mutation: `store-state`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-test-report-v1`

### `mantle test-cached`

Content-addressed, auto-sharded, flake-retrying test runner with deterministic replay bundles

- Mutation: `store-state`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle tree`

Render a colorized closure size tree (self, closure, unique, shared bytes) for a store path

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle try`

Run or enter an instant ephemeral shell with any nixpkgs package or binary (auto-resolves e.g. `rg` -> `ripgrep`)

- Mutation: `store-state`
- Network: `optional`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle verify`

Offline SLSA-4 binary provenance verification + universal ELF64/Mach-O/PE64/Wasm binary inspector

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle watch`

In-memory `inotify` watch DAG commands (`query`) for zero-stat null builds

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle watch query`

Query the in-memory `inotify` watch DAG for a workspace root (zero-stat null build in `fast-daemon`, cold scan fallback in `mantle`)

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle why`

Explain why an output/proof identity exists from semantic graph records

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle workflow`

Discover, validate, run, and project Lattice Nickel workflows

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle workflow check`

Validate and statically lint a Lattice workflow via `lattice import --check` and `lattice lint`

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle workflow list`

Discover Lattice Nickel workflows in `workflows/`, `evals/workflows/`, and `*.workflow.ncl`

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle workflow project-checks`

Project colocated `checks` / `runs` from a Nickel file into a Lattice workflow DAG

- Mutation: `project-files`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle workflow run`

Execute a Lattice workflow via `lattice run`, injecting `MANTLE_BIN` for native Mantle calls

- Mutation: `store-state`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle wrap`

Inspect, build, run, and verify zero-shell BLAKE3-sealed executable wrappers

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle wrap build`

Build a BLAKE3-sealed single-file wrapper executable and materialized config files

- Mutation: `project-files`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle wrap inspect`

Inspect a `mantle.wrapper.v1` spec or sealed wrapper executable

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle wrap run`

Evaluate a `mantle.wrapper.v1` spec and run the wrapped executable directly

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

### `mantle wrap verify`

Verify a sealed wrapper executable's BLAKE3 seal, target binary, and materialized config files

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`

## Compatibility commands

### `mantle develop`

Compatibility alias for `mantle shell` (mirroring `nix develop`)

- Mutation: `none`
- Network: `none`
- Exit classes: `policy-rejection, success, usage`
- JSON schema: `mantle-command-json-v1`
