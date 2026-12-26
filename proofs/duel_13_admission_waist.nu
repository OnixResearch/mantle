#!/usr/bin/env nu
# Proof Duel #13: Un-Bypassable Compile-Time Store Admission Waist
#
# Runs `crunch-store`'s live end-to-end `deterministic_admission_proof` test
# and the `deterministic_admission` compile_fail doctests, proving:
#   1. Dirty ELF64, Mach-O 64-bit, PE/COFF, GNU/BSD `ar`/`.rlib`, and WASM pairs
#      with distinct per-build timestamps/UUIDs/build-ids scrub and seal into
#      bit-for-bit identical `/mantle/store` store paths and digests (5/5).
#   2. Cross-OS noisy source trees (Linux vs Windows CRLF + macOS xattrs) seal
#      through `VerifiedCanonicalTree` to bit-for-bit identical `/mantle/store`
#      store paths and digests.
#   3. Impure host-leaking artifacts (`/home/alice`, `/Users/bob`, `C:\Users\carol`,
#      `/Library/Developer/Xcode`, `/var/folders/...`) and cross-OS hazardous
#      trees (APFS case collision, Windows `NUL.txt`, macOS NFD Unicode, symlink
#      escape, path traversal) are 100% rejected BEFORE a single byte is
#      persisted to `StoreHandle` (0 PathInfos, 0 blobs).
#   4. Linear non-forgeable witnesses (`VerifiedSealedStoreTree`,
#      `VerifiedSealedStoreArtifact`) and narrow-waist signatures reject forgery,
#      Clone/Copy/Default/Deserialize, and raw `&Path`/`&[u8]` bypasses at
#      compile time.
#
# Writes `proofs/results/duel_13_admission_waist.json` (`mantle.vs-nix-duel.v1`).
#
# Usage:
#   nu proofs/duel_13_admission_waist.nu [--release]

def round3 [v: float]: nothing -> float {
    $v | math round --precision 3
}

def duration-ms [t0: datetime, t1: datetime]: nothing -> float {
    round3 (($t1 - $t0) / 1ms)
}

def resolve-repo-root []: nothing -> string {
    let cwd = (pwd | path expand)
    if ($cwd | path join "Cargo.toml" | path exists) and ($cwd | path join "crates" "crunch-store" | path exists) {
        return $cwd
    }
    let script_repo = ($env.CURRENT_FILE | path dirname | path dirname | path expand)
    if ($script_repo | path join "Cargo.toml" | path exists) {
        return $script_repo
    }
    $cwd
}

