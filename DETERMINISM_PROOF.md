# Mantle Cross-OS Determinism & Post-POSIX Reproducibility Proof Suite

## Why Cross-OS Determinism Fails in Nix, Bazel, and Docker

Existing build and packaging systems assume a single POSIX host or treat cross-OS drift as an afterthought. Even when every input hash looks locked on paper, bit-for-bit reproducibility breaks across Linux, macOS, and Windows for five structural reasons:

1. **Filesystem Semantics Drift (`ext4` vs. APFS vs. NTFS):**
   - `readdir()` returns directory entries in filesystem-dependent order; timestamps (`mtime`/`ctime`), numeric `uid`/`gid`, and extended attributes (`com.apple.quarantine`, SELinux labels) silently perturb archive hashes.
   - APFS folds case by default and decomposes Unicode filenames to NFD (`e\u{0301}` vs. `\u{00E9}`), while NTFS rejects reserved device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`..`COM9`, `LPT1`..`LPT9`, including `NUL.txt`), trailing dots/spaces, and Windows-illegal characters. A tree accepted on Linux silently collides or corrupts on macOS or Windows.
2. **Host Toolchain & Ambient Path Leaks (Xcode, MSVC, glibc):**
   - Compilers and linkers embed absolute host paths (`/home/<user>/`, `/Users/<user>/`, `/tmp/`, `/var/folders/`, `C:\Users\<user>\`, `/Library/Developer/Xcode/`, `.pdb` debug paths) into DWARF sections, panic strings (`file!()`), and linker tables.
   - Ambient environment variables (`TZ`, `LC_ALL`, `USER`, `HOME`, `TMPDIR`, `SOURCE_DATE_EPOCH`, `PATH` ordering, `RUSTFLAGS`/`CFLAGS`/`LDFLAGS`, parallel codegen units) alter symbol mangling, codegen order, and embedded metadata.
3. **Binary & Archive Format Entropy:**
   - **Mach-O 64** embeds a random 16-byte `LC_UUID` on every link.
   - **PE/COFF** embeds a wall-clock `TimeDateStamp` and optional header checksum.
   - **GNU/BSD `ar` and Rust `.rlib`** archives stamp per-member `mtime`, `uid`, `gid`, and umask-dependent modes into every 60-byte member header.
   - **ELF64** injects non-deterministic `NT_GNU_BUILD_ID` notes when link inputs vary; **WASM** custom `name`/`producers`/debug sections leak build paths.
4. **POSIX Path Coupling & Host-OS Leakage Inside Build Engines:**
   - Nix derivations bake `/nix/store/<hash>-...` strings and POSIX shell scripts directly into build plans; Docker images carry mutable rootfs layers and host kernel/clock coupling. When core build logic imports `std::os::unix` or `libc::`, cross-OS determinism cannot even be audited in pure Rust.
5. **Zero Cryptographic Multi-OS Reproducibility Quorums:**
   - Neither Nix, Bazel, nor Docker provides a fail-closed, linear-witness cryptographic quorum gate requiring independent signed attestations from distinct OS families (Linux + Darwin + Windows) before promoting an artifact—leaving silent single-OS drift and Sybil spoofing undetected.

Mantle eliminates all five failure classes behind `#![forbid(unsafe_code)]`, zero-external-dependency pure-Rust engines and unforgeable linear witness types (`VerifiedCanonicalTree`, `VerifiedPureArtifact`, `VerifiedBitReproducibleBuild`, `VerifiedDeterministicUnikernel`, and `VerifiedCrossOsQuorum`), backed by a workspace-wide static portability audit of every `crates/*-core` crate.

---

## One-Command Reproduction

Every determinism claim below is backed by an offline-capable, fail-closed Nushell duel script emitting a `mantle.vs-nix-duel.v1` receipt. The pure-Rust `#![forbid(unsafe_code)]` verifier `mantle-bench determinism-report` validates all 6 determinism receipts (`duel_7`..`duel_12`), fails closed on any missing, failed, regressed, non-finite, or schema-tampered receipt, computes a domain-separated SHA-256 content fingerprint, and emits `proofs/results/determinism-proof-bundle.json` (`mantle.determinism-proof-bundle.v1`) plus `proofs/results/DETERMINISM_SCOREBOARD.md`.

