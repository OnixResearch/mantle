# Publication record, 2026-11-29

Release authority: operator decision 2 of 2026-11-29. Publication of this
bundle means all three of:

1. the commit carrying this record, fast-forwarded onto `OnixResearch/mantle`
   `main`;
2. the annotated tag below, pointing at that commit;
3. the bundle identity recorded below.

The parent agent pushes `main` and the tag. This file cannot name the commit
that contains it, so the published revision is the tag's peeled commit:
`git rev-parse spacewasm-molten-abi-bundle-7121cbbbc2d7^{commit}`.

## Source tree

- Worktree `.worktrees/ext-mantle-spacewasm`, branch
  `cairn/spacewasm-bundle-publish-20261129`, created from `origin/main`
  `19abba0009cf67881bb6f9400ab538621d4b3730`.
- The bundle derivation does not read `.cairn/`. Its derivation path is the same
  before and after this record:
  `/nix/store/ijn830r38q5x6g8254afkif4qfhipb7z-mantle-spacewasm-reference-bundle-e24cf09355a90497148eb5029fdb8e3400bd63e3.drv`.
- Published revision: `<MANTLE_PUBLISHED_REVISION>`. Resolve it from the tag after
  the push.

## Producer and negative checks

These ran on leviathan with `anix`, which evaluates the worktree as a path flake:

```sh
anix build --no-link --print-out-paths --keep-going -L \
  .#spacewasm-reference-bundle .#spacewasm-reference-bundler \
  .#checks.x86_64-linux.spacewasm-reference-negative
```

Exit 0. The outputs are:

- bundle `/nix/store/938i1dqs5b54s7fm485wzgadspps66fn-mantle-spacewasm-reference-bundle-e24cf09355a90497148eb5029fdb8e3400bd63e3`,
  realized on leviathan on 2026-11-29 at 04:19 UTC;
- bundler `/nix/store/gvb0p21wxwnbl58xcb86scsisk5s1vi6-mantle-spacewasm-reference-bundler-0.1.0`;
- negative check `/nix/store/6xzx3cnbym4a7l2nrqhgslip3jrm9hi9-mantle-spacewasm-reference-negative-check`.
  Its `result.txt` lists `wrong-source-digest`, `unsupported-claim-class`,
  `tampered-stable-report`, `missing-required-member` and
  `changed-member-digest` as rejected.
- pilot fixture check `/nix/store/0flsqybcsiym7psm2i16n5acndml9sb0-spacewasm-pilot-fixture-negative-check`.
  Its `results.txt` reads `missing rejected`, `mismatch rejected` and
  `substitution rejected`.

Both outputs are GC-rooted on leviathan under
`/home/brittonr/aspen-swarm/gcroots/mantle-spacewasm-reference-bundle-7121cbbb` and
`/home/brittonr/aspen-swarm/gcroots/mantle-spacewasm-reference-bundler-f2a62bc1`.

## Independent complete-bundle verification

```sh
/nix/store/gvb0p21wxwnbl58xcb86scsisk5s1vi6-mantle-spacewasm-reference-bundler-0.1.0/bin/mantle-spacewasm-reference \
  verify /nix/store/938i1dqs5b54s7fm485wzgadspps66fn-mantle-spacewasm-reference-bundle-e24cf09355a90497148eb5029fdb8e3400bd63e3
```

Exit 0:

```json
{
  "schema": "mantle-spacewasm-bundle-verify-summary-v1",
  "valid": true,
  "bundle_identity_blake3": "7121cbbbc2d77b0fea6300cfe2583e5bada46e0d1eef87f55516c016b4a63d84",
  "diagnostics": []
}
```

## Published identities

From `manifest.json` (BLAKE3 of the file:
`d87c401c59be3c386110972e7725f75ffef308a821ceaddbbfba807a2163ec2f`):

| Manifest field | Value |
|---|---|
| `schema` | `mantle-spacewasm-reference-bundle-v1` |
| `profile_id` | `nasa-spacewasm-e24cf093-reference-v1` |
| `bundle_identity_blake3` | `7121cbbbc2d77b0fea6300cfe2583e5bada46e0d1eef87f55516c016b4a63d84` |
| `cohort_identity_blake3` | `fb2c9e84459271828ad6840093c80af359508f47b06125f6741b14a31c9cc103` |

The verifier executable is a single ELF, not a wrapper. Its BLAKE3 is the
measurement of the canonicalized path, as Aspen's `run` takes it:

| Verifier | Value |
|---|---|
| path | `/nix/store/gvb0p21wxwnbl58xcb86scsisk5s1vi6-mantle-spacewasm-reference-bundler-0.1.0/bin/mantle-spacewasm-reference` |
| blake3 | `f2a62bc1b753adbe523dd6b710b0f03d2ee11a0e2cc6416a380c62b2a7a908d1` |

The table lists the Molten ABI fixture members, using their manifest `path`,
`digest_blake3` and `size_bytes`. Each digest was remeasured with `b3sum` and
matches. The eight members that Aspen admits are marked "Aspen".

| `path` | `digest_blake3` | `size_bytes` | Aspen |
|---|---|---|---|
| `fixtures/wasm/molten-abi-roundtrip.wasm` | `2911373bdae40e87c9c2eb90ce968bd471e95e116e508e2682e492c8b4ed680d` | 121 | yes |
| `fixtures/wasm/molten-abi-hostcall.wasm` | `e10f40637925643fa645822f16dcbc1e0e5f97e07eaf24f3ea6da2a1a4261db4` | 174 | yes |
| `fixtures/wasm/molten-abi-invalid-pointer.wasm` | `a8c45ff77179f028745bf524e27bcf7c58af22740dda46e40255c632b6590334` | 117 | yes |
| `fixtures/wasm/molten-abi-invalid-output.wasm` | `306cc0cbfbcd3759dcc61dafd1f522d9b0fa957a6968817b0a7b4e06aec85eb3` | 122 | yes |
| `fixtures/wasm/molten-abi-memory-limit.wasm` | `c101775078108f8ff48a770b2a6614e796f03ceece1792d29a3c024c44ffe028` | 121 | yes |
| `fixtures/wasm/molten-abi-stack-limit.wasm` | `06e50758e0d66020a42d8a26bab062cecfd32c8e17f9dfbbf169ec91abfc0cc0` | 145 | yes |
| `fixtures/wasm/molten-abi-trap.wasm` | `c3bf2a4876a516d275898f0383b2a55068e9f4c946e766f82894f46b7a416d45` | 112 | yes |
| `fixtures/wasm/molten-abi-out-of-fuel.wasm` | `f5f1bb2b053b628f01b948fc033ec9b353f2b8c86b500ca994487bf1d4dda8fc` | 135 | yes |
| `fixtures/wasm/molten-abi-post-dealloc-state.wasm` | `89c4771908d56f51d188363b37596726847d8b1c90f2772cc26c5a12382d4b2c` | 168 | no |
| `fixtures/wasm/molten-host-segments.wasm` | `63d1d6e2da1b619e453e7388bb8445731500056afff7984560ef920aba799732` | 145 | no |

## Consumer pins

Aspen `src/spacewasm/evidence.rs::Trust`. The `octet`, `chaos`,
`octet_profile_identity` and `probe_blake3` fields belong to other producers.

```json
{
  "mantle": {
    "path": "/nix/store/gvb0p21wxwnbl58xcb86scsisk5s1vi6-mantle-spacewasm-reference-bundler-0.1.0/bin/mantle-spacewasm-reference",
    "blake3": "f2a62bc1b753adbe523dd6b710b0f03d2ee11a0e2cc6416a380c62b2a7a908d1"
  },
  "bundle_identity": "7121cbbbc2d77b0fea6300cfe2583e5bada46e0d1eef87f55516c016b4a63d84",
  "cohort_identity": "fb2c9e84459271828ad6840093c80af359508f47b06125f6741b14a31c9cc103"
}
```

ChaosControl `contracts/evidence/examples/spacewasm-full-abi-differential-profile.ncl`
`bundle` record. ChaosControl owns the value of `publication`.

```json
{
  "mantle_change": "materialize-molten-spacewasm-abi",
  "mantle_revision": "<MANTLE_PUBLISHED_REVISION>",
  "bundle_identity_blake3": "7121cbbbc2d77b0fea6300cfe2583e5bada46e0d1eef87f55516c016b4a63d84"
}
```

## Annotated tag

Name: `spacewasm-molten-abi-bundle-7121cbbbc2d7`

Message:

```text
Publish Mantle SpaceWasm Molten ABI reference bundle 7121cbbbc2d7

Release authority: operator decision 2, 2026-11-29 (pushed main commit,
this annotated tag and the recorded bundle identity).
Change: materialize-molten-spacewasm-abi
Profile: nasa-spacewasm-e24cf093-reference-v1
NASA spacewasm revision: e24cf09355a90497148eb5029fdb8e3400bd63e3
bundle_identity_blake3: 7121cbbbc2d77b0fea6300cfe2583e5bada46e0d1eef87f55516c016b4a63d84
cohort_identity_blake3: fb2c9e84459271828ad6840093c80af359508f47b06125f6741b14a31c9cc103
Bundle: /nix/store/938i1dqs5b54s7fm485wzgadspps66fn-mantle-spacewasm-reference-bundle-e24cf09355a90497148eb5029fdb8e3400bd63e3 (leviathan, GC-rooted)
Verifier: /nix/store/gvb0p21wxwnbl58xcb86scsisk5s1vi6-mantle-spacewasm-reference-bundler-0.1.0/bin/mantle-spacewasm-reference
Verifier blake3: f2a62bc1b753adbe523dd6b710b0f03d2ee11a0e2cc6416a380c62b2a7a908d1
Evidence: .cairn/changes/materialize-molten-spacewasm-abi/evidence/publication-2026-11-29.md

Non-claims: producer materialization and byte integrity only; no consumer
ABI, hostcall, memory, trap, stack or fuel outcome; not SpaceWasm
correctness, flight qualification or production readiness.
```

Parent commands, after `main` is fast-forwarded:

```sh
git tag -a spacewasm-molten-abi-bundle-7121cbbbc2d7 -F <message-file> <commit>
git push origin main spacewasm-molten-abi-bundle-7121cbbbc2d7
```

## Rebuild determinism

The bundle's derivation path is the same as in the 2026-10-30 side-branch run
(`938i1dqs…`), but that run recorded identity `774331f6…9f39`. The run's
output is no longer in any reachable store, so the two realizations could not
be compared member by member. The divergence has no identified cause.

On leviathan, `nix build --rebuild` covered the 17 SpaceWasm derivations in the
closure. Two outputs differed from their first build:
`spacewasm-e24cf093…-unit-tests` and `spacewasm-e24cf093…-spectest-address`.
`--keep-failed` comparisons show that only the raw `stdout.txt` and `stderr.txt`
changed: test-event order, the `Compiling` order and timings. In both outputs,
`receipt.json` and `stable-report.json` were byte-identical across the two
builds, and each `receipt.json` is byte-identical to the bundle member
`reports/checks/upstream-{unit-tests,spectest-address}.json`. The rebuild
check passed for the `bundle` derivation itself, and for `generated-fixtures`,
`diagnostic-runner`, the host and wasm libraries, corpora, dependency closure,
toolchain artifacts, profile export, host segments, source archive and bundler.
The `evidence` derivation was not rechecked, because its inputs failed the
rebuild comparison.

These results do not show that a rebuild on another host or at another time
reproduces `7121cbbb…`, and the 2026-10-30 record suggests that it may not.
The published identity therefore names the bytes realized on leviathan.
Consumers must take that GC-rooted store output. A rebuild with a different
identity is not this publication.

## Cairn gates

These ran after this record and the `tasks.md` update, using the pinned Cairn
`github:OnixResearch/cairn/8f5df65624d1a06c3e483febbb877f8d8a8f425c#cairn`
(cairn 0.2.1):

| Command | Result |
|---|---|
| `cairn validate --root .` | exit 0, `valid: true`, 0 diagnostics |
| `cairn gate proposal materialize-molten-spacewasm-abi --root .` | exit 0, `PASS`, 0 issues, receipt `d944ed9a12e71d638cb4049ece0745cde5ac3cf99eeb96d8dbd1f81dd457869c` |
| `cairn gate design materialize-molten-spacewasm-abi --root .` | exit 0, `PASS`, 0 issues, receipt `2c75feae041cbf21058e03e0eab703d83a4c1cb5e2e81fa8e4c6060ffa0669e8` |
| `cairn gate tasks materialize-molten-spacewasm-abi --root .` | exit 0, `PASS`, 0 issues, receipt `41c2e6b6497084590385d2eefae19da15009311b77f97a31042e93aa3ce84f3a` |

After the edits, `anix eval --raw .#spacewasm-reference-bundle.drvPath` still
returns `/nix/store/ijn830r38q5x6g8254afkif4qfhipb7z-…drv`.

## Limits

- These are producer materialization and byte-integrity facts only. No
  consumer ABI, hostcall, memory, trap, stack or fuel scenario ran here;
  Molten, Octet and ChaosControl receipts own those.
- `mantle-spacewasm-reference verify` remeasures the bundle and does not
  authenticate a publication. The authority is the pushed commit plus the tag
  plus this record, under operator decision 2.
- The tag is unsigned unless the parent signs it. No signature claim is made.