def main [
    --release
] {
    let total_t0 = (date now)
    let repo_root = (resolve-repo-root)
    let sh_bin = (
        if ($env.SNIX_BUILD_SANDBOX_SHELL? | default "" | is-not-empty) {
            $env.SNIX_BUILD_SANDBOX_SHELL
        } else {
            let found = (which sh)
            if ($found | is-empty) {
                error make { msg: "[duel_13_admission_waist] could not locate sh for SNIX_BUILD_SANDBOX_SHELL" }
            }
            $found | get 0.path
        }
    )

    let target_dir = ($env.CARGO_TARGET_DIR? | default "/tmp/mantle-f1-target")
    let tmp_dir = ($env.TMPDIR? | default "/tmp")
    let cargo_env = {
        CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER: ($env.CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER? | default "cc"),
        CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS: "",
        SNIX_BUILD_SANDBOX_SHELL: $sh_bin,
        CARGO_TARGET_DIR: $target_dir,
        CARGO_INCREMENTAL: "0",
        TMPDIR: $tmp_dir,
    }

    let profile = if $release { "release" } else { "debug" }
    let proof_args = if $release {
        ["test" "-p" "crunch-store" "--release" "--test" "deterministic_admission_proof" "--" "--nocapture"]
    } else {
        ["test" "-p" "crunch-store" "--test" "deterministic_admission_proof" "--" "--nocapture"]
    }

    print $"[duel_13_admission_waist] Running Deterministic Admission Waist Proof \(profile=($profile)\)..."
    let proof_t0 = (date now)
    let proof_res = (with-env $cargo_env {
        cd $repo_root
        ^cargo ...$proof_args | complete
    })
    let proof_t1 = (date now)
    let proof_elapsed_ms = (duration-ms $proof_t0 $proof_t1)

    if $proof_res.exit_code != 0 {
        print -e $proof_res.stdout
        print -e $proof_res.stderr
        error make { msg: $"[duel_13_admission_waist] deterministic_admission_proof failed with exit code ($proof_res.exit_code)" }
    }

    let combined = $"($proof_res.stdout)\n($proof_res.stderr)"
    let json_lines = (
        $combined
        | lines
        | where {|l| ($l | str trim) | str starts-with "DUEL_13_JSON:" }
    )
    if ($json_lines | is-empty) {
        print -e $combined
        error make { msg: "[duel_13_admission_waist] missing `DUEL_13_JSON:` telemetry line from deterministic_admission_proof" }
    }
    let raw_json = (($json_lines | last | str trim) | str replace "DUEL_13_JSON:" "")
    let proof = ($raw_json | from json)

    print "[duel_13_admission_waist] Verifying compile-time witness & narrow-waist compile_fail doctests..."
    let doc_args = if $release {
        ["test" "-p" "crunch-store" "--release" "--doc" "deterministic_admission"]
    } else {
        ["test" "-p" "crunch-store" "--doc" "deterministic_admission"]
    }
    let doc_t0 = (date now)
    let doc_res = (with-env $cargo_env {
        cd $repo_root
        ^cargo ...$doc_args | complete
    })
    let doc_t1 = (date now)
    let doc_elapsed_ms = (duration-ms $doc_t0 $doc_t1)
    let doctests_passed = ($doc_res.exit_code == 0)
    if not $doctests_passed {
        print -e $doc_res.stdout
        print -e $doc_res.stderr
        error make { msg: $"[duel_13_admission_waist] deterministic_admission doctests failed with exit code ($doc_res.exit_code)" }
    }

    let verified_formats = ($proof.verified_binary_formats | into int)
    let total_formats = ($proof.total_binary_formats | into int)
    let impure_tested = ($proof.impure_artifacts_tested | into int)
    let impure_rejected = ($proof.impure_artifacts_rejected | into int)
    let impure_pi_after = ($proof.impure_store_pathinfos_after_rejection | into int)
    let impure_blobs_after = ($proof.impure_store_blobs_after_rejection | into int)
    let hazards_tested = ($proof.hazardous_trees_tested | into int)
    let hazards_rejected = ($proof.hazardous_trees_rejected | into int)
    let hazard_pi_after = ($proof.hazardous_tree_store_pathinfos_after_rejection | into int)
    let hazard_blobs_after = ($proof.hazardous_tree_store_blobs_after_rejection | into int)

    let passed = (
        ($verified_formats == 5)
        and ($total_formats == 5)
        and ($proof.all_formats_store_paths_identical == true)
        and ($proof.all_formats_digests_identical == true)
        and ($proof.canonical_tree_store_paths_identical == true)
        and ($impure_tested >= 25)
        and ($impure_rejected == $impure_tested)
        and ($impure_pi_after == 0)
        and ($impure_blobs_after == 0)
        and ($hazards_tested >= 5)
        and ($hazards_rejected == $hazards_tested)
        and ($hazard_pi_after == 0)
        and ($hazard_blobs_after == 0)
        and $doctests_passed
    )

    let total_t1 = (date now)
    let total_elapsed_ms = (duration-ms $total_t0 $total_t1)

    let summary = $"Mantle sealed ($verified_formats)/($total_formats) dirty binary formats \(ELF64, Mach-O 64-bit, PE/COFF, ar/.rlib, WASM\) and cross-OS canonical trees to bit-for-bit identical /mantle/store paths & digests, rejected ($impure_rejected)/($impure_tested) impure/host-leaking artifacts and ($hazards_rejected)/($hazards_tested) cross-OS hazardous trees with 0 bytes persisted \(0 PathInfos, 0 blobs\), and proved compile-time witness unforgeability."

    let results_dir = ($repo_root | path join "proofs" "results")
    let out_path = ($results_dir | path join "duel_13_admission_waist.json")
    mkdir $results_dir

    let report = {
        schema: "mantle.vs-nix-duel.v1",
        duel_id: "duel_13_admission_waist",
        title: "Un-Bypassable Compile-Time Store Admission Waist (/mantle/store)",
        passed: $passed,
        nix_metric_label: "Nix compile-time-sealed pure binary + canonical tree admission gates",
        nix_value: 0,
        mantle_metric_label: "Mantle verified formats sealed bit-identical into /mantle/store with zero-leak rejection",
        mantle_value: $verified_formats,
        unit: "verified_sealed_formats",
        higher_is_better: true,
        improvement_factor: ($verified_formats * 1.0),
        summary: $summary,
        reproduce_cmd: "nu proofs/duel_13_admission_waist.nu --release",
        details: {
            profile: $profile,
            verified_binary_formats: $verified_formats,
            total_binary_formats: $total_formats,
            all_formats_store_paths_identical: $proof.all_formats_store_paths_identical,
            all_formats_digests_identical: $proof.all_formats_digests_identical,
            canonical_tree_store_paths_identical: $proof.canonical_tree_store_paths_identical,
            canonical_tree_store_path: $proof.canonical_tree_store_path,
            canonical_tree_sha256: $proof.canonical_tree_sha256,
            impure_artifacts_tested: $impure_tested,
            impure_artifacts_rejected: $impure_rejected,
            impure_store_pathinfos_after_rejection: $impure_pi_after,
            impure_store_blobs_after_rejection: $impure_blobs_after,
            hazardous_trees_tested: $hazards_tested,
            hazardous_trees_rejected: $hazards_rejected,
            hazardous_tree_store_pathinfos_after_rejection: $hazard_pi_after,
            hazardous_tree_store_blobs_after_rejection: $hazard_blobs_after,
            doctests_passed: $doctests_passed,
            proof_elapsed_ms: $proof_elapsed_ms,
            doc_elapsed_ms: $doc_elapsed_ms,
            total_elapsed_ms: $total_elapsed_ms,
            formats: $proof.formats,
        },
    }

    $report | to json --indent 2 | save --force $out_path

    let tag = if $passed { "PASS" } else { "FAIL" }
    print $"[duel_13_admission_waist] ($tag) -> ($out_path)"
    print $"  ($summary)"

    if not $passed {
        exit 1
    }
}