### Run All 6 Cross-OS Determinism Duels + Verify Scoreboard (Recommended)

```nu
nu proofs/run_determinism_proofs.nu --release
```

### Re-Verify & Re-Render Existing Determinism Receipts Only

```nu
cargo run --release -p mantle-bench -- determinism-report \
  --input-dir proofs/results \
  --out-json proofs/results/determinism-proof-bundle.json \
  --out-md proofs/results/DETERMINISM_SCOREBOARD.md
```

### Run Any Single Determinism Duel Independently

| # | Duel ID | Single-Command Reproduction |
|---:|---|---|
| 7 | `duel_7_cross_os_tree` | `nu proofs/duel_7_cross_os_tree.nu --release` |
| 8 | `duel_8_binary_purity` | `nu proofs/duel_8_binary_purity.nu --release` |
| 9 | `duel_9_perturbation_repro` | `nu proofs/duel_9_perturbation_repro.nu --release` |
| 10 | `duel_10_nssa_npkg_unikernel` | `nu proofs/duel_10_nssa_npkg_unikernel.nu --release` |
| 11 | `duel_11_cross_os_quorum` | `nu proofs/duel_11_cross_os_quorum.nu --release` |
| 12 | `duel_12_cross_os_portability` | `nu proofs/duel_12_cross_os_portability.nu --release` |

---

## Cross-OS Determinism Proof Scoreboard (Live `--release` Run)

> Measured live via `nu proofs/run_determinism_proofs.nu --release` and anchored in [`proofs/results/determinism-proof-bundle.json`](proofs/results/determinism-proof-bundle.json) (`mantle.determinism-proof-bundle.v1`) and [`proofs/results/DETERMINISM_SCOREBOARD.md`](proofs/results/DETERMINISM_SCOREBOARD.md).

- **Verdict:** **`PASS` (`6/6` duels passed)**
- **All-6 Geometric Mean Proof Factor:** **`429.76x`**
- **Schema:** `mantle.determinism-proof-bundle.v1`
- **Content Fingerprint:** `sha256:b7fc5696fa92539c51fceb9bf959259e807d086a1c78a9a2c282b1d051809be6`

