{
  description = "Mantle — Nickel-authored Rust build system on the Nix store protocol";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    onix-nixpkgs.url = "github:NixOS/nixpkgs/6201e203d09599479a3b3450ed24fa81537ebc4e";
    crane.url = "github:ipetkov/crane";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    flake-utils.url = "github:numtide/flake-utils";
    tigerstyle = {
      url = "git+https://github.com/brittonr/tigerstyle-rs.git?ref=main";
      inputs.nixpkgs.follows = "nixpkgs";
      inputs.crane.follows = "crane";
      inputs.rust-overlay.follows = "rust-overlay";
      inputs.flake-utils.follows = "flake-utils";
    };
    wasi-virt = {
      url = "github:bytecodealliance/wasi-virt/19b174a3244f81ed9b91e067b6901f71665316a8";
      flake = false;
    };
    nickelExportCore = {
      url = "github:OnixResearch/nickel-export/257fafc1c746f1faf156207043a4c826bfb16d49";
      flake = false;
    };
    artifactAuthSource = {
      url = "git+https://github.com/OnixResearch/onix-artifact.git?rev=5f3962d7471d1547e044f57daeda72f56621fd52";
      flake = false;
    };
    secretSpecSource = {
      url = "github:cachix/secretspec/a8794e46ec9664a0e1a3869cc3105d0853937e48";
      flake = false;
    };
    durablePublicationSource = {
      url = "git+https://git.onix.computer/z3tAR4For7qw8ZirkJzoDw1VNDDLM.git?rev=951c27f59003cea9bfdb40ed4d89653d50fada1f";
      flake = false;
    };
    boundedTreeSource = {
      url = "git+https://seed.radicle.garden/zqhtZvsteJhxCJE96dMAZSZ9y1PX.git?rev=250f3b25d0933c2fa106aa82d1cc17a496716f06";
      flake = false;
    };
    transactionalReconciliationSource = {
      url = "git+https://seed.radicle.garden/z4Tky6zvC8w4Y6c4YBzNxVbq5n752.git?rev=606489b5f40298181214bb76bc3457b607f225d9";
      flake = false;
    };
    octet.url = "github:OnixResearch/octet/f43a1d9e81a45b15b830930be9ec5c54bfd6db00";
    cairn = {
      url = "github:OnixResearch/cairn/8f5df65624d1a06c3e483febbb877f8d8a8f425c";
      inputs.durable-file-publication.follows = "durablePublicationSource";
    };
    # Pinned Nickel CLI cohort 1.17.0 (tag 1.17.0). Mantle validates sources
    # and runs CLI checks with this exact evaluator, never a floating nixpkgs
    # nickel.
    nickelCohort.url = "github:tweag/nickel/1320a983e6c3d1e2fb53dd2464b084b4903b1426";
    casitaSource = {
      url = "github:cachix/casita/90404fcb1cfb3d83f2233715448dfefe913f5fd1";
      flake = false;
    };
    advisory-db = {
      url = "github:rustsec/advisory-db";
      flake = false;
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      onix-nixpkgs,
      crane,
      rust-overlay,
      flake-utils,
      tigerstyle,
      wasi-virt,
      nickelExportCore,
      artifactAuthSource,
      durablePublicationSource,
      boundedTreeSource,
      transactionalReconciliationSource,
      octet,
      cairn,
      nickelCohort,
      casitaSource,
      advisory-db,
      ...
    }:
    flake-utils.lib.eachDefaultSystem (
      system:
      let
        # crates.io returns HTTP 403 for the nixpkgs fetchurl User-Agent
        # ("curl/<ver> Nixpkgs/<ver>") on the crates.io API download endpoint.
        # The standard Nix User-Agent is accepted, and curl honors the last
        # -A flag, so append one to every fetchurl call.
        pkgs = import nixpkgs {
          inherit system;
          overlays = [
            (import rust-overlay)            (
              final: prev:
              let
                # crates.io returns HTTP 403 for the nixpkgs fetchurl
                # User-Agent on the crates.io API download endpoint. The
                # static CDN serves the identical bytes (same sha256) and
                # accepts the default agent, so rewrite the URL.
                cratesApi = "https://crates.io/api/v1/crates";
                cratesCdn = "https://static.crates.io/crates";
                rewriteUrl = url: prev.lib.replaceStrings [ cratesApi ] [ cratesCdn ] url;
                rewriteArgs =
                  args:
                  if prev.lib.isString args then
                    args
                  else if prev.lib.isList (args.url or null) then
                    args // { url = map rewriteUrl args.url; }
                  else if (args.url or null) != null then
                    args // { url = rewriteUrl args.url; }
                  else
                    args;
              in
              {
                fetchurl = args: prev.fetchurl (rewriteArgs args);
              }
            )
            (final: prev: {
              # Exact Nickel CLI 1.17.0 cohort; never the floating nixpkgs
              # nickel. All checks and dev shells inherit this override.
              nickel = nickelCohort.packages.${system}.default;
            })
          ];
        };
        onixPkgs = import onix-nixpkgs { inherit system; };
        kernelscriptExperiment =
          if system == "x86_64-linux" then
            import ./nix/kernelscript-experiment.nix {
              inherit onixPkgs;
              coreAdapter = kernelscriptCoreAdapter;
              sourceRoot = src;
            }
          else
            null;
        spacewasmReference =
          if system == "x86_64-linux" then
            import ./nix/spacewasm-reference.nix {
              inherit pkgs;
              packageRoot = ./packages/spacewasm-reference;
              coreCrate = ./crates/crunch-spacewasm-core;
              shellCrate = ./crates/crunch-spacewasm;
            }
          else
            null;

        rustToolchain =
          let
            selected = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
          in
          assert pkgs.lib.assertMsg (
            builtins.compareVersions selected.version "1.94.1" >= 0
          ) "Mantle's Rust toolchain must meet Casita's rust-version 1.94.1";
          selected;
        componentRustVersion = "1.90.0";
        componentRustToolchain = pkgs.rust-bin.stable.${componentRustVersion}.default.override {
          targets = [ "wasm32-wasip2" ];
        };

        # The oracle uses the full toolchain; plan execution gets independently
        # installed compiler/std components, with the overlay's native sysroot
        # and RPATH construction. Never filter a combined toolchain output.
        cargoUnitCompiler =
          let
            cohort = pkgs.rust-bin.nightly."2026-04-08";
            aggregate = pkgs.callPackage (rust-overlay + "/lib/mk-aggregated.nix") { };
          in
          aggregate {
            pname = "mantle-cargo-unit-compiler";
            version = cohort.rustc.version;
            date = "2026-04-08";
            selectedComponents = [ cohort.rustc cohort.rust-std ]
              ++ pkgs.lib.optional (system == "x86_64-linux")
                cohort._components.x86_64-unknown-linux-musl.rust-std;
          };

        # Use the static crates.io CDN instead of the crates.io API download
        # endpoint: the API returns HTTP 403 to curl's default User-Agent,
        # which breaks fetchurl's builder; the CDN does not.
        craneLib =
          ((crane.mkLib pkgs).appendCrateRegistries [
            ((crane.mkLib pkgs).registryFromDownloadUrl {
              dl = "https://static.crates.io/crates";
              indexUrl = "https://github.com/rust-lang/crates.io-index";
            })
          ]).overrideToolchain
            rustToolchain;
        cargoManifest = builtins.fromTOML (builtins.readFile ./Cargo.toml);
        artifactAuthRevision = "5f3962d7471d1547e044f57daeda72f56621fd52";
        artifactAuthRepository = "https://github.com/OnixResearch/onix-artifact.git";
        artifactAuthNarHash = "sha256-Xr7ocFkPN15XYb6NA4bv3I9Q42NvoSYtXWfsrj7I3WY=";
        artifactAuthExpectedPackages = [
          "artifact-auth-core"
          "artifact-auth-ed25519"
        ];
        artifactSourceExpectedMembers = [
          "crates/artifact-auth-core"
          "crates/artifact-auth-ed25519"
          "crates/artifact-binding-core"
          "crates/artifact-transfer-core"
        ];
        artifactAuthCoreManifest = builtins.fromTOML (
          builtins.readFile ./crates/crunch-action-result-core/Cargo.toml
        );
        artifactAuthShellManifest = builtins.fromTOML (builtins.readFile ./crates/crunch-build/Cargo.toml);
        artifactAuthReleaseManifest = builtins.fromTOML (
          builtins.readFile ./crates/crunch-release-core/Cargo.toml
        );
        artifactAuthCargoDependencies = [
          cargoManifest.dependencies.artifact-auth-core
          cargoManifest.dependencies.artifact-auth-ed25519
          artifactAuthCoreManifest.dependencies.artifact-auth-core
          artifactAuthShellManifest.dependencies.artifact-auth-core
          artifactAuthShellManifest.dependencies.artifact-auth-ed25519
          artifactAuthReleaseManifest.dependencies.artifact-auth-core
          artifactAuthReleaseManifest.dependencies.artifact-auth-ed25519
        ];
        artifactAuthLockPackages = builtins.filter (
          package:
          builtins.elem package.name (map builtins.baseNameOf artifactSourceExpectedMembers)
          || pkgs.lib.hasPrefix "git+${artifactAuthRepository}" (package.source or "")
        ) (builtins.fromTOML (builtins.readFile ./Cargo.lock)).package;
        artifactAuthExpectedLockSource = "git+${artifactAuthRepository}?rev=${artifactAuthRevision}#${artifactAuthRevision}";
        artifactAuthWorkspace = builtins.fromTOML (builtins.readFile (artifactAuthSource + "/Cargo.toml"));
        artifactAuthSourceAdmitted =
          assert pkgs.lib.assertMsg (
            builtins.all (
              dependency:
              dependency.git == artifactAuthRepository
              && dependency.rev == artifactAuthRevision
              && !(dependency ? path || dependency ? branch || dependency ? tag)
            ) artifactAuthCargoDependencies
            && artifactAuthSource.rev == artifactAuthRevision
            && artifactAuthSource.narHash == artifactAuthNarHash
            && map (package: package.name) artifactAuthLockPackages == artifactAuthExpectedPackages
            && builtins.all (package: package.source == artifactAuthExpectedLockSource) artifactAuthLockPackages
            &&
              builtins.sort builtins.lessThan artifactAuthWorkspace.workspace.members
              == builtins.sort builtins.lessThan artifactSourceExpectedMembers
            && artifactAuthWorkspace.workspace.package.license == "AGPL-3.0-or-later"
            && builtins.all (
              member:
              let
                manifest = builtins.fromTOML (builtins.readFile (artifactAuthSource + "/${member}/Cargo.toml"));
              in
              manifest.package.name == builtins.baseNameOf member
              && (
                manifest.package.license == "AGPL-3.0-or-later"
                || manifest.package.license == { workspace = true; }
              )
            ) artifactSourceExpectedMembers
          ) "Mantle artifact-auth Cargo/Nix source identity, package set, or license drifted";
          true;
        durablePublicationRevision = "951c27f59003cea9bfdb40ed4d89653d50fada1f";
        durablePublicationRid = "rad:z3tAR4For7qw8ZirkJzoDw1VNDDLM";
        durablePublicationRepositoryIdentity = "rad://z3tAR4For7qw8ZirkJzoDw1VNDDLM";
        durablePublicationRepository = "https://git.onix.computer/z3tAR4For7qw8ZirkJzoDw1VNDDLM.git";
        durablePublicationDependency = cargoManifest.dependencies.durable-file-publication;
        durablePublicationLockPackages = builtins.filter (
          package: package.name == "durable-file-publication"
        ) (builtins.fromTOML (builtins.readFile ./Cargo.lock)).package;
        durablePublicationExpectedLockSource = "git+${durablePublicationRepository}?rev=${durablePublicationRevision}#${durablePublicationRevision}";
        durablePublicationManifest = builtins.fromTOML (
          builtins.readFile (durablePublicationSource + "/Cargo.toml")
        );
        durablePublicationSourceAdmitted =
          assert pkgs.lib.assertMsg (
            durablePublicationDependency.git == durablePublicationRepository
            && durablePublicationDependency.rev == durablePublicationRevision
            && durablePublicationSource.rev == durablePublicationRevision
            && map (package: package.name) durablePublicationLockPackages == [ "durable-file-publication" ]
            && builtins.all (
              package: package.source == durablePublicationExpectedLockSource
            ) durablePublicationLockPackages
            && durablePublicationManifest.package.name == "durable-file-publication"
            && durablePublicationManifest.package.repository == durablePublicationRepositoryIdentity
            && durablePublicationManifest.package.license == "MIT OR Apache-2.0"
            && durablePublicationManifest.package.publish == false
          ) "Mantle durable-file-publication Cargo/Nix source identity, package, RID, or license drifted";
          true;
        boundedTreeRevision = "250f3b25d0933c2fa106aa82d1cc17a496716f06";
        boundedTreeRid = "rad:zqhtZvsteJhxCJE96dMAZSZ9y1PX";
        boundedTreeRepository = "https://seed.radicle.garden/zqhtZvsteJhxCJE96dMAZSZ9y1PX.git";
        boundedTreePackageNames = [
          "bounded-tree-cap"
          "bounded-tree-core"
        ];
        boundedTreeReleaseCoreManifest = builtins.fromTOML (
          builtins.readFile ./crates/crunch-release-core/Cargo.toml
        );
        boundedTreeVerifierManifest = builtins.fromTOML (
          builtins.readFile ./crates/mantle-wasm-consumer-verifier/Cargo.toml
        );
        boundedTreeCargoDependencies = [
          cargoManifest.dependencies.bounded-tree-cap
          cargoManifest.dependencies.bounded-tree-core
          boundedTreeReleaseCoreManifest.dependencies.bounded-tree-core
          boundedTreeVerifierManifest.dependencies.bounded-tree-cap
          boundedTreeVerifierManifest.dependencies.bounded-tree-core
        ];
        boundedTreeLockPackages = builtins.filter (
          package: builtins.elem package.name boundedTreePackageNames
        ) (builtins.fromTOML (builtins.readFile ./Cargo.lock)).package;
        boundedTreeExpectedLockSource = "git+${boundedTreeRepository}?rev=${boundedTreeRevision}#${boundedTreeRevision}";
        boundedTreeWorkspace = builtins.fromTOML (builtins.readFile (boundedTreeSource + "/Cargo.toml"));
        boundedTreeSourceAdmitted =
          assert pkgs.lib.assertMsg (
            builtins.all (
              dependency: dependency.git == boundedTreeRepository && dependency.rev == boundedTreeRevision
            ) boundedTreeCargoDependencies
            && boundedTreeSource.rev == boundedTreeRevision
            &&
              builtins.sort builtins.lessThan (map (package: package.name) boundedTreeLockPackages)
              == builtins.sort builtins.lessThan boundedTreePackageNames
            && builtins.all (package: package.source == boundedTreeExpectedLockSource) boundedTreeLockPackages
            &&
              builtins.sort builtins.lessThan boundedTreeWorkspace.workspace.members == [
                "crates/bounded-tree-cap"
                "crates/bounded-tree-core"
              ]
            && boundedTreeWorkspace.workspace.package.repository == boundedTreeRid
            && boundedTreeWorkspace.workspace.package.license == "AGPL-3.0-or-later"
          ) "Mantle bounded-tree Cargo/Nix source identity, package set, RID, or license drifted";
          true;
        transactionalReconciliationRevision = "606489b5f40298181214bb76bc3457b607f225d9";
        transactionalReconciliationRid = "rad:z4Tky6zvC8w4Y6c4YBzNxVbq5n752";
        transactionalReconciliationRepository = "https://seed.radicle.garden/z4Tky6zvC8w4Y6c4YBzNxVbq5n752.git";
        transactionalReconciliationDependency =
          cargoManifest.dev-dependencies."transactional-reconciliation-core";
        transactionalReconciliationLockPackages = builtins.filter (
          package: package.name == "transactional-reconciliation-core"
        ) (builtins.fromTOML (builtins.readFile ./Cargo.lock)).package;
        transactionalReconciliationExpectedLockSource = "git+${transactionalReconciliationRepository}?rev=${transactionalReconciliationRevision}#${transactionalReconciliationRevision}";
        transactionalReconciliationWorkspace = builtins.fromTOML (
          builtins.readFile (transactionalReconciliationSource + "/Cargo.toml")
        );
        transactionalReconciliationSourceAdmitted =
          assert pkgs.lib.assertMsg (
            transactionalReconciliationDependency.git == transactionalReconciliationRepository
            && transactionalReconciliationDependency.rev == transactionalReconciliationRevision
            && transactionalReconciliationSource.rev == transactionalReconciliationRevision
            &&
              map (package: package.name) transactionalReconciliationLockPackages == [
                "transactional-reconciliation-core"
              ]
            && builtins.all (
              package: package.source == transactionalReconciliationExpectedLockSource
            ) transactionalReconciliationLockPackages
            &&
              transactionalReconciliationWorkspace.workspace.members == [
                "crates/transactional-reconciliation-core"
              ]
            &&
              transactionalReconciliationWorkspace.workspace.package.repository
              == transactionalReconciliationRepository
            && transactionalReconciliationWorkspace.workspace.package.license == "MIT"
          ) "Mantle transactional reconciliation Cargo/Nix source identity, package, RID, or license drifted";
          true;
        nickelExportCoreRevision = "257fafc1c746f1faf156207043a4c826bfb16d49";
        nickelExportCoreSource =
          assert pkgs.lib.assertMsg (
            nickelExportCore.rev == nickelExportCoreRevision
          ) "Mantle nickel-export-core Nix input drifted from ${nickelExportCoreRevision}";
          nickelExportCore;
        firstPartyCargoScope = pkgs.lib.concatStringsSep " " cargoManifest.workspace.metadata.tigerstyle.default_scope;
        casitaRevision = "90404fcb1cfb3d83f2233715448dfefe913f5fd1";
        tursoRevision = "dca55133caa690f90dcdd58d3c4329fb0703659c";
        casitaNarUpstreamSha256 = "bed3012bed878a81b19348a2b927b95ea7e736b6888229d41a6342918a813e09";
        casitaPatchSha256 = "c0def0527dcc56beafa8d3f89c418a071b1d93df418245ebcd6a69aeb580840a";
        tursoPackageNames = [
          "turso"
          "turso_core"
          "turso_ext"
          "turso_macros"
          "turso_parser"
          "turso_sdk_kit"
          "turso_sdk_kit_macros"
          "turso_sync_engine"
          "turso_sync_sdk_kit"
        ];
        cargoLockedPackages = (builtins.fromTOML (builtins.readFile ./Cargo.lock)).package;
        casitaManifest = builtins.fromTOML (builtins.readFile ./crates/crunch-store/Cargo.toml);
        casitaUpstreamManifest = builtins.fromTOML (
          builtins.readFile (casitaSource + "/crates/casita/Cargo.toml")
        );
        casitaLocked = builtins.filter (package: package.name == "casita") cargoLockedPackages;
        casitaRepositoryLocked = builtins.filter (
          package: pkgs.lib.hasPrefix "git+https://github.com/cachix/casita?" (package.source or "")
        ) cargoLockedPackages;
        tursoLocked = builtins.filter (package: builtins.elem package.name tursoPackageNames) cargoLockedPackages;
        tursoRepositoryLocked = builtins.filter (
          package: pkgs.lib.hasPrefix "git+https://github.com/cachix/turso.git?" (package.source or "")
        ) cargoLockedPackages;
        blake3Locked = builtins.filter (package: package.name == "blake3") cargoLockedPackages;
        astralTarLocked = builtins.filter (package: package.name == "astral-tokio-tar") cargoLockedPackages;
        casitaSourceAdmitted =
          assert pkgs.lib.assertMsg (
            casitaManifest.dependencies.casita.git == "https://github.com/cachix/casita"
            && casitaManifest.dependencies.casita.rev == casitaRevision
            && casitaManifest.dependencies.casita.default-features == false
            && casitaManifest.dependencies.casita.features == [ "native" "experimental" ]
            && casitaSource.rev == casitaRevision
            && builtins.length casitaLocked == 1
            && (builtins.head casitaLocked).version == "0.1.0"
            && (builtins.head casitaLocked).source
              == "git+https://github.com/cachix/casita?rev=${casitaRevision}#${casitaRevision}"
            && builtins.length casitaRepositoryLocked == 1
            && builtins.sort builtins.lessThan (map (package: package.name) tursoLocked)
              == tursoPackageNames
            && builtins.length tursoRepositoryLocked == builtins.length tursoLocked
            && builtins.sort builtins.lessThan (map (package: package.name) tursoRepositoryLocked)
              == tursoPackageNames
            && builtins.all (
              package:
              package.version == "0.8.0-pre.7"
              && package.source
                == "git+https://github.com/cachix/turso.git?rev=${tursoRevision}#${tursoRevision}"
            ) tursoLocked
            && builtins.length astralTarLocked == 1
            && (builtins.head astralTarLocked).version == "0.6.4"
            && builtins.length blake3Locked == 1
            && (builtins.head blake3Locked).version == "1.8.5"
            && casitaUpstreamManifest.package.license == "Apache-2.0"
            && casitaUpstreamManifest.package.rust-version == "1.94.1"
            && builtins.hashFile "sha256" (casitaSource + "/crates/casita/src/nar.rs")
              == casitaNarUpstreamSha256
            && builtins.hashFile "sha256" ./patches/casita-blake3-finalize.patch
              == casitaPatchSha256
          ) "Mantle Casita source, lock, Nix pin, license, rust-version, or patch drifted";
          true;
        # Exact-revision upstream compile fix, kept as an auditable tracked patch.
        casitaPatchedSource =
          assert casitaSourceAdmitted;
          pkgs.applyPatches {
            name = "casita-${casitaRevision}-patched";
            src = casitaSource;
            patches = [ ./patches/casita-blake3-finalize.patch ];
          };
        catalogExampleRelativePaths = builtins.filter (path: path != null) (
          map (
            line:
            let
              matched = builtins.match "[[:space:]]*path = \"([^\"]+)\",[[:space:]]*" line;
            in
            if matched == null then null else builtins.head matched
          ) (pkgs.lib.splitString "\n" (builtins.readFile ./examples/catalog.ncl))
        );
        catalogExamplePaths = map (
          relativePath: "${toString ./.}/${relativePath}"
        ) catalogExampleRelativePaths;
        caCertificateBundlePath = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
        sandboxShellPath =
          if pkgs.stdenv.isLinux then "${pkgs.pkgsStatic.busybox}/bin/busybox" else "/bin/sh";

        # Common source filtering. The Rust workspace embeds Nickel stdlib,
        # generated runtime policy, embedded C/templates and Python drivers,
        # lifecycle evidence, and CI workflows with include_str!/include_bytes!. Bootstrap
        # tests read checked Nickel definitions, benchmarks read example workloads,
        # and executable transcript tests read checked Markdown fixtures. Keep
        # these inputs alongside normal Cargo sources for Nix-built checks. The
        # bootstrap blocker inventory gate also needs scripts/ and OpenSpec
        # bootstrap text so flake checks inspect the same repo-controlled sources
        # as the local script.
        # The lock-vendor stdlib test also reads its two-crate Nickel recipe.
        # First-party crate fixtures/testdata and the SpaceWasm report contract
        # are compile-time test inputs; the remote hexagon embeds scoped evidence.
        # r[impl mantle.durable_publication_validation.source_closure]
        contentBoundRequirementFixtureRoot = toString ./fixtures/content-bound-requirements;
        isContentBoundRequirementFixture =
          pathString:
          pathString == contentBoundRequirementFixtureRoot
          || pkgs.lib.hasPrefix "${contentBoundRequirementFixtureRoot}/" pathString;
        sourceFilter =
          path: type:
          let
            rootPath = toString ./.;
            pathString = toString path;
            gitMetadataPath = "${rootPath}/.git";
          in
          pathString != gitMetadataPath
          && !pkgs.lib.hasPrefix "${gitMetadataPath}/" pathString
          && (
            (craneLib.filterCargoSources path type)
            || (
              (
                pkgs.lib.hasPrefix "${rootPath}/src/" pathString
                || pkgs.lib.hasPrefix "${rootPath}/crates/" pathString
              )
              && builtins.any (suffix: pkgs.lib.hasSuffix suffix pathString) [
                ".c"
                ".h"
                ".inc"
                ".rs.in"
                ".py"
              ]
            )
            || (
              pkgs.lib.hasPrefix "${rootPath}/crates/" pathString
              && (
                pkgs.lib.hasInfix "/fixtures/" pathString
                || pkgs.lib.hasInfix "/testdata/" pathString
              )
            )
            || pkgs.lib.hasPrefix "${toString ./vendor/trellis-fenced-attempt}/" pathString
            || pathString == toString ./README.md
            || pathString == toString ./dylint.toml
            || pathString == toString ./flake.nix
            || pkgs.lib.hasPrefix "${toString ./.github/workflows}/" pathString
            || pkgs.lib.hasPrefix "${toString ./lib}/" pathString
            || pkgs.lib.hasPrefix "${toString ./bootstrap}/" pathString
            || pkgs.lib.hasPrefix "${toString ./builders}/" pathString
            || pkgs.lib.hasPrefix "${toString ./mantlepkgs}/" pathString
            || pkgs.lib.hasPrefix "${toString ./cairn-policy/evidence}/" pathString
            || pkgs.lib.hasPrefix "${toString ./cairn/archive}/" pathString
            || pathString == toString ./.cairn
            || pathString == toString ./.cairn/changes
            || pathString == toString ./.cairn/changes/separate-remote-build-hexagon
            || pathString == toString ./.cairn/changes/separate-remote-build-hexagon/evidence
            || pkgs.lib.hasPrefix "${toString ./.cairn/changes/separate-remote-build-hexagon/evidence}/" pathString
            || pathString == toString ./.cairn/archive
            || pathString == toString ./.cairn/archive/2026-07-14-prove-hardware-simulation-build-flow
            || pathString == toString ./.cairn/archive/2026-07-14-prove-hardware-simulation-build-flow/evidence
            || pkgs.lib.hasPrefix "${toString ./.cairn/archive/2026-07-14-prove-hardware-simulation-build-flow/evidence}/" pathString
            || pathString == toString ./.cairn/archive/2026-10-04-add-store-backend-selection
            || pathString == toString ./.cairn/archive/2026-10-04-add-store-backend-selection/evidence
            || pkgs.lib.hasPrefix "${toString ./.cairn/archive/2026-10-04-add-store-backend-selection/evidence}/" pathString
            || pathString == toString ./config
            || pkgs.lib.hasPrefix "${toString ./config}/" pathString
            || pkgs.lib.hasPrefix "${toString ./contracts}/" pathString
            || pkgs.lib.hasPrefix "${toString ./fixtures/mantle-build-contract}/" pathString
            || pkgs.lib.hasPrefix "${toString ./fixtures/lock-vendor-two-crate}/" pathString
            || pkgs.lib.hasPrefix "${toString ./fixtures/wasm-component-effects}/" pathString
            || builtins.elem pathString catalogExamplePaths
            || pathString == toString ./examples/catalog.ncl
            || pathString == toString ./examples/README.md
            || pathString == toString ./examples/project/README.md
            || pkgs.lib.hasPrefix "${toString ./examples/projects}/" pathString
            || pkgs.lib.hasPrefix "${toString ./examples/transcripts}/" pathString
            || pkgs.lib.hasPrefix "${toString ./schemas/machine-contracts}/" pathString
            || pkgs.lib.hasPrefix "${toString ./tests/fixtures}/" pathString
            || pkgs.lib.hasPrefix "${toString ./fixtures/composition-roots}/" pathString
            || pkgs.lib.hasPrefix "${toString ./fixtures/evaluation-budget}/" pathString
            || pkgs.lib.hasPrefix "${toString ./fixtures/nario-v2}/" pathString
            || isContentBoundRequirementFixture pathString
            || pkgs.lib.hasPrefix "${toString ./packages/kernelscript-experiment}/" pathString
            || pathString == toString ./nix/kernelscript-experiment.nix
            || pathString == toString ./packages/spacewasm-reference/stable-report-contract.json
            || pkgs.lib.hasPrefix "${toString ./docs}/" pathString
            || pkgs.lib.hasPrefix "${toString ./scripts}/" pathString
            || pkgs.lib.hasPrefix "${toString ./openspec}/" pathString
            || pkgs.lib.hasSuffix ".proto" pathString
          );
        src = pkgs.lib.cleanSourceWith {
          src = ./.;
          filter = sourceFilter;
        };
        srcWithoutContentBoundRequirements = pkgs.lib.cleanSourceWith {
          src = ./.;
          filter = path: type: sourceFilter path type && !isContentBoundRequirementFixture (toString path);
        };

        cargoVendorDir = assert casitaSourceAdmitted; craneLib.vendorCargoDeps {
          inherit src;
          cargoLock = ./Cargo.lock;
          overrideVendorGitCheckout =
            packages: checkout:
            if
              artifactAuthSourceAdmitted
              && builtins.any (package: builtins.elem package.name artifactAuthExpectedPackages) packages
            then
              checkout.overrideAttrs (_old: {
                src = artifactAuthSource;
              })
            else if
              durablePublicationSourceAdmitted
              && builtins.any (package: package.name == "durable-file-publication") packages
            then
              checkout.overrideAttrs (_old: {
                src = durablePublicationSource;
              })
            else if
              boundedTreeSourceAdmitted
              && builtins.any (package: builtins.elem package.name boundedTreePackageNames) packages
            then
              checkout.overrideAttrs (_old: {
                src = boundedTreeSource;
              })
            else if
              transactionalReconciliationSourceAdmitted
              && builtins.any (package: package.name == "transactional-reconciliation-core") packages
            then
              checkout.overrideAttrs (_old: {
                src = transactionalReconciliationSource;
              })
            else if
              casitaSourceAdmitted
              && builtins.any (package: package.name == "casita") packages
            then
              checkout.overrideAttrs (_old: {
                src = casitaPatchedSource;
              })
            else
              checkout;
        };


        # Common build inputs
        nativeBuildInputs =
          with pkgs;
          [
            pkg-config
            clang
            mold
            lld
            git
            cmake
            protobuf
            bash
            # Regression tests execute the emitted PerlAsm source wrapper.
            perl
          ]
          ++ pkgs.lib.optionals pkgs.stdenv.isLinux [
            pkgs.bubblewrap
            pkgs.fuse3.bin
            pkgs.pkgsCross.musl64.stdenv.cc
          ];

        buildInputs =
          with pkgs;
          [
            openssl
          ]
          ++ pkgs.lib.optionals pkgs.stdenv.isDarwin [
            pkgs.darwin.apple_sdk.frameworks.Security
            pkgs.darwin.apple_sdk.frameworks.SystemConfiguration
          ];

        astGrepVersion = "0.42.1";
        astGrepUpstream = pkgs.ast-grep;
        astGrepToolchain =
          assert pkgs.lib.assertMsg (
            astGrepUpstream.version == astGrepVersion
          ) "Mantle ast-grep pin drifted: expected ${astGrepVersion}, got ${astGrepUpstream.version}";
          pkgs.runCommand "mantle-ast-grep-toolchain-${astGrepVersion}"
            {
              passthru = {
                version = astGrepVersion;
                upstream = astGrepUpstream;
              };
              meta = astGrepUpstream.meta // {
                mainProgram = "ast-grep";
              };
            }
            ''
              set -eu
              mkdir -p "$out/bin" "$out/share/mantle"
              cp "${astGrepUpstream}/bin/ast-grep" "$out/bin/ast-grep"
              chmod u=rwx,go=rx "$out/bin/ast-grep"
              ln -s ast-grep "$out/bin/sg"

              binaryDigest="$(${pkgs.b3sum}/bin/b3sum --no-names "$out/bin/ast-grep")"
              ${pkgs.jq}/bin/jq --null-input --sort-keys \
                --arg schema "mantle-ast-grep-toolchain-identity-v1" \
                --arg package "ast-grep" \
                --arg version "${astGrepVersion}" \
                --arg binary "bin/ast-grep" \
                --arg digestAlgorithm "blake3" \
                --arg binaryDigestBlake3 "$binaryDigest" \
                --arg upstreamStorePath "${astGrepUpstream}" \
                '{
                  schema: $schema,
                  package: $package,
                  version: $version,
                  binary: $binary,
                  digest_algorithm: $digestAlgorithm,
                  binary_digest_blake3: $binaryDigestBlake3,
                  upstream_store_path: $upstreamStorePath
                }' > "$out/share/mantle/ast-grep-toolchain.json"
            '';

        wasiVirtVersion = "0.2.0";
        octetSourceRevision = "f43a1d9e81a45b15b830930be9ec5c54bfd6db00";
        octetSourceRepository = "https://github.com/OnixResearch/octet";
        octetPackageName = "cargo-octet";
        octetPackageVersion = "0.1.1-rc.1";
        octetProfileId = "portable-component-baseline";
        octetProfileIds = [
          octetProfileId
          "molten-component-baseline"
          "molten-component-effects-v1"
          "wrpc-reference"
          "wrpc-telemetry-reference"
        ];
        octetPackage = octet.packages.${system}.cargo-octet;
        octetProfileConfig = "${octet}/standards/wasm-artifact/generated/profiles.json";
        wasiVirt = pkgs.rustPlatform.buildRustPackage {
          pname = "wasi-virt";
          version = wasiVirtVersion;
          src = wasi-virt;
          cargoLock.lockFile = "${wasi-virt}/Cargo.lock";
          cargoBuildFlags = [
            "--package"
            "wasi-virt"
            "--no-default-features"
          ];
          doCheck = false;
          meta.mainProgram = "wasi-virt";
        };

        wasmComponentToolchain =
          pkgs.runCommand "mantle-wasm-component-toolchain-v1"
            {
              nativeBuildInputs = [
                pkgs.b3sum
                pkgs.coreutils
                pkgs.jq
              ];
            }
            ''
              set -eu
              mkdir -p "$out/bin" "$out/share/mantle"

              install_tool() {
                source_path="$1"
                tool_name="$2"
                test -x "$source_path"
                cp --dereference "$source_path" "$out/bin/$tool_name"
                chmod u=rwx,go=rx "$out/bin/$tool_name"
              }

              wrap_rust_tool() {
                source_path="$1"
                tool_name="$2"
                test -x "$source_path"
                printf '%s\n' '#!${pkgs.bash}/bin/bash' "exec \"$source_path\" \"\$@\"" > "$out/bin/$tool_name"
                chmod u=rwx,go=rx "$out/bin/$tool_name"
              }

              wrap_rust_tool "${componentRustToolchain}/bin/cargo" cargo
              wrap_rust_tool "${componentRustToolchain}/bin/rustc" rustc
              install_tool "${componentRustToolchain}/lib/rustlib/${pkgs.stdenv.hostPlatform.rust.rustcTarget}/bin/wasm-component-ld" wasm-component-ld
              install_tool "${pkgs.wkg}/bin/wkg" wkg
              install_tool "${pkgs.wit-bindgen}/bin/wit-bindgen" wit-bindgen
              install_tool "${pkgs.wasm-tools}/bin/wasm-tools" wasm-tools
              install_tool "${pkgs.wac-cli}/bin/wac" wac
              install_tool "${wasiVirt}/bin/wasi-virt" wasi-virt
              install_tool "${pkgs.wizer}/bin/wizer" wizer
              install_tool "${pkgs.wasmtime}/bin/wasmtime" wasmtime
              install_tool "${pkgs.bubblewrap}/bin/bwrap" bwrap
                wrap_rust_tool "${octetPackage}/bin/cargo-octet" cargo-octet
                mkdir -p "$out/share/mantle/octet"
                cp "${octetProfileConfig}" "$out/share/mantle/octet/wasm-artifact-profiles.json"
                chmod u=rw,go=r "$out/share/mantle/octet/wasm-artifact-profiles.json"

              tool_record() {
                tool_name="$1"
                expected_version="$2"
                binary="$out/bin/$tool_name"
                version_output="$($binary --version 2>&1 | ${pkgs.coreutils}/bin/head -n 1)"
                binary_digest="$(${pkgs.b3sum}/bin/b3sum --no-names "$binary")"
                ${pkgs.jq}/bin/jq --null-input --sort-keys \
                  --arg name "$tool_name" \
                  --arg version "$expected_version" \
                  --arg versionOutput "$version_output" \
                  --arg path "bin/$tool_name" \
                  --arg binaryDigestBlake3 "$binary_digest" \
                  '{
                    name: $name,
                    version: $version,
                    version_output: $versionOutput,
                    path: $path,
                    binary_digest_blake3: $binaryDigestBlake3
                  }'
              }

              tool_record cargo "${componentRustVersion}" > "$TMPDIR/cargo.json"
              tool_record rustc "${componentRustVersion}" > "$TMPDIR/rustc.json"
              tool_record wasm-component-ld "0.5.15" > "$TMPDIR/wasm-component-ld.json"
              tool_record wkg "${pkgs.wkg.version}" > "$TMPDIR/wkg.json"
              tool_record wit-bindgen "${pkgs.wit-bindgen.version}" > "$TMPDIR/wit-bindgen.json"
              tool_record wasm-tools "${pkgs.wasm-tools.version}" > "$TMPDIR/wasm-tools.json"
              tool_record wac "${pkgs.wac-cli.version}" > "$TMPDIR/wac.json"
              tool_record wasi-virt "${wasiVirtVersion}" > "$TMPDIR/wasi-virt.json"
              tool_record wizer "${pkgs.wizer.version}" > "$TMPDIR/wizer.json"
              tool_record wasmtime "${pkgs.wasmtime.version}" > "$TMPDIR/wasmtime.json"
              tool_record bwrap "${pkgs.bubblewrap.version}" > "$TMPDIR/bwrap.json"
                tool_record cargo-octet "${octetPackageVersion}" > "$TMPDIR/cargo-octet.json"

                octet_config="$out/share/mantle/octet/wasm-artifact-profiles.json"
                octet_config_digest="$(${pkgs.b3sum}/bin/b3sum --no-names "$octet_config")"
                octet_profiles="$TMPDIR/octet-profiles.jsonl"
                : > "$octet_profiles"
                for profile_id in ${pkgs.lib.escapeShellArgs octetProfileIds}; do
                  case "$profile_id" in
                    portable-component-baseline|molten-component-baseline)
                      seed="${octet}/standards/wasm-artifact/fixtures/positive/component.wat"
                      "$out/bin/wasm-tools" parse "$seed" -o "$TMPDIR/octet-positive-component.wasm" ;;
                    molten-component-effects-v1)
                      seed="${octet}/standards/wasm-artifact/fixtures/positive/component-effects.wat"
                      "$out/bin/wasm-tools" parse "$seed" -o "$TMPDIR/octet-positive-component.wasm" ;;
                    wrpc-reference)
                      seed="${octet}/standards/wasm-artifact/fixtures/positive/wrpc-hello-component.wasm"
                      cp "$seed" "$TMPDIR/octet-positive-component.wasm" ;;
                    wrpc-telemetry-reference)
                      seed="${octet}/standards/wasm-artifact/fixtures/positive/wrpc-telemetry-emitter-component.wasm"
                      cp "$seed" "$TMPDIR/octet-positive-component.wasm" ;;
                    *) echo "unknown Octet component profile: $profile_id" >&2; exit 1 ;;
                  esac
                  artifact_dir="$TMPDIR/octet-$profile_id-evidence"
                  "$out/bin/cargo-octet" evidence collect \
                    --rail wasm-artifact \
                    --input "$TMPDIR/octet-positive-component.wasm" \
                    --config "$octet_config" \
                    --profile "$profile_id" \
                    --artifact-dir "$artifact_dir" \
                    --output-format json > "$TMPDIR/octet-$profile_id-run.json"
                  "$out/bin/cargo-octet" artifact verify \
                    --artifact-dir "$artifact_dir" \
                    --output-format json > "$TMPDIR/octet-$profile_id-verify.json"
                  ${pkgs.jq}/bin/jq --exit-status '.status == "valid" and (.diagnostics | length) == 0' \
                    "$TMPDIR/octet-$profile_id-verify.json" > /dev/null
                  octet_profile_identity="$(${pkgs.jq}/bin/jq --raw-output '.wasm_artifact.profile_identity | sub("^b3:"; "")' "$artifact_dir/evidence-rail-receipt.json")"
                  octet_cohort_identity="$(${pkgs.jq}/bin/jq --raw-output '.wasm_artifact.cohort_identity | sub("^b3:"; "")' "$artifact_dir/evidence-rail-receipt.json")"
                  octet_registry_identity="$(${pkgs.jq}/bin/jq --raw-output '.wasm_artifact.registry_identity | sub("^b3:"; "")' "$artifact_dir/evidence-rail-receipt.json")"
                  test "$octet_registry_identity" = "$octet_config_digest"
                  test "$octet_cohort_identity" = "c50e2d7f0e8c49de4a1d44afae196bdf96bb14e67e7de0a153de146a6207449a"
                  ${pkgs.jq}/bin/jq --null-input --compact-output --sort-keys \
                    --arg profileId "$profile_id" \
                    --arg profileIdentity "$octet_profile_identity" \
                    '{profile_id: $profileId, profile_identity_blake3: $profileIdentity}' >> "$octet_profiles"
                done
                octet_profile_identity="$(${pkgs.jq}/bin/jq --raw-output --slurp \
                  --arg profileId "${octetProfileId}" \
                  '.[] | select(.profile_id == $profileId) | .profile_identity_blake3' "$octet_profiles")"
                ${pkgs.jq}/bin/jq --null-input --compact-output --sort-keys \
                  --arg sourceRepository "${octetSourceRepository}" \
                  --arg sourceRevision "${octetSourceRevision}" \
                  --arg packageName "${octetPackageName}" \
                  --arg packageVersion "${octetPackageVersion}" \
                  --arg configPath "share/mantle/octet/wasm-artifact-profiles.json" \
                  --arg configDigest "$octet_config_digest" \
                  --arg profileId "${octetProfileId}" \
                  --arg profileIdentity "$octet_profile_identity" \
                  --arg cohortIdentity "$octet_cohort_identity" \
                  --slurpfile profiles "$octet_profiles" \
                  '{
                    source_repository: $sourceRepository,
                    source_revision: $sourceRevision,
                    package_name: $packageName,
                    package_version: $packageVersion,
                    config_path: $configPath,
                    config_digest_blake3: $configDigest,
                    profile_id: $profileId,
                    profile_identity_blake3: $profileIdentity,
                    profiles: $profiles,
                    wasm_tools_cohort_identity_blake3: $cohortIdentity
                  }' > "$TMPDIR/octet.json"

              ${pkgs.jq}/bin/jq --null-input --compact-output --sort-keys \
                --arg schema "mantle-wasm-component-toolchain-v1" \
                --arg target "wasm32-wasip2" \
                --slurpfile cargo "$TMPDIR/cargo.json" \
                --slurpfile rustc "$TMPDIR/rustc.json" \
                --slurpfile componentLd "$TMPDIR/wasm-component-ld.json" \
                --slurpfile wkg "$TMPDIR/wkg.json" \
                --slurpfile witBindgen "$TMPDIR/wit-bindgen.json" \
                --slurpfile wasmTools "$TMPDIR/wasm-tools.json" \
                --slurpfile wac "$TMPDIR/wac.json" \
                --slurpfile wasiVirt "$TMPDIR/wasi-virt.json" \
                --slurpfile wizer "$TMPDIR/wizer.json" \
                --slurpfile wasmtime "$TMPDIR/wasmtime.json" \
                --slurpfile bwrap "$TMPDIR/bwrap.json" \
                  --slurpfile cargoOctet "$TMPDIR/cargo-octet.json" \
                  --slurpfile octet "$TMPDIR/octet.json" \
                '{
                  schema: $schema,
                  rust_target: $target,
                    octet: $octet[0],
                  tools: [
                    $cargo[0],
                    $rustc[0],
                    $componentLd[0],
                    $wkg[0],
                    $witBindgen[0],
                    $wasmTools[0],
                    $wac[0],
                    $wasiVirt[0],
                    $wizer[0],
                    $wasmtime[0],
                      $bwrap[0],
                      $cargoOctet[0]
                  ]
                }' > "$TMPDIR/cohort-input.json"
              cohort_digest="$(${pkgs.b3sum}/bin/b3sum --no-names "$TMPDIR/cohort-input.json")"
              ${pkgs.jq}/bin/jq --sort-keys --arg cohortDigest "$cohort_digest" \
                '. + {cohort_identity_blake3: $cohortDigest}' \
                "$TMPDIR/cohort-input.json" > "$out/share/mantle/wasm-component-toolchain.json"
            '';

        wasmComponentToolchainIdentity =
          pkgs.runCommand "mantle-wasm-component-toolchain-identity"
            {
              nativeBuildInputs = [
                pkgs.b3sum
                pkgs.jq
              ];
            }
            ''
              set -eu
              manifest="${wasmComponentToolchain}/share/mantle/wasm-component-toolchain.json"
              ${pkgs.jq}/bin/jq --exit-status \
                '.schema == "mantle-wasm-component-toolchain-v1"
                  and .rust_target == "wasm32-wasip2"
                    and (.tools | length) == 12
                    and ([.tools[].name] | unique | length) == 12
                  and ([.tools[].binary_digest_blake3 | test("^[0-9a-f]{64}$")] | all)
                    and (.octet.source_repository == "${octetSourceRepository}")
                    and (.octet.source_revision == "${octetSourceRevision}")
                    and (.octet.package_name == "${octetPackageName}")
                    and (.octet.package_version == "${octetPackageVersion}")
                    and (.octet.profile_id == "${octetProfileId}")
                    and (.octet.config_digest_blake3 | test("^[0-9a-f]{64}$"))
                    and (.octet.profile_identity_blake3 | test("^[0-9a-f]{64}$"))
                    and (.octet.profiles | type == "array")
                    and ([.octet.profiles[].profile_id] | sort == (${builtins.toJSON octetProfileIds} | sort))
                    and ([.octet.profiles[].profile_identity_blake3 | test("^[0-9a-f]{64}$")] | all)
                    and ([.octet.profiles[] | select(.profile_id == "${octetProfileId}") | .profile_identity_blake3] == [.octet.profile_identity_blake3])
                    and (.octet.wasm_tools_cohort_identity_blake3 == "c50e2d7f0e8c49de4a1d44afae196bdf96bb14e67e7de0a153de146a6207449a")
                  and (.cohort_identity_blake3 | test("^[0-9a-f]{64}$"))' \
                "$manifest" > /dev/null

              ${pkgs.jq}/bin/jq -cS 'del(.cohort_identity_blake3)' "$manifest" > "$TMPDIR/cohort-input.json"
              actual_cohort_digest="$(${pkgs.b3sum}/bin/b3sum --no-names "$TMPDIR/cohort-input.json")"
              expected_cohort_digest="$(${pkgs.jq}/bin/jq --raw-output '.cohort_identity_blake3' "$manifest")"
              test "$actual_cohort_digest" = "$expected_cohort_digest"

                for tool in cargo rustc wasm-component-ld wkg wit-bindgen wasm-tools wac wasi-virt wizer wasmtime bwrap cargo-octet; do
                binary="${wasmComponentToolchain}/bin/$tool"
                test -x "$binary"
                actual_binary_digest="$(${pkgs.b3sum}/bin/b3sum --no-names "$binary")"
                expected_binary_digest="$(${pkgs.jq}/bin/jq --raw-output --arg tool "$tool" '.tools[] | select(.name == $tool) | .binary_digest_blake3' "$manifest")"
                test "$actual_binary_digest" = "$expected_binary_digest"
                "$binary" --version > /dev/null 2>&1
              done
                octet_config="${wasmComponentToolchain}/share/mantle/octet/wasm-artifact-profiles.json"
                actual_octet_config_digest="$(${pkgs.b3sum}/bin/b3sum --no-names "$octet_config")"
                expected_octet_config_digest="$(${pkgs.jq}/bin/jq --raw-output '.octet.config_digest_blake3' "$manifest")"
                test "$actual_octet_config_digest" = "$expected_octet_config_digest"

              mkdir -p "$out"
              cp "$manifest" "$out/wasm-component-toolchain.json"
            '';

        wasmComponentToolchainCompatibility =
          pkgs.runCommand "mantle-wasm-component-toolchain-compatibility"
            {
              nativeBuildInputs = [
                wasmComponentToolchain
                pkgs.b3sum
                pkgs.jq
              ];
            }
            ''
              set -eu
              work="$TMPDIR/component-cohort"
              mkdir -p "$work/src" "$work/home" "$work/cargo-home" "$work/target"
              cat > "$work/Cargo.toml" <<'EOF'
              [package]
              name = "mantle-cohort-smoke"
              version = "0.1.0"
              edition = "2024"
              EOF
              cat > "$work/Cargo.lock" <<'EOF'
              # This file is automatically @generated by Cargo.
              version = 4

              [[package]]
              name = "mantle-cohort-smoke"
              version = "0.1.0"
              EOF
              cat > "$work/src/main.rs" <<'EOF'
              fn main() {
                  println!("mantle-component-cohort-ok");
              }
              EOF

              export HOME="$work/home"
              export CARGO_HOME="$work/cargo-home"
              export CARGO_TARGET_DIR="$work/target"
              export CARGO_NET_OFFLINE=true
              export RUSTC="${wasmComponentToolchain}/bin/rustc"
              export PATH="${wasmComponentToolchain}/bin:${pkgs.coreutils}/bin:${pkgs.gnugrep}/bin"
              cd "$work"
              cargo build --locked --offline --release --target wasm32-wasip2
              component="$work/target/wasm32-wasip2/release/mantle-cohort-smoke.wasm"
              wasm-tools validate "$component"
              wasm-tools component wit "$component" > "$work/component.wit"
              grep -F '@0.2.3' "$work/component.wit" > /dev/null
              wasi-virt --wasi-version 0.2.3 --allow-stdio=true --out "$work/virtualized.wasm" "$component"
              wasm-tools validate "$work/virtualized.wasm"
              test "$(wasmtime run "$work/virtualized.wasm")" = "mantle-component-cohort-ok"

                printf '\x00asm\x0d\x00\x01\x00' > "$work/octet-smoke.component.wasm"
                octet_input_digest="$(${pkgs.b3sum}/bin/b3sum --no-names "$work/octet-smoke.component.wasm")"
                octet_config="${wasmComponentToolchain}/share/mantle/octet/wasm-artifact-profiles.json"
                if ! cargo-octet evidence collect \
                  --rail wasm-artifact \
                  --input "$work/octet-smoke.component.wasm" \
                  --config "$octet_config" \
                  --profile portable-component-baseline \
                  --parent-artifact "mantle:$octet_input_digest" \
                  --artifact-dir "$work/octet-evidence" \
                  --output-format json > "$work/octet-collect.json"; then
                  cat "$work/octet-collect.json"
                  exit 1
                fi
                if ! cargo-octet artifact verify \
                  --artifact-dir "$work/octet-evidence" \
                  --output-format json > "$work/octet-verify.json"; then
                  cat "$work/octet-verify.json"
                  exit 1
                fi
                ${pkgs.jq}/bin/jq --exit-status \
                  --arg input "b3:$octet_input_digest" \
                  '.status == "passed"
                    and .profile == "portable-component-baseline"
                    and .wasm_artifact.exact_artifact_identity == $input
                    and .wasm_artifact.verification_role == "recorded_only"' \
                  "$work/octet-evidence/evidence-rail-receipt.json" > /dev/null
                ${pkgs.jq}/bin/jq --exit-status '.status == "valid" and (.diagnostics | length) == 0' \
                  "$work/octet-verify.json" > /dev/null

                mkdir -p "$out/octet-evidence"
              cp "$work/component.wit" "$out/component.wit"
              cp "$work/virtualized.wasm" "$out/virtualized.wasm"
                cp "$work/octet-verify.json" "$out/octet-verification.json"
                cp "$work/octet-evidence/"* "$out/octet-evidence/"
            '';

        astGrepPackageIdentity = pkgs.runCommand "mantle-ast-grep-package-identity-smoke" { } ''
          set -eu
          identity="${astGrepToolchain}/share/mantle/ast-grep-toolchain.json"
          binary="${astGrepToolchain}/bin/ast-grep"
          actualDigest="$(${pkgs.b3sum}/bin/b3sum --no-names "$binary")"
          versionOutput="$("$binary" --version)"
          aliasVersionOutput="$("${astGrepToolchain}/bin/sg" --version)"
          test "$aliasVersionOutput" = "$versionOutput"

          ${pkgs.jq}/bin/jq --exit-status \
            --arg schema "mantle-ast-grep-toolchain-identity-v1" \
            --arg package "ast-grep" \
            --arg version "${astGrepVersion}" \
            --arg binaryPath "bin/ast-grep" \
            --arg actualDigest "$actualDigest" \
            --arg upstreamStorePath "${astGrepUpstream}" \
            '.schema == $schema
              and .package == $package
              and .version == $version
              and .binary == $binaryPath
              and .digest_algorithm == "blake3"
              and .binary_digest_blake3 == $actualDigest
              and .upstream_store_path == $upstreamStorePath' \
            "$identity" > /dev/null
          printf '%s\n' "$versionOutput" | ${pkgs.gnugrep}/bin/grep --fixed-strings -- "${astGrepVersion}" > /dev/null

          mkdir -p "$out"
          cp "$identity" "$out/identity.json"
          printf '%s\n' "$versionOutput" > "$out/version.txt"
          printf '%s\n' "$actualDigest" > "$out/binary.blake3"
        '';

        # Shared environment for every check that runs the `mantle` integration
        # rails through Cargo. Both the release-profile package check and the
        # debug-profile pool seam check read this one definition so the
        # debug-only rails cannot drift out of the check environment.
        crunchCheckEnv = {
          SNIX_BUILD_SANDBOX_SHELL = sandboxShellPath;
          GIT = "${pkgs.git}/bin/git";
          SSL_CERT_FILE = caCertificateBundlePath;
          NIX_SSL_CERT_FILE = caCertificateBundlePath;
          MANTLE_TEST_REAL_BWRAP = "${pkgs.bubblewrap}/bin/bwrap";
          MANTLE_TEST_SCRIPT_SHELL = "${pkgs.bash}/bin/bash";
          MANTLE_WASM_COMPONENT_TOOLCHAIN = "${wasmComponentToolchain}";
          CRUNCH_NO_FUSE = "1";
          SLEEPINESS = "0";
          MANTLE_TEST_OFFLINE = "1";
        };
        crunchCheckInputs = [
          pkgs.git
          pkgs.openssh
        ];

        # Build just the cargo dependencies for caching
        cargoArtifacts = craneLib.buildDepsOnly {
          inherit src nativeBuildInputs buildInputs;
          inherit cargoVendorDir;
        };

        # The release artifacts above are useless to a dev-profile (`--profile
        # dev`) build: the pool tamper and attempt-reassignment seams in
        # src/remote_build/pool_goal_executor.rs are compiled only under
        # `debug_assertions`, and the canonical release check reports their
        # tests as ignored. Cache the matching dependency closure separately.
        cargoArtifactsDebug = craneLib.buildDepsOnly {
          inherit src nativeBuildInputs buildInputs;
          inherit cargoVendorDir;
          CARGO_PROFILE = "dev";
        };

        # Compile the adapter offline against the pinned, patched Crane closure,
        # using the same dependency artifacts and profile as the package build.
        casitaCrunchStoreCheck = craneLib.mkCargoDerivation {
          pname = "mantle-casita-crunch-store-check";
          version = "0.1.0";
          inherit src cargoVendorDir cargoArtifacts nativeBuildInputs buildInputs;
          buildPhaseCargoCommand = "cargoWithProfile check --locked --offline -p crunch-store --lib";
          doCheck = false;
          doInstallCargoArtifacts = false;
          SNIX_BUILD_SANDBOX_SHELL = sandboxShellPath;
        };
        # Build the actual package
        crunch = craneLib.buildPackage (
          {
            inherit
              src
              cargoArtifacts
              cargoVendorDir
              nativeBuildInputs
              buildInputs
              ;
            # Match the serialized libtest policy in quality-gate-common.sh.
            # Each test still exercises its own internal concurrency.
            cargoTestExtraArgs = "-- --test-threads 1";
            nativeCheckInputs = crunchCheckInputs;
          }
          // crunchCheckEnv
        );

        # Default dev, release, and distributed builds exclude the remote pool
        # fault-injection seams (they require the opt-in `remote-pool-test-seams`
        # Cargo feature), so `production_pool_failures_release_attempt_capacity`
        # and `production_pool_rejects_a_stale_completion_after_reassignment` are
        # ignored in default checks. Run that integration target explicitly with
        # `--features remote-pool-test-seams` so both cases execute end to end.
        remotePoolSeamsDebug = craneLib.cargoTest (
          {
            pname = "mantle-remote-pool-seams-debug";
            inherit src cargoVendorDir nativeBuildInputs buildInputs;
            cargoArtifacts = cargoArtifactsDebug;
            CARGO_PROFILE = "dev";
            cargoTestExtraArgs = "--features remote-pool-test-seams --test remote_transfer_production -- --test-threads 1";
            doInstallCargoArtifacts = false;
            nativeCheckInputs = crunchCheckInputs;
          }
          // crunchCheckEnv
        );

        wrpcAuthor = craneLib.buildPackage {
          pname = "mantle-wrpc-author";
          inherit src cargoArtifacts cargoVendorDir nativeBuildInputs buildInputs;
          cargoExtraArgs = "--package crunch-wasm-component --bin mantle-wrpc-author";
          doCheck = false;
          SNIX_BUILD_SANDBOX_SHELL = sandboxShellPath;
        };
        wrpcReference = import ./nix/wrpc-reference.nix {
          inherit pkgs;
          toolchain = wasmComponentToolchain;
          mantle = crunch.overrideAttrs (_: { doCheck = false; });
          author = wrpcAuthor;
          packageRoot = ./packages/wrpc-reference;
        };
        wrpcTelemetryReference = import ./nix/wrpc-telemetry-reference.nix {
          inherit pkgs;
          producer = {
            toolchain = wasmComponentToolchain;
            mantle = crunch.overrideAttrs (_: { doCheck = false; });
            author = wrpcAuthor;
            sharedRoot = ./packages/wrpc-reference;
            wrpcTools = wrpcReference.wrpcTools;
          };
          packageRoot = ./packages/wrpc-telemetry-reference;
        };

        # Ship both the typed APK graph renderer and its Android-only signed
        # local input admission entry point from the same pinned Cargo closure.
        androidApkAdapter = craneLib.buildPackage {
          inherit
            src
            cargoArtifacts
            cargoVendorDir
            nativeBuildInputs
            buildInputs
            ;
          SNIX_BUILD_SANDBOX_SHELL = sandboxShellPath;
          cargoExtraArgs = "--locked -p crunch-android --bins";
          doCheck = false;
        };

        rustcWrapper = craneLib.buildPackage {
          pname = "mantle-rustc-wrapper";
          inherit
            src
            cargoArtifacts
            cargoVendorDir
            nativeBuildInputs
            buildInputs
            ;
          cargoExtraArgs = "--locked -p crunch-rustc-wrapper --bins";
          doCheck = false;
        };

        mantleP2pHook = craneLib.buildPackage {
          pname = "mantle-p2p-hook";
          inherit
            src
            cargoArtifacts
            cargoVendorDir
            nativeBuildInputs
            buildInputs
            ;
          cargoExtraArgs = "--locked -p crunch-nix-gateway --bin mantle-p2p-hook";
          doCheck = false;
        };

        kernelscriptCoreAdapter = craneLib.buildPackage {
          pname = "crunch-kernelscript-adapter";
          inherit
            src
            cargoArtifacts
            cargoVendorDir
            nativeBuildInputs
            buildInputs
            ;
          cargoExtraArgs = "--locked -p crunch-kernelscript-adapter --bin mantle-kernelscript-core-adapter";
          doCheck = false;
        };

        checkStoreRetentionPolicy = pkgs.writeShellApplication {
          name = "check-store-retention-policy";
          runtimeInputs = [
            pkgs.coreutils
            pkgs.diffutils
            pkgs.gnugrep
            pkgs.nickel
          ];
          text = ''
            set -eu
            policy_root="config/store-retention"
            scratch="$(mktemp -d)"
            trap 'rm -rf "$scratch"' EXIT

            nickel typecheck "$policy_root/default.ncl"
            nickel export --format json "$policy_root/default.ncl" > "$scratch/policy.json"
            diff -u "$policy_root/generated/store-retention-policy.json" "$scratch/policy.json"
            nickel export --format json "$policy_root/tests/positive-default.ncl" > "$scratch/positive.json"
            diff -u "$policy_root/generated/store-retention-policy.json" "$scratch/positive.json"

            assert_invalid() {
              fixture="$1"
              expected="$2"
              if nickel export --format json "$fixture" > /dev/null 2> "$scratch/error.log"; then
                echo "negative retention fixture unexpectedly passed: $fixture" >&2
                exit 1
              fi
              if ! grep -Fq "$expected" "$scratch/error.log"; then
                echo "negative retention fixture failed for the wrong reason: $fixture" >&2
                cat "$scratch/error.log" >&2
                exit 1
              fi
            }

            assert_invalid "$policy_root/tests/invalid-duplicate-rule.ncl" "duplicate"
            assert_invalid "$policy_root/tests/invalid-generation.ncl" "retained_project_output_generations"
            assert_invalid "$policy_root/tests/invalid-lease.ncl" "unsafe_state"
            assert_invalid "$policy_root/tests/invalid-limit.ncl" "max_roots"
            assert_invalid "$policy_root/tests/invalid-missing-owner.ncl" "eligible_owner_scopes"
            assert_invalid "$policy_root/tests/invalid-unknown-class.ncl" "durability"
          '';
        };

        checkStoreOverlayPolicy = pkgs.writeShellApplication {
          name = "check-store-overlay-policy";
          runtimeInputs = [
            pkgs.coreutils
            pkgs.diffutils
            pkgs.gnugrep
            pkgs.nickel
          ];
          text = ''
            set -eu
            policy_root="config/store-overlay"
            scratch="$(mktemp -d)"
            trap 'rm -rf "$scratch"' EXIT

            nickel typecheck "$policy_root/default.ncl"
            nickel export --format json "$policy_root/default.ncl" > "$scratch/policy.json"
            diff -u "$policy_root/generated/store-overlay-policy.json" "$scratch/policy.json"
            nickel export --format json "$policy_root/tests/positive-default.ncl" > "$scratch/positive.json"
            diff -u "$policy_root/generated/store-overlay-policy.json" "$scratch/positive.json"

            assert_invalid() {
              fixture="$1"
              expected="$2"
              if nickel export --format json "$fixture" > /dev/null 2> "$scratch/error.log"; then
                echo "negative overlay fixture unexpectedly passed: $fixture" >&2
                exit 1
              fi
              if ! grep -Fq "$expected" "$scratch/error.log"; then
                echo "negative overlay fixture failed for the wrong reason: $fixture" >&2
                cat "$scratch/error.log" >&2
                exit 1
              fi
            }

            assert_invalid "$policy_root/tests/invalid-prefix-policy.ncl" "require_same_prefix"
            assert_invalid "$policy_root/tests/invalid-duplicate-policy.ncl" "reject_duplicate_bases"
            assert_invalid "$policy_root/tests/invalid-writable-base.ncl" "base_capability"
            assert_invalid "$policy_root/tests/invalid-unknown-trust.ncl" "unknown_policy"
            assert_invalid "$policy_root/tests/invalid-trust-verification.ncl" "verification"
            assert_invalid "$policy_root/tests/invalid-excess-layers.ncl" "max_base_layers"
            assert_invalid "$policy_root/tests/invalid-malformed-descriptor.ncl" "allowed_state_schemas"
          '';
        };

        checkNickelConfigs = pkgs.writeShellApplication {
          name = "check-nickel-configs";
          runtimeInputs = [
            pkgs.coreutils
            pkgs.diffutils
            pkgs.nickel
          ];
          text = ''
            set -eu
            profile_root="config/foreign-execution-profiles"
            audit_root="config/foreign-provenance-audit"
            cache_closure_root="config/foreign-cache-closure"
            scratch="$(mktemp -d)"
            trap 'rm -rf "$scratch"' EXIT

            nickel typecheck "$profile_root/guix.ncl"
            nickel typecheck "$profile_root/nix.ncl"
            nickel export --format json "$profile_root/guix.ncl" > "$scratch/guix.json"
            nickel export --format json "$profile_root/nix.ncl" > "$scratch/nix.json"
            diff -u "$profile_root/generated/guix.json" "$scratch/guix.json"
            diff -u "$profile_root/generated/nix.json" "$scratch/nix.json"

            nickel typecheck "$audit_root/default.ncl"
            nickel export --format json "$audit_root/default.ncl" > "$scratch/audit.json"
            diff -u "$audit_root/generated/default.json" "$scratch/audit.json"

            nickel typecheck "$cache_closure_root/default.ncl"
            nickel typecheck "$cache_closure_root/preserve-nix.ncl"
            nickel export --format json "$cache_closure_root/default.ncl" > "$scratch/cache-closure.json"
            nickel export --format json "$cache_closure_root/preserve-nix.ncl" > "$scratch/preserve-nix.json"
            diff -u "$cache_closure_root/generated/default.json" "$scratch/cache-closure.json"
            diff -u "$cache_closure_root/generated/preserve-nix.json" "$scratch/preserve-nix.json"

            if nickel export --format json "$cache_closure_root/tests/invalid-unknown-field.ncl" > /dev/null; then
              echo "unknown-field cache closure fixture unexpectedly passed" >&2
              exit 1
            fi
            if nickel export --format json "$cache_closure_root/tests/invalid-zero-limit.ncl" > /dev/null; then
              echo "zero-limit cache closure fixture unexpectedly passed" >&2
              exit 1
            fi
            if nickel export --format json "$cache_closure_root/tests/invalid-preserve-prefix.ncl" > /dev/null; then
              echo "preserved path prefix drift fixture unexpectedly passed" >&2
              exit 1
            fi

            if nickel export --format json "$audit_root/tests/invalid-unknown-field.ncl" > /dev/null; then
              echo "unknown-field provenance audit fixture unexpectedly passed" >&2
              exit 1
            fi
            if nickel export --format json "$audit_root/tests/invalid-zero-limit.ncl" > /dev/null; then
              echo "zero-limit provenance audit fixture unexpectedly passed" >&2
              exit 1
            fi

            if nickel export --format json "$profile_root/tests/invalid-unknown-field.ncl" > /dev/null; then
              echo "unknown-field execution profile fixture unexpectedly passed" >&2
              exit 1
            fi
            if nickel export --format json "$profile_root/tests/invalid-setid.ncl" > /dev/null; then
              echo "setid execution profile fixture unexpectedly passed" >&2
              exit 1
            fi
          '';
        };

        tigerstyleRunner = pkgs.writeShellApplication {
          name = "crunch-tigerstyle";
          runtimeInputs = nativeBuildInputs ++ [
            rustToolchain
            tigerstyle.packages.${system}.cargo-tigerstyle
          ];
          text = ''
            export PKG_CONFIG_PATH="${pkgs.lib.makeSearchPath "lib/pkgconfig" buildInputs}:''${PKG_CONFIG_PATH:-}"
            export SNIX_BUILD_SANDBOX_SHELL="''${SNIX_BUILD_SANDBOX_SHELL:-/bin/sh}"
            CARGO_HOME="$(mktemp -d "''${TMPDIR:-/tmp}/mantle-tigerstyle-cargo-home.XXXXXXXX")"
            export CARGO_HOME
            trap 'rm -r -- "$CARGO_HOME"' EXIT
            ln -s "${cargoVendorDir}/config.toml" "$CARGO_HOME/config.toml"
            cargo-tigerstyle "$@"
          '';
        };

        mantleBenchRunner = pkgs.writers.writeNuBin "mantle-bench-runner" ''
          def --wrapped main [...args: string] {
              let extra = [${
                pkgs.lib.concatMapStringsSep " " (p: ''"${p}/bin"'') (
                  nativeBuildInputs
                  ++ [
                    rustToolchain
                    pkgs.nushell
                  ]
                )
              }]
              with-env {
                  PATH: ($extra | append $env.PATH)
                  PKG_CONFIG_PATH: ("${pkgs.lib.makeSearchPath "lib/pkgconfig" buildInputs}" + (if ("PKG_CONFIG_PATH" in $env) { ":" + $env.PKG_CONFIG_PATH } else { "" }))
              } {
                  ^"${pkgs.nushell}/bin/nu" "benchmarks/bench.nu" ...$args
              }
          }
        '';

        mantleProofsRunner = pkgs.writers.writeNuBin "mantle-proofs" ''
          def --wrapped main [...args: string] {
              ^"${pkgs.nushell}/bin/nu" "benchmarks/bench.nu" --proofs-only ...$args
          }
        '';

        releaseDeterminismQuality = craneLib.cargoNextest {
          pname = "crunch-release-determinism-quality";
          inherit src cargoArtifacts cargoVendorDir buildInputs;
          nativeBuildInputs = nativeBuildInputs ++ [ pkgs.git ];
          cargoNextestExtraArgs = "--test release_cli release_reproduce_generated_two_clean_store_proof_verifies_deterministic_release";
          partitions = 1;
          partitionType = "count";
          SNIX_BUILD_SANDBOX_SHELL = "/bin/sh";
          SSL_CERT_FILE = caCertificateBundlePath;
          NIX_SSL_CERT_FILE = caCertificateBundlePath;
          MANTLE_FAKE_BWRAP_HOST_PATH = pkgs.lib.makeBinPath [ pkgs.coreutils ];
        };

        releaseNixWitnessQuality = craneLib.cargoNextest {
          pname = "crunch-release-nix-witness-quality";
          inherit src cargoArtifacts cargoVendorDir buildInputs;
          nativeBuildInputs = nativeBuildInputs ++ [ pkgs.git ];
          cargoNextestExtraArgs = "--test release_cli release_nix_witness";
          partitions = 1;
          partitionType = "count";
          SNIX_BUILD_SANDBOX_SHELL = "/bin/sh";
          SSL_CERT_FILE = caCertificateBundlePath;
          NIX_SSL_CERT_FILE = caCertificateBundlePath;
        };

        mantleTranscriptQuality = craneLib.cargoNextest {
          pname = "mantle-transcript-quality";
          inherit
            src
            cargoArtifacts
            cargoVendorDir
            nativeBuildInputs
            buildInputs
            ;
          cargoNextestExtraArgs = "--test transcript_cli";
          partitions = 1;
          partitionType = "count";
          SNIX_BUILD_SANDBOX_SHELL = "/bin/sh";
          SSL_CERT_FILE = caCertificateBundlePath;
          NIX_SSL_CERT_FILE = caCertificateBundlePath;
        };

        bootstrapBlockerInventory =
          pkgs.runCommand "bootstrap-blocker-inventory"
            {
              nativeBuildInputs = nativeBuildInputs ++ [
                pkgs.bash
                pkgs.coreutils
                rustToolchain
              ];
            }
            ''
              cp -R ${src} source
              chmod -R u+w source
              cd source

              export CRUNCH_NIGHTLY_CARGO="${rustToolchain}/bin/cargo"
              export CARGO_HOME="$TMPDIR/cargo-home"
              export RUSTUP_HOME="$TMPDIR/rustup-home"

              "${rustToolchain}/bin/cargo" -q -Zscript scripts/check-gcc40-configure-bridge.rs --self-test
              bash scripts/check-bootstrap-blocker-inventory.sh \
                --self-test \
                --json "$TMPDIR/bootstrap-blocker-inventory.json" \
                --markdown "$TMPDIR/bootstrap-blocker-inventory.md"

              mkdir -p "$out"
              cp "$TMPDIR/bootstrap-blocker-inventory.json" "$out/current.json"
              cp "$TMPDIR/bootstrap-blocker-inventory.md" "$out/current.md"
            '';

        nickelExportCorePin =
          pkgs.runCommand "mantle-nickel-export-core-pin"
            {
              nativeBuildInputs = [
                pkgs.diffutils
                pkgs.jq
                pkgs.nickel
                rustToolchain
              ];
            }
            ''
              mkdir -p source/.cargo source/config/generated source/scripts
              cp ${./Cargo.toml} source/Cargo.toml
              cp ${./Cargo.lock} source/Cargo.lock
              cp ${./.cargo/vendor-config.toml} source/.cargo/vendor-config.toml
              cp ${./flake.nix} source/flake.nix
              cp ${./flake.lock} source/flake.lock
              cp ${./config/nickel-export-core-source.ncl} source/config/nickel-export-core-source.ncl
              cp ${./config/generated/nickel-export-core-source.json} source/config/generated/nickel-export-core-source.json
              cp ${./scripts/check-nickel-export-core-pin.rs} source/scripts/check-nickel-export-core-pin.rs

              export HOME="$TMPDIR/home"
              export CARGO_HOME="$TMPDIR/cargo-home"
              mkdir -p "$HOME" "$CARGO_HOME"

              cargo -Zscript source/scripts/check-nickel-export-core-pin.rs --root source
              cargo -Zscript source/scripts/check-nickel-export-core-pin.rs --self-test

              nickel export --format json source/config/nickel-export-core-source.ncl > "$TMPDIR/actual.json"
              jq --sort-keys . "$TMPDIR/actual.json" > "$TMPDIR/actual.sorted.json"
              jq --sort-keys . source/config/generated/nickel-export-core-source.json > "$TMPDIR/expected.sorted.json"
              diff -u "$TMPDIR/expected.sorted.json" "$TMPDIR/actual.sorted.json"

              test -f "${nickelExportCoreSource}/crates/nickel-export-core/Cargo.toml"
              mkdir -p "$out"
              cp "$TMPDIR/actual.sorted.json" "$out/source-pin.json"
            '';

        # r[verify mantle.durable_publication_validation.source_closure]
        contentBoundRequirementSourceClosure =
          pkgs.runCommand "mantle-content-bound-requirement-source-closure"
            {
              nativeBuildInputs = [ rustToolchain ];
              positiveSource = src;
              negativeSource = srcWithoutContentBoundRequirements;
            }
            ''
              set -eu
              fixture_root="fixtures/content-bound-requirements"
              required_fixtures="
                $fixture_root/cairn-registry.json
                $fixture_root/integration-receipt.json
                $fixture_root/integration-receipt.ncl
                $fixture_root/mantle-registry.json
                $fixture_root/mantle-requirement-ref.json
                $fixture_root/requirement-ref.json
                $fixture_root/mantle-root/cairn/specs/release-provenance/spec.md
                $fixture_root/mantle-root/cairn-policy/generated/cairn-policy.json
              "

              for fixture in $required_fixtures; do
                test -f "$positiveSource/$fixture"
                test ! -e "$negativeSource/$fixture"
              done

              compile_fixture="$fixture_root/mantle-registry.json"
              cat > "$TMPDIR/positive.rs" <<EOF
              const FIXTURE: &str = include_str!("$positiveSource/$compile_fixture");
              fn main() { assert!(!FIXTURE.is_empty()); }
              EOF
              rustc "$TMPDIR/positive.rs" -o "$TMPDIR/positive"
              "$TMPDIR/positive"

              cat > "$TMPDIR/negative.rs" <<EOF
              const FIXTURE: &str = include_str!("$negativeSource/$compile_fixture");
              fn main() { assert!(!FIXTURE.is_empty()); }
              EOF
              if rustc "$TMPDIR/negative.rs" -o "$TMPDIR/negative" 2> "$TMPDIR/negative.stderr"; then
                echo "negative source unexpectedly compiled without required fixture" >&2
                exit 1
              fi
              grep -F "$compile_fixture" "$TMPDIR/negative.stderr" > /dev/null
              grep -F "No such file or directory" "$TMPDIR/negative.stderr" > /dev/null

              mkdir -p "$out"
              cp "$TMPDIR/negative.stderr" "$out/negative-missing-input.stderr"
            '';

        contentBoundRequirementEvidence =
          pkgs.runCommand "mantle-content-bound-requirement-evidence"
            {
              nativeBuildInputs = [
                pkgs.b3sum
                pkgs.diffutils
                pkgs.jq
                pkgs.nickel
              ];
              src = self;
            }
            ''
              set -eu
              cd "$src"

              receipt_ncl="fixtures/content-bound-requirements/integration-receipt.ncl"
              receipt_json="fixtures/content-bound-requirements/integration-receipt.json"
              nickel typecheck "$receipt_ncl"
              nickel export --format json "$receipt_ncl" > "$TMPDIR/actual.json"
              jq --sort-keys . "$TMPDIR/actual.json" > "$TMPDIR/actual.sorted.json"
              jq --sort-keys . "$receipt_json" > "$TMPDIR/expected.sorted.json"
              diff -u "$TMPDIR/expected.sorted.json" "$TMPDIR/actual.sorted.json"

              jq --raw-output '.fixtures[] | [.path, .blake3] | @tsv' "$receipt_json" |
                while IFS=$'\t' read -r path expected; do
                  actual="$(b3sum --no-names "$path")"
                  test "$actual" = "$expected"
                done

              mkdir -p "$out"
              cp "$TMPDIR/actual.sorted.json" "$out/integration-receipt.json"
            '';
      in
      {
        packages = {
          default = crunch;
          crunch = crunch;
          mantle-bin = crunch.overrideAttrs (_: {
            doCheck = false;
          });
          cargo-unit-compiler = cargoUnitCompiler;
          ast-grep-toolchain = astGrepToolchain;
          ast-grep-package-identity = astGrepPackageIdentity;
          wasm-component-toolchain = wasmComponentToolchain;
          wasm-component-toolchain-identity = wasmComponentToolchainIdentity;
          wasm-component-toolchain-compatibility = wasmComponentToolchainCompatibility;
          wrpc-reference-bundle = wrpcReference.bundle;
          wrpc-reference-source = wrpcReference.source;
          wrpc-reference-components = wrpcReference.compiled;
          wrpc-reference-bindgen = wrpcReference.wrpcTools;
          wrpc-reference-author = wrpcAuthor;
          wrpc-telemetry-reference-bundle = wrpcTelemetryReference.bundle;
          wrpc-telemetry-reference-source = wrpcTelemetryReference.source;
          wrpc-telemetry-reference-components = wrpcTelemetryReference.compiled;
          mantle-transcript-quality = mantleTranscriptQuality;
          release-nix-witness-quality = releaseNixWitnessQuality;
          check-store-retention-policy = checkStoreRetentionPolicy;
          check-store-overlay-policy = checkStoreOverlayPolicy;
        }
        // pkgs.lib.optionalAttrs pkgs.stdenv.isLinux {
          rustc-wrapper = rustcWrapper;
          mantle-p2p-hook = mantleP2pHook;
        }
        // pkgs.lib.optionalAttrs (system == "x86_64-linux") {
          android-apk-adapter = androidApkAdapter;
          oci-distribution-registry = pkgs.distribution;
          kernelscript-compiler = kernelscriptExperiment.compiler;
          kernelscript-core-adapter = kernelscriptCoreAdapter;
          kernelscript-production = kernelscriptExperiment.artifacts;
          kernelscript-production-cohort = kernelscriptExperiment.cohort;
          kernelscript-production-shell = kernelscriptExperiment.productionShell;
          kernelscript-production-runtime-check = kernelscriptExperiment.runtimeCheck;
          spacewasm-reference-bundle = spacewasmReference.bundle;
          spacewasm-reference-bundler = spacewasmReference.bundler;
          spacewasm-reference-evidence = spacewasmReference.evidence;
          spacewasm-reference-rust-toolchain = spacewasmReference.toolchain;
        };

        apps = {
          tigerstyle = flake-utils.lib.mkApp {
            drv = tigerstyleRunner;
            exePath = "/bin/crunch-tigerstyle";
          };
          bench = flake-utils.lib.mkApp {
            drv = mantleBenchRunner;
            exePath = "/bin/mantle-bench-runner";
          };
          proofs = flake-utils.lib.mkApp {
            drv = mantleProofsRunner;
            exePath = "/bin/mantle-proofs";
          };
        };

        checks = {
          inherit crunch;
          # Debug-profile rail for the pool seams that release builds drop.
          remote-pool-seams-debug = remotePoolSeamsDebug;
          casita-crunch-store-check = casitaCrunchStoreCheck;
          # Builds exactly the locked, clean-source Crane dependency closure.
          casita-vendor-closure = cargoVendorDir;
          cargo-deny =
            pkgs.runCommand "mantle-cargo-deny"
              {
                inherit src;
                nativeBuildInputs = [
                  pkgs.cargo-deny
                  pkgs.git
                  rustToolchain
                ];
              }
              ''
                set -eu
                export HOME="$TMPDIR/home"
                export CARGO_HOME="$TMPDIR/cargo-home"
                mkdir -p "$HOME" "$CARGO_HOME"
                cp "${cargoVendorDir}/config.toml" "$CARGO_HOME/config.toml"

                db_dir="$CARGO_HOME/advisory-dbs/advisory-db-3157b0e258782691"
                mkdir -p "$db_dir"
                cp -R "${advisory-db}/." "$db_dir/"
                chmod -R u+w "$db_dir"
                git -C "$db_dir" init -q
                git -C "$db_dir" config user.name "Mantle Nix Check"
                git -C "$db_dir" config user.email "nix-check@mantle.local"
                git -C "$db_dir" add -A
                git -C "$db_dir" commit -q -m "pinned rustsec advisory-db"

                cd "$src"
                cargo-deny --offline --locked check -c "${./deny.toml}" --disable-fetch --hide-inclusion-graph \
                  advisories licenses bans sources
                touch "$out"
              '';
          bounded-tree-source-admission =
            assert boundedTreeSourceAdmitted;
            pkgs.runCommand "mantle-bounded-tree-source-admission"
              {
                inherit src;
                nativeBuildInputs = [ pkgs.ripgrep ];
              }
              ''
                set -eu
                cd "$src"
                rg -Fq '${boundedTreeRevision}' docs/bounded-tree-adoption.md
                rg -Fq '${boundedTreeRid}' docs/bounded-tree-adoption.md README.md
                if rg -n 'github\.com/OnixResearch/bounded-tree|bounded-tree-(core|cap)[[:space:]]*=[[:space:]]*\{[[:space:]]*path' \
                  Cargo.toml Cargo.lock flake.nix crates/crunch-release-core/Cargo.toml; then
                  echo 'bounded-tree fallback or sibling path is not admitted' >&2
                  exit 1
                fi
                touch "$out"
              '';
          transactional-reconciliation-source-admission =
            assert transactionalReconciliationSourceAdmitted;
            pkgs.runCommand "mantle-transactional-reconciliation-source-admission"
              {
                inherit src;
                nativeBuildInputs = [ pkgs.ripgrep ];
              }
              ''
                set -eu
                cd "$src"
                rg -Fq '${transactionalReconciliationRevision}' Cargo.toml Cargo.lock flake.nix README.md
                rg -Fq '${transactionalReconciliationRid}' README.md
                rg -Fq 'transactional_reconciliation_core::admit_dispatch' tests/transactional_reconciliation_pilot.rs
                if rg -n 'github\.com/OnixResearch/transactional-reconciliation-core|transactional-reconciliation-core[[:space:]]*=[[:space:]]*\{[[:space:]]*path' \
                  Cargo.toml Cargo.lock flake.nix; then
                  echo 'transactional reconciliation fallback or sibling path is not admitted' >&2
                  exit 1
                fi
                touch "$out"
              '';
          ast-grep-package-identity = astGrepPackageIdentity;
          wasm-component-toolchain-identity = wasmComponentToolchainIdentity;
          wasm-component-toolchain-compatibility = wasmComponentToolchainCompatibility;
          mantle-transcript-quality = mantleTranscriptQuality;
          bootstrap-blocker-inventory = bootstrapBlockerInventory;
          nickel-export-core-pin = nickelExportCorePin;
          content-bound-requirement-source-closure = contentBoundRequirementSourceClosure;
          content-bound-requirement-evidence = contentBoundRequirementEvidence;
          store-retention-policy =
            pkgs.runCommand "mantle-store-retention-policy"
              {
                nativeBuildInputs = [ checkStoreRetentionPolicy ];
                inherit src;
              }
              ''
                cd "$src"
                check-store-retention-policy
                touch "$out"
              '';
          store-overlay-policy =
            pkgs.runCommand "mantle-store-overlay-policy"
              {
                nativeBuildInputs = [ checkStoreOverlayPolicy ];
                inherit src;
              }
              ''
                cd "$src"
                check-store-overlay-policy
                touch "$out"
              '';
          release-determinism-quality = releaseDeterminismQuality;
          release-nix-witness-quality = releaseNixWitnessQuality;

          # r[verify mantle.artifact_auth_adoption.radicle_transport]
          # r[verify mantle.artifact_auth_adoption.lock_agreement]
          # r[verify mantle.artifact_auth_adoption.fallback]
          # r[verify mantle.artifact_auth_adoption.radicle_evidence]
          artifact-auth-radicle-cutover =
            assert artifactAuthSourceAdmitted;
            pkgs.runCommand "mantle-artifact-auth-radicle-cutover"
              {
                nativeBuildInputs = [
                  pkgs.b3sum
                  pkgs.jq
                  pkgs.nickel
                  pkgs.nix
                  pkgs.ripgrep
                ];
                src = self;
              }
              ''
                set -eu
                cd "$src"

                nickel typecheck evidence/radicle/artifact-auth-cutover-v1.ncl
                nickel typecheck lib/artifact-auth-cutover-receipt.ncl
                nickel export --format json tests/artifact-auth-cutover.ncl > "$TMPDIR/tests.json"
                grep -Fq '"tests": true' "$TMPDIR/tests.json"

                nickel export --format json evidence/radicle/artifact-auth-cutover-v1.ncl > "$TMPDIR/cutover.json"
                jq -S . "$TMPDIR/cutover.json" > "$TMPDIR/cutover.normalized.json"
                jq -S . evidence/radicle/artifact-auth-cutover-v1.json > "$TMPDIR/evidence.normalized.json"
                cmp "$TMPDIR/cutover.normalized.json" "$TMPDIR/evidence.normalized.json"

                receipt_hash="$(b3sum evidence/radicle/artifact-auth-cutover-v1.json | cut -d ' ' -f 1)"
                expected_receipt_hash="$(tr -d '\n' < evidence/radicle/artifact-auth-cutover-v1.blake3)"
                test "$receipt_hash" = "$expected_receipt_hash"

                # These accepted migration artifacts retain their historical source identity.
                # Current Cargo/Nix source admission is checked separately below.
                nickel typecheck evidence/source/artifact-workspace-migration-v1.ncl
                nickel typecheck lib/artifact-source-migration-receipt.ncl
                nickel export --format json tests/artifact-source-migration.ncl > "$TMPDIR/migration-tests.json"
                grep -Fq '"tests": true' "$TMPDIR/migration-tests.json"
                nickel export --format json evidence/source/artifact-workspace-migration-v1.ncl > "$TMPDIR/migration.json"
                jq -S . "$TMPDIR/migration.json" > "$TMPDIR/migration.normalized.json"
                jq -S . evidence/source/artifact-workspace-migration-v1.json > "$TMPDIR/migration-evidence.normalized.json"
                cmp "$TMPDIR/migration.normalized.json" "$TMPDIR/migration-evidence.normalized.json"
                migration_hash="$(b3sum evidence/source/artifact-workspace-migration-v1.json | cut -d ' ' -f 1)"
                expected_migration_hash="$(tr -d '\n' < evidence/source/artifact-workspace-migration-v1.blake3)"
                test "$migration_hash" = "$expected_migration_hash"

                source_url='https://github.com/OnixResearch/onix-artifact.git'
                source_rev='5f3962d7471d1547e044f57daeda72f56621fd52'
                source_nar_hash='${artifactAuthNarHash}'
                wrong_source_rev='1111111111111111111111111111111111111111'
                expected_flake_source="git+$source_url?rev=$source_rev"
                wrong_flake_source="git+$source_url?rev=$wrong_source_rev"
                expected_flake_input="url = \"$expected_flake_source\";"
                wrong_flake_input="url = \"$wrong_flake_source\";"
                export NIX_STATE_DIR="$TMPDIR/nix-state"
                export NIX_LOG_DIR="$TMPDIR/nix-log"
                mkdir -p "$NIX_STATE_DIR" "$NIX_LOG_DIR"

                # r[impl mantle.artifact_auth_adoption.live_validation_scope]
                scoped_flake_source() {
                  source_file="$1"
                  nix-instantiate --eval --strict --json \
                    --attr inputs.artifactAuthSource.url "$source_file" | jq -r .
                }

                # r[verify mantle.artifact_auth_adoption.live_validation_scope]
                test "$(scoped_flake_source flake.nix)" = "$expected_flake_source"

                cp flake.nix "$TMPDIR/unrelated-flake.nix"
                chmod u+w "$TMPDIR/unrelated-flake.nix"
                printf '\n# unrelated flake maintenance fixture\n' >> "$TMPDIR/unrelated-flake.nix"
                test "$(scoped_flake_source "$TMPDIR/unrelated-flake.nix")" = "$expected_flake_source"

                cp flake.nix "$TMPDIR/wrong-source-flake.nix"
                chmod u+w "$TMPDIR/wrong-source-flake.nix"
                substituteInPlace "$TMPDIR/wrong-source-flake.nix" \
                  --replace-fail "$expected_flake_input" "$wrong_flake_input"
                actual_wrong_source="$(scoped_flake_source "$TMPDIR/wrong-source-flake.nix")"
                test "$actual_wrong_source" = "$wrong_flake_source"
                if test "$actual_wrong_source" = "$expected_flake_source"; then
                  echo 'wrong artifact-auth flake revision passed scoped validation' >&2
                  exit 1
                fi

                jq -e \
                  --arg url "$source_url" \
                  --arg rev "$source_rev" \
                  --arg nar_hash "$source_nar_hash" \
                  '.nodes.artifactAuthSource as $source
                   | $source.locked.url == $url
                   and $source.original.url == $url
                   and $source.locked.rev == $rev
                   and $source.original.rev == $rev
                   and $source.locked.narHash == $nar_hash' \
                  flake.lock >/dev/null

                radicle_host='git.onix.computer'
                radicle_rid='z4JGYYW7WsesXUq7MXVdx16Fawu2f'
                github_host='github.com'
                for forbidden_source in \
                  "$radicle_host/$radicle_rid" \
                  "$github_host/OnixResearch/artifact-auth"; do
                  if rg -F "$forbidden_source" \
                    Cargo.toml \
                    crates/crunch-action-result-core/Cargo.toml \
                    crates/crunch-build/Cargo.toml \
                    crates/crunch-release-core/Cargo.toml \
                    Cargo.lock flake.nix flake.lock; then
                    echo "executable predecessor source remains: $forbidden_source" >&2
                    exit 1
                  fi
                done

                touch "$out"
              '';

          # r[verify mantle.durable_file_publication.source]
          # r[verify mantle.durable_file_publication.mapping]
          # r[verify mantle.durable_file_publication.authority]
          # r[verify mantle.durable_file_publication.evidence]
          durable-file-publication-adoption =
            assert durablePublicationSourceAdmitted;
            pkgs.runCommand "mantle-durable-file-publication-adoption"
              {
                nativeBuildInputs = [
                  pkgs.b3sum
                  pkgs.jq
                  pkgs.nickel
                  pkgs.ripgrep
                ];
                src = self;
              }
              ''
                set -eu
                cd "$src"

                nickel typecheck evidence/radicle/durable-file-publication-adoption-v1.ncl
                nickel typecheck lib/durable-file-publication-adoption-receipt.ncl
                nickel export --format json tests/durable-file-publication-adoption.ncl > "$TMPDIR/tests.json"
                grep -Fq '"tests": true' "$TMPDIR/tests.json"

                nickel export --format json evidence/radicle/durable-file-publication-adoption-v1.ncl > "$TMPDIR/adoption.json"
                jq -S . "$TMPDIR/adoption.json" > "$TMPDIR/adoption.normalized.json"
                jq -S . evidence/radicle/durable-file-publication-adoption-v1.json > "$TMPDIR/evidence.normalized.json"
                cmp "$TMPDIR/adoption.normalized.json" "$TMPDIR/evidence.normalized.json"

                receipt_hash="$(b3sum evidence/radicle/durable-file-publication-adoption-v1.json | cut -d ' ' -f 1)"
                expected_receipt_hash="$(tr -d '\n' < evidence/radicle/durable-file-publication-adoption-v1.blake3)"
                test "$receipt_hash" = "$expected_receipt_hash"

                # The accepted adoption receipt retains its historical whole-file
                # Cargo/Nix lock hashes. Current live source admission is validated
                # below via scoped flake input, flake.lock, Cargo.toml, and Cargo.lock
                # checks (matching artifact-auth-radicle-cutover).
                for field in \
                  'cargo.manifest_blake3' \
                  'cargo.lock_blake3' \
                  'nix.flake_blake3' \
                  'nix.lock_blake3'; do
                  jq -e ".$field | type == \"string\" and test(\"^[0-9a-f]{64}$\")" \
                    evidence/radicle/durable-file-publication-adoption-v1.json >/dev/null
                done

                source_url='${durablePublicationRepository}'
                source_rid='${durablePublicationRid}'
                source_rev='${durablePublicationRevision}'
                source_nar_hash='sha256-fKxZ+3rzWzVuawILnmpiYCCe8PT/z6usopFMbr2KFbI='
                rg -Fq "git = \"$source_url\", rev = \"$source_rev\"" Cargo.toml
                rg -Fq "git+$source_url?rev=$source_rev#$source_rev" Cargo.lock
                rg -Fq "url = \"git+$source_url?rev=$source_rev\";" flake.nix
                jq -e \
                  --arg url "$source_url" \
                  --arg rid "$source_rid" \
                  --arg rev "$source_rev" \
                  --arg nar_hash "$source_nar_hash" \
                  '.nodes.durablePublicationSource as $source
                   | $source.locked.url == $url
                   and $source.original.url == $url
                   and $source.locked.rev == $rev
                   and $source.original.rev == $rev
                   and $source.locked.narHash == $nar_hash' \
                  flake.lock >/dev/null
                test "$(jq -r '.source.rid' evidence/radicle/durable-file-publication-adoption-v1.json)" = "$source_rid"

                github_host='github.com'
                forbidden_source="$github_host/OnixResearch/durable-file-publication"
                if rg -F "$forbidden_source" Cargo.toml Cargo.lock flake.nix flake.lock; then
                  echo 'executable durable-file-publication GitHub fallback remains' >&2
                  exit 1
                fi
                dependency_name='durable-file-publication'
                sibling_path_pattern="$dependency_name = { path ="
                if rg -F "$sibling_path_pattern" Cargo.toml Cargo.lock flake.nix; then
                  echo 'executable durable-file-publication sibling path remains' >&2
                  exit 1
                fi

                rg -Fq 'ImmutablePublicationBackend::Shared' src/remote_attempt_log_store.rs
                rg -Fq 'ImmutablePublicationBackend::Legacy' src/remote_attempt_log_store.rs
                rg -Fq 'CommittedDurabilityUnknown' src/remote_attempt_log_store.rs
                rg -Fq 'commit_manifest_with_hook' src/remote_attempt_log_store.rs

                touch "$out"
              '';

          mantle-build-contract = craneLib.cargoTest {
            inherit
              src
              cargoArtifacts
              nativeBuildInputs
              buildInputs
              ;
            cargoTestExtraArgs = "-p mantle-build-contract --all-targets";
          };

          mantle-build-contract-wasm = craneLib.cargoBuild {
            inherit
              src
              cargoArtifacts
              nativeBuildInputs
              buildInputs
              ;
            cargoExtraArgs = "-p mantle-build-contract --lib --target wasm32-unknown-unknown";
          };

          mantle-build-contract-nickel =
            pkgs.runCommand "mantle-build-contract-nickel"
              {
                nativeBuildInputs = [ pkgs.nickel ];
              }
              ''
                for fixture in ${self}/fixtures/mantle-build-contract/positive/*.ncl; do
                  nickel typecheck "$fixture"
                  nickel export --format json "$fixture" > /dev/null
                done
                for fixture in ${self}/fixtures/mantle-build-contract/negative/*.ncl; do
                  if nickel export --format json "$fixture" >negative.out 2>negative.err; then
                    echo "negative Mantle build contract fixture unexpectedly passed: $fixture" >&2
                    exit 1
                  fi
                  test -s negative.err
                done
                touch "$out"
              '';

          # The upstream consumer helper vendors Cargo.lock independently, so it
          # misses the admitted Casita source patch used by Crane and the dev shell.
          tigerstyle = pkgs.runCommand "mantle-tigerstyle-check"
            {
              inherit src buildInputs;
              nativeBuildInputs = nativeBuildInputs ++ [ tigerstyleRunner ];
              SNIX_BUILD_SANDBOX_SHELL = "/bin/sh";
            }
            ''
              export HOME="$PWD/home"
              mkdir -p "$HOME"
              cp -r "$src" source
              chmod -R u+w source
              cd source
              crunch-tigerstyle check
              mkdir -p "$out"
            '';

          # Run tests with nextest
          nextest = craneLib.cargoNextest {
            inherit
              src
              cargoArtifacts
              cargoVendorDir
              buildInputs
              ;
            # Real stdio remote failure tests exercise ssh, not a fake transport.
            nativeBuildInputs = nativeBuildInputs ++ [ pkgs.openssh ];
            partitions = 1;
            partitionType = "count";
            # Report all hermetic release-test failures in one check run.
            cargoNextestExtraArgs = "--no-fail-fast";
            SNIX_BUILD_SANDBOX_SHELL = sandboxShellPath;
            GIT = "${pkgs.git}/bin/git";
            SSL_CERT_FILE = caCertificateBundlePath;
            NIX_SSL_CERT_FILE = caCertificateBundlePath;
            MANTLE_TEST_REAL_BWRAP = "${pkgs.bubblewrap}/bin/bwrap";
            MANTLE_TEST_SCRIPT_SHELL = "${pkgs.bash}/bin/bash";
            MANTLE_WASM_COMPONENT_TOOLCHAIN = "${wasmComponentToolchain}";
            CRUNCH_NO_FUSE = "1";
            SLEEPINESS = "0";
            MANTLE_TEST_OFFLINE = "1";
          };

          # Clippy lints: keep the flake gate aligned with
          # scripts/check-first-party-clippy.sh by linting first-party targets
          # strictly while excluding vendored workspace members.
          clippy = craneLib.cargoClippy {
            inherit
              src
              cargoArtifacts
              cargoVendorDir
              nativeBuildInputs
              buildInputs
              ;
            cargoClippyExtraArgs = "--workspace --all-targets --no-deps --exclude fuse-backend-rs --exclude nix-compat --exclude nix-compat-derive --exclude snix-build --exclude snix-castore --exclude snix-store --exclude snix-tracing -- -D warnings";
            SNIX_BUILD_SANDBOX_SHELL = "/bin/sh";
          };

          # Format check
          fmt = craneLib.cargoFmt {
            inherit src;
            cargoExtraArgs = firstPartyCargoScope;
          };
        }
        // pkgs.lib.optionalAttrs (system == "x86_64-linux") {
          kernelscript-production = kernelscriptExperiment.structuralCheck;
          spacewasm-reference-profile = spacewasmReference.profileExport;
          spacewasm-reference-host-library = spacewasmReference.hostLibrary;
          spacewasm-reference-wasm-library = spacewasmReference.wasmLibrary;
          spacewasm-reference-host-runner = spacewasmReference.hostRunner;
          spacewasm-reference-upstream-unit-tests = spacewasmReference.upstreamUnitTests;
          spacewasm-reference-spectest-address = spacewasmReference.upstreamSpectestAddress;
          spacewasm-reference-fixtures = spacewasmReference.fixtureReport;
          spacewasm-reference-capture-failures = spacewasmReference.captureFailureCheck;
          spacewasm-reference-negative = spacewasmReference.negativeCheck;
          spacewasm-reference-repeatability = spacewasmReference.repeatabilityCheck;
          spacewasm-reference-run-archive = spacewasmReference.runArchive;
          spacewasm-reference-bundle = spacewasmReference.bundle;
        };

        devShells.default = craneLib.devShell {
          inherit buildInputs;

          packages =
            with pkgs;
            [
              cargo-deny
              cargo-nextest
              cargo-watch
              nickel
              python3
              rust-analyzer
            ]
            ++ [
              astGrepToolchain
              cairn.packages.${system}.default
              checkNickelConfigs
              checkStoreRetentionPolicy
              checkStoreOverlayPolicy
              wasmComponentToolchain
              tigerstyle.packages.${system}.cargo-tigerstyle
            ];

          MANTLE_WASM_COMPONENT_TOOLCHAIN = "${wasmComponentToolchain}";
          # inputsFrom inherits dependencies, not the package's shell environment.
          SNIX_BUILD_SANDBOX_SHELL = sandboxShellPath;
          # Crane already maps each registry and pinned git source to its own
          # patched immutable directory; never flatten that map into one vendor root.
          shellHook = ''
            export MANTLE_CARGO_HOME_BEFORE_DEV_SHELL="''${MANTLE_CARGO_HOME_BEFORE_DEV_SHELL:-''${CARGO_HOME:-$HOME/.cargo}}"
            export CARGO_HOME="$(mktemp -d "''${TMPDIR:-/tmp}/mantle-cargo-home.XXXXXXXX")"
            ln -s "${cargoVendorDir}/config.toml" "$CARGO_HOME/config.toml"
          '';


          # Ensure the nightly toolchain is available
          inputsFrom = [ crunch ];
        };
      }
    );
}