| # | Duel | What Is Proven & Linear Witness | Baseline | Mantle | Factor | Verdict | Reproduce |
|---:|---|---|---:|---:|---:|:---:|---|
| 7 | **Canonical Cross-OS Tree Admission** (`duel_7_cross_os_tree`) | `VerifiedCanonicalTree` (`6` `compile_fail`): `500/500` seeded hostile FS permutations (`0` divergences, `27,949` xattrs stripped, `3,255` CRLF→LF normalizations) + `56/56` (`100%`) cross-OS hazards & `3/3` live FS hazards rejected | `0 verified_permutations` | `500 verified_permutations` | **`500.0x (vs 0)`** | PASS | `nu proofs/duel_7_cross_os_tree.nu --release` |
| 8 | **Multi-OS Binary Purity Scrubber & Diffoscope** (`duel_8_binary_purity`) | `VerifiedPureArtifact` (`5` `compile_fail`): `5/5` formats (`ELF64`, `Mach-O 64`, `PE/COFF`, `ar`/`.rlib`, `WASM`) root-caused pre-scrub, `5/5` bit-identical post-scrub, `31/31` adversarial host-path leaks rejected fail-closed | `0 verified_binary_formats` | `5 verified_binary_formats` | **`5.00x (vs 0)`** | PASS | `nu proofs/duel_8_binary_purity.nu --release` |
| 9 | **10-Axis Hostile Perturbation Double-Build (Real `rustc`)** (`duel_9_perturbation_repro`) | `VerifiedBitReproducibleBuild` (`6` `compile_fail`): real `rustc` control diverged by **`6,000,165 B`** (`rlib=1,721,452 B`, `ELF=4,278,713 B`); Mantle hermetic mode emitted **`0` differing bytes** across `.rlib` (`1,299,476 B`) & full-debuginfo ELF (`4,876,672 B`), `0` host-path leaks | `6,000,165 differing_bytes` | **`0 differing_bytes`** | **`6,000,165.0x (0 drift)`** | PASS | `nu proofs/duel_9_perturbation_repro.nu --release` |
| 10 | **Canonical NSSA IR, Zero-Path `npkg` & Deterministic Unikernel** (`duel_10_nssa_npkg_unikernel`) | `VerifiedDeterministicUnikernel` (`6` `compile_fail`): `100/100` α-equivalent NSSA renamings matched (`8/8` mutations flipped), `15/15` `npkg` path/capability leaks rejected, `4/4` hypervisor/WASI backends (`LinuxKvm`, `DarwinHypervisorFramework`, `WindowsWhpx`, `PortableWasi`) bit-identical | `0 verified_semantic_invariants` | `100 verified_semantic_invariants` | **`100.0x (vs 0)`** | PASS | `nu proofs/duel_10_nssa_npkg_unikernel.nu --release` |
| 11 | **Cryptographic Multi-OS Reproducibility Quorum** (`duel_11_cross_os_quorum`) | `VerifiedCrossOsQuorum` (`6` `compile_fail`): `100/100` adversarial quorum scenarios (`40` valid 3-OS/4-OS quorums + `60` Sybil/1-bit-divergence/forgery/untrusted/replay/OS-spoofing attacks rejected, `0` bypasses, `0.685 ms`) | `0 verified_quorum_scenarios` | `100 verified_quorum_scenarios` | **`100.0x (vs 0)`** | PASS | `nu proofs/duel_11_cross_os_quorum.nu --release` |
| 12 | **Cross-OS Portable `-core` Boundary Audit** (`duel_12_cross_os_portability`) | Workspace-wide audit: **`42/42`** `crates/*-core` crates across **`290`** production `.rs` files verified with **`0` host-OS leaks** (`0` `std::os::*`, `0` `libc::`, `0` `/Users/` or `C:\Users\`), `mantle-platform` (`6` files, `0` violations), `7/7` synthetic leak patterns caught | `0 clean_portable_core_crates` | `42 clean_portable_core_crates` | **`42.00x (vs 0)`** | PASS | `nu proofs/duel_12_cross_os_portability.nu --release` |

---

## Frontier Determinism & Formal Reproducibility Scoreboard (Duels 13–17, Live `--release` Run)

> Measured live via `nu proofs/run_frontier_determinism_proofs.nu --release` and anchored in [`proofs/results/frontier-proof-bundle.json`](proofs/results/frontier-proof-bundle.json) (`mantle.frontier-determinism-bundle.v1`) and [`proofs/results/FRONTIER_SCOREBOARD.md`](proofs/results/FRONTIER_SCOREBOARD.md).

- **Verdict:** **`PASS` (`5/5` frontier duels passed)**
- **Geometric Mean Proof Factor (Duels 13–17):** **`408.57x`**
- **Content Fingerprint:** `sha256:984098e69d325a76b42264026a3fef26b78994716186dcd5b9ce34145758ecac`

| # | Duel | What Is Proven & Linear Witness | Baseline | Mantle | Factor | Verdict | Reproduce |
|---:|---|---|---:|---:|---:|:---:|---|
| 13 | **Compile-Time-Sealed Store Admission Waist** (`duel_13_admission_waist`) | `VerifiedSealedStoreTree` & `VerifiedSealedStoreArtifact` (`11` `compile_fail`): `5/5` dirty binary formats + cross-OS trees sealed bit-identical into `/mantle/store`; `29/29` host-leaking artifacts & `5/5` hazardous trees rejected with `0` PathInfos / `0` blobs persisted | `0 verified_sealed_formats` | `5 verified_sealed_formats` | **`5.0x`** | PASS | `nu proofs/duel_13_admission_waist.nu --release` |
| 14 | **Kernel Syscall Entropy Virtualization & Seccomp-BPF** (`duel_14_syscall_entropy_virt`) | `VerifiedEntropySandbox` (`6` `compile_fail`): `10/10` live `unshare --user --uts --net` bit-identical hostile runs (`0` drift) vs Control divergence (`7` fields); `2,052` symbolically verified `x86_64`+`aarch64` seccomp-BPF evals, `0` bypasses, `24` wrong-arch kills, `14` x32-ABI kills | `0 identical_hostile_runs` | `10 identical_hostile_runs` | **`10.0x`** | PASS | `nu proofs/duel_14_syscall_entropy_virt.nu --release` |
| 15 | **Real Production Self-Hosting & DDC Proof (`mantle-bench`)** (`duel_15_selfhost_ddc`) | `VerifiedBitReproducibleBuild`: real production `mantle-bench` release ELF (`987,896 B`, with `serde_derive` proc-macro) compiled twice across 10 hostile axes → **`0` differing bytes** (`BLAKE3=67475393...`), `0` host-path leaks, bit-identical DDC `prove-report` & `determinism-report` outputs | `987,896 differing_bytes` | **`0 differing_bytes`** | **`987,896x`** | PASS | `nu proofs/duel_15_selfhost_ddc.nu --release` |
| 16 | **Pure-Rust Zero-Dep Deterministic WASI 1.0 Runtime** (`duel_16_deterministic_wasi`) | `VerifiedWasiExecution` (`6` `compile_fail`): `100/100` bit-identical `build.rs`-style codegen runs (`6.45 µs` p50, `0.007 ms` avg), `30/30` IEEE-754 float ops canonicalized to `0x7fc00000`/`0x7ff8000000000000`, `StrictPure` `random_get` denied fail-closed, fuel/OOB/import traps | `0 bit_identical_wasi_runs` | `100 bit_identical_wasi_runs` | **`100.0x`** | PASS | `nu proofs/duel_16_deterministic_wasi.nu --release` |
| 17 | **Formal Lean 4 + Kani Specs & RFC-6962 Merkle Repro-Ledger** (`duel_17_formal_merkle_ledger`) | `VerifiedLedgerInclusion` & `VerifiedLedgerConsistency` (`10` `compile_fail`): `720/720` (`6!`) permutations, `120/120` (`5!`) NSSA bijections, `256/256` (`2^8`) quorum subsets, `1,024/1,024` `O(log N)` inclusion proofs, `65` consistency transitions, `100/100` attacks rejected (`0` bypasses), `6` `#[cfg(kani)]` harnesses, `4/4` zero-`sorry` Lean 4 theorems | `0 verified_formal_and_merkle_proofs` | `2,305 verified_formal_and_merkle_proofs` | **`2,305x`** | PASS | `nu proofs/duel_17_formal_merkle_ledger.nu --release` |

---

## Skeptic-Proof Verification & Negative Controls

Every determinism duel pairs positive invariance assertions with mandatory negative/adversarial controls so no gate can pass vacuously:

1. **Duel 7 (`duel_7_cross_os_tree`)**: Proves `500/500` randomized filesystem metadata and `readdir()` order permutations hash identically while rejecting case collisions (`Foo.rs`/`foo.rs`), Windows reserved names (`NUL.txt`, `COM1`), macOS NFD combining sequences (`e\u{0301}`), trailing dots/spaces, and symlink root escapes fail-closed.
2. **Duel 8 (`duel_8_binary_purity`)**: Verifies that injected Mach-O `LC_UUID`, PE `TimeDateStamp`, `ar` member timestamps/UIDs, and ELF build-ID entropy are *detected and root-caused before scrubbing*, eliminated to 100% bit-identity *after scrubbing*, and that injecting `/home/`, `/Users/`, `C:\Users\`, `/var/folders/`, or `/Library/Developer/` into any of the 5 formats fails closed.
3. **Duel 9 (`duel_9_perturbation_repro`)**: Executes the real `rustc` binary on a multi-module crate using `file!()`, `module_path!()`, panic formatting, and debuginfo. First proves **Control A != Control B** under the 10-axis hostile perturbation harness (proving the harness triggers genuine non-determinism), then proves **Mantle Treatment A == Treatment B** with `0` differing bytes across both executable ELF and `.rlib` and `0` host-path substrings.
4. **Duel 10 (`duel_10_nssa_npkg_unikernel`)**: Proves `100/100` α-renamings produce the exact same NSSA digest while any single opcode, constant, type, or effect mutation flips the digest; verifies `npkg` rejects every POSIX/Windows path prefix and impure network capability; verifies `4/4` hypervisor/WASI host backends share one canonical execution digest.
5. **Duel 11 (`duel_11_cross_os_quorum`)**: Proves valid 3-OS and 4-OS quorums mint `VerifiedCrossOsQuorum`, while single-OS Sybil clusters (5 valid Linux builders attempting a 3-OS quorum), 1-bit output divergence on one OS, forged signatures, untrusted keys, duplicate builder replays, and input-digest mismatches are rejected 100% fail-closed.
6. **Duel 12 (`duel_12_cross_os_portability`)**: Scans every production `.rs` file across all `crates/*-core` crates with a zero-headroom `0`-leak ceiling (`std::os::unix`, `std::os::windows`, `std::os::macos`, `std::os::linux`, `libc::`, `/Users/`, `C:\Users\`), verifies `mantle-platform` portable abstractions (`BinaryFormat`, `paths`, `traits`), and runs a synthetic 7-pattern negative battery proving the scanner catches all 7 forbidden leak classes while ignoring comments and `#[cfg(test)]` modules.

---

## Honest Limits: What Is Proven Right Now in CI vs. What Still Requires Multi-OS Hardware

Credible reproducibility engineering separates **cryptographically verified invariants proven on a single CI host** from **end-to-end physical hardware checks that require native multi-OS runners**:

### Proven Cryptographically & Empirically Today (Offline Single-Host CI)
- **Real `rustc` 10-axis hostile perturbation reproducibility:** Real compiler invocations proving naive builds diverge and Mantle hermetic builds emit `0` differing bytes across ELF and `.rlib` artifacts.
- **Canonical tree admission & 500-permutation invariance:** Pure-Rust cross-OS filesystem hazard rejection (APFS case/NFD + NTFS reserved names + symlink escapes) and deterministic tree hashing.
- **Multi-format binary scrubbing & diffoscope:** Real byte-level parsing, scrubbing, leak scanning, and root-cause divergence classification across ELF64, Mach-O64, PE/COFF, GNU/BSD `ar`/`.rlib`, and WASM.
- **Semantic IR, zero-path `npkg`, and deterministic unikernel contract:** α-equivalent NSSA hashing, fail-closed path/capability enforcement, and 4-backend canonical unikernel execution plan bit-identity.
- **Multi-OS quorum cryptography & workspace portability boundary:** Fail-closed signature/keyring/Sybil/1-bit-divergence verification and zero host-OS API leaks across all `crates/*-core` production files.

### Still Requires Real Multi-OS Runner Hardware / Live MicroVM Boots
1. **Live Multi-OS Builder Execution (Physical macOS & Windows CI Runners):** Duel 11 proves the cryptographic quorum protocol and divergence forensics engine in full, but live end-to-end signatures from physical Apple Silicon (`DarwinHypervisorFramework`) and Windows (`WindowsWhpx`) build fleets require dedicated macOS and Windows CI runners executing the same build graph.
2. **Real MicroVM Guest Kernel Boots Across Hypervisors:** Duel 10 seals and proves the canonical unikernel execution plan (`mantle.deterministic-unikernel.v1`) across Linux KVM, macOS Hypervisor.framework, Windows WHPX, and Portable WASI. Booting real guest kernels with pinned virtual clocks and comparing full guest memory/disk outputs across physical KVM, HVF, and WHPX hosts requires hardware virtualization runners on all three OSes.
3. **Host-Compiler Bit-Identity Across Heterogeneous Host OSes:** Duel 9 proves real `rustc` bit-identity across 10 hostile perturbation axes on Linux. Guaranteeing bit-identical cross-compiled binaries when `rustc`/LLVM itself executes natively on Linux vs. macOS vs. Windows hosts additionally requires pinning identical hermetic cross-compiler toolchains and auditing LLVM host-dependent optimization passes on live macOS/Windows runners.
4. **Native APFS / NTFS Kernel Filesystem Round-Trips:** Duel 7 proves Mantle's admission gate rejects APFS NFD, case-folding, and NTFS reserved-name hazards before any file touches disk; round-tripping materialized closures against physical APFS and NTFS kernel drivers requires native macOS and Windows test hosts.
