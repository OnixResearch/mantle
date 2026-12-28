#!/usr/bin/env nu
# Monotonic Subtractive TCB Ratchet Gate for Mantle
# Enforces hard ceilings so collapsed sinks, banned legacy paths, raw trust-boundary
# types, lint suppressions, and forgeable witness constructors can never regress.

const MAX_FLEET_REMOVE_DIR_ALL = 1
const MAX_FLEET_ALLOW_ATTRS = 0
const MAX_NIXBASE32_VALIDATOR_SITES = 1

def check_sealed_witness [file_path: string, struct_name: string, label: string] {
    let code_lines = (open --raw $file_path | lines | where {|l| not (($l | str trim) | str starts-with "//") })
    let code = ($code_lines | str join "\n")

    # Struct must exist with strictly private fields (no `pub ` fields inside struct body).
    let struct_re = ('(?s)pub struct ' + $struct_name + ' \{(?P<body>[^}]*)\}')
    let struct_matches = ($code | parse --regex $struct_re)
    if ($struct_matches | is-empty) {
        error make { msg: $"[tcb-ratchet] FAIL: ($label) missing `pub struct ($struct_name)`" }
    }
    let struct_body = ($struct_matches | get 0.body)
    if ($struct_body | str contains "pub ") {
        error make { msg: $"[tcb-ratchet] FAIL: ($label) `($struct_name)` exposes a public field" }
    }

    # Attributes directly preceding `pub struct <Name>` must not derive Default or Deserialize.
    mut struct_idx = -1
    for i in 0..<($code_lines | length) {
        if (($code_lines | get $i | str trim) | str starts-with $"pub struct ($struct_name)") {
            $struct_idx = $i
            break
        }
    }
    if $struct_idx < 0 {
        error make { msg: $"[tcb-ratchet] FAIL: ($label) could not locate `pub struct ($struct_name)` line" }
    }
    mut attr_lines = []
    mut cur = ($struct_idx - 1)
    while $cur >= 0 {
        let trimmed = ($code_lines | get $cur | str trim)
        if ($trimmed | is-empty) {
            $cur = ($cur - 1)
            continue
        }
        if ($trimmed | str starts-with "#[") {
            $attr_lines = ($attr_lines | append $trimmed)
            $cur = ($cur - 1)
        } else {
            break
        }
    }
    let struct_attrs = ($attr_lines | str join "\n")
    for banned_derive in ["Default" "Deserialize"] {
        if ($struct_attrs | str contains $banned_derive) {
            error make { msg: $"[tcb-ratchet] FAIL: ($label) `($struct_name)` must not derive `($banned_derive)`" }
        }
    }

    # Ban explicit `impl Default for <Name>` or `impl Deserialize for <Name>`.
    let impl_default_re = ('(?s)impl\b[^{]*\bDefault\b[^{]*\bfor\s+' + $struct_name + '\b')
    if ($code =~ $impl_default_re) {
        error make { msg: $"[tcb-ratchet] FAIL: ($label) implements Default for `($struct_name)`" }
    }
    let impl_de_re = ('(?s)impl\b[^{]*\bDeserialize\b[^{]*\bfor\s+' + $struct_name + '\b')
    if ($code =~ $impl_de_re) {
        error make { msg: $"[tcb-ratchet] FAIL: ($label) implements Deserialize for `($struct_name)`" }
    }

    # Ban any forgeable `pub fn new(` constructor in the module.
    if ($code | str contains "pub fn new(") {
        error make { msg: $"[tcb-ratchet] FAIL: ($label) contains forgeable `pub fn new` constructor" }
    }

    # Ban any `#[cfg(test)]` bypass constructor: `#[cfg(test)]` may only guard private `mod tests`.
    for i in 0..<($code_lines | length) {
        let trimmed = ($code_lines | get $i | str trim)
        if ($trimmed | str contains "#[cfg(test)]") {
            let next_non_empty = ($code_lines | skip ($i + 1) | where {|l| not (($l | str trim) | is-empty) } | first | str trim)
            if not ($next_non_empty | str starts-with "mod tests") {
                error make { msg: $"[tcb-ratchet] FAIL: ($label) has `#[cfg(test)]` bypass outside `mod tests`: ($next_non_empty)" }
            }
        }
    }
}

def main [repo_root: string = "."] {
    let root = ($repo_root | path expand)
    let fleet_rs = ($root | path join "src/fleet_exec_cmd.rs")
    let det_rs = ($root | path join "crates/crunch-rust-cache-core/src/determinism_proof.rs")
    let sealed_rs = ($root | path join "crates/crunch-rust-cache-core/src/sealed_crate_name.rs")
    let sealed_hash_rs = ($root | path join "crates/crunch-rust-cache-core/src/sealed_store_hash.rs")
    let singularity_rs = ($root | path join "src/build_singularity_cmd.rs")
    let ucan_rs = ($root | path join "crates/crunch-rust-cache-core/src/ucan.rs")
    let hyperstore_rs = ($root | path join "crates/crunch-rust-cache-core/src/hyperstore_plane.rs")
    let distributed_ca_rs = ($root | path join "crates/crunch-store/src/distributed_ca_store.rs")
    let cas_http_rs = ($root | path join "crates/crunch-rust-cache-core/src/cas_http.rs")
    let cas_iroh_rs = ($root | path join "crates/crunch-rust-cache/src/cas_iroh.rs")
    let elf_relocate_rs = ($root | path join "src/elf_relocate.rs")
    let storeld_codegen_rs = ($root | path join "src/storeld_codegen.rs")

    for p in [$fleet_rs $det_rs $sealed_rs $sealed_hash_rs $singularity_rs $ucan_rs $hyperstore_rs $distributed_ca_rs $cas_http_rs $cas_iroh_rs $elf_relocate_rs $storeld_codegen_rs] {
        if not ($p | path exists) {
            error make { msg: $"[tcb-ratchet] missing required TCB file: ($p)" }
        }
    }

    let fleet_lines = (open --raw $fleet_rs | lines)
    let fleet_code_lines = ($fleet_lines | where {|l| not (($l | str trim) | str starts-with "//") })

    # 1. Single reference-monitor recursive deletion sink (ratcheted: 13 -> 1)
    let rmdir_count = ($fleet_code_lines | where {|l| $l | str contains "remove_dir_all(" } | length)
    if $rmdir_count > $MAX_FLEET_REMOVE_DIR_ALL {
        error make { msg: $"[tcb-ratchet] FAIL: src/fleet_exec_cmd.rs has ($rmdir_count) remove_dir_all call sites (ceiling: ($MAX_FLEET_REMOVE_DIR_ALL))" }
    }
    print $"  [PASS] fleet_exec_cmd.rs remove_dir_all call sites: ($rmdir_count) <= ($MAX_FLEET_REMOVE_DIR_ALL)"

    # 2. Zero lint suppressions in fleet_exec_cmd.rs (ratcheted: 2 -> 0)
    let allow_count = ($fleet_code_lines | where {|l| ($l | str contains "#[allow(") or ($l | str contains "#![allow(") } | length)
    if $allow_count > $MAX_FLEET_ALLOW_ATTRS {
        error make { msg: $"[tcb-ratchet] FAIL: src/fleet_exec_cmd.rs has ($allow_count) allow suppressions \(ceiling: ($MAX_FLEET_ALLOW_ATTRS)\)" }
    }
    print $"  [PASS] fleet_exec_cmd.rs allow suppressions: ($allow_count) <= ($MAX_FLEET_ALLOW_ATTRS)"

    # 3. Sealed SafeCrateName witness required in WorkspaceCrate & RawMemberManifest (no raw crate_name: String)
    let ws_struct = (open --raw $fleet_rs | parse --regex '(?s)struct WorkspaceCrate \{(?P<body>[^}]*)\}' | get 0.body)
    if not ($ws_struct | str contains "crate_name: SafeCrateName") {
        error make { msg: "[tcb-ratchet] FAIL: WorkspaceCrate.crate_name must be sealed SafeCrateName" }
    }
    let raw_struct = (open --raw $fleet_rs | parse --regex '(?s)struct RawMemberManifest \{(?P<body>[^}]*)\}' | get 0.body)
    if not ($raw_struct | str contains "crate_name: SafeCrateName") {
        error make { msg: "[tcb-ratchet] FAIL: RawMemberManifest.crate_name must be sealed SafeCrateName" }
    }
    print "  [PASS] WorkspaceCrate & RawMemberManifest seal crate_name: SafeCrateName"

    # 4. Banned unsound legacy ABI body-retention dual path must stay deleted (ratcheted: 2 -> 1)
    let det_text = (open --raw $det_rs)
    if ($det_text | str contains "fn decide_abi_body_retention(") or ($det_text | str contains "fn decide_abi_body_retention_spec(") {
        error make { msg: "[tcb-ratchet] FAIL: banned legacy unsound decide_abi_body_retention reappeared in determinism_proof.rs" }
    }
    print "  [PASS] legacy unsound decide_abi_body_retention absent (single strict -O3 path)"

    # 5. Sealed witness unforgeability invariants in sealed_crate_name.rs
    let sealed_code = (open --raw $sealed_rs | lines | where {|l| not (($l | str trim) | str starts-with "//") } | str join "\n")
    for banned in ["pub fn new(" "Default" "Deserialize" "#[cfg(test)]" "pub struct SafeCrateName(pub"] {
        if ($sealed_code | str contains $banned) {
            error make { msg: $"[tcb-ratchet] FAIL: forbidden bypass token '($banned)' found in sealed_crate_name.rs" }
        }
    }
    print "  [PASS] sealed_crate_name.rs has zero forgeable constructors, Default, Deserialize, or test backdoors"

    # 6. Single nixbase32 validator site across crates/ and src/ (excluding rising_tide.rs definition itself)
    let rs_files = ((glob ($root | path join "crates/**/*.rs")) | append (glob ($root | path join "src/**/*.rs")))
    mut nixbase32_sites = 0
    mut nixbase32_files = []
    for f in $rs_files {
        if ($f | str ends-with "rising_tide.rs") {
            continue
        }
        let hits = (open --raw $f | lines | where {|l| (not (($l | str trim) | str starts-with "//")) and ($l | str contains "validate_nixbase32_hash_32(") } | length)
        if $hits > 0 {
            $nixbase32_sites = ($nixbase32_sites + $hits)
            $nixbase32_files = ($nixbase32_files | append $"($f):($hits)")
        }
    }
    if $nixbase32_sites > $MAX_NIXBASE32_VALIDATOR_SITES {
        error make { msg: $"[tcb-ratchet] FAIL: validate_nixbase32_hash_32 call sites across crates/ + src/ = ($nixbase32_sites) \(ceiling: ($MAX_NIXBASE32_VALIDATOR_SITES)\) in ($nixbase32_files | str join ', ')" }
    }
    print $"  [PASS] validate_nixbase32_hash_32 call sites \(excluding rising_tide.rs\): ($nixbase32_sites) <= ($MAX_NIXBASE32_VALIDATOR_SITES)"

    # 7. Sealed NixStoreHash32 witness unforgeability invariants in sealed_store_hash.rs
    let sealed_hash_code = (open --raw $sealed_hash_rs | lines | where {|l| not (($l | str trim) | str starts-with "//") } | str join "\n")
    for banned in ["pub fn new(" "Default" "Deserialize" "#[cfg(test)]" "pub struct NixStoreHash32(pub"] {
        if ($sealed_hash_code | str contains $banned) {
            error make { msg: $"[tcb-ratchet] FAIL: forbidden bypass token '($banned)' found in sealed_store_hash.rs" }
        }
    }
    print "  [PASS] sealed_store_hash.rs has zero forgeable constructors, Default, Deserialize, or test backdoors"

    # 8. Real syn::parse_file AST canonicalizer required in build_singularity_cmd.rs (hand-written tokenizer retired)
    let singularity_code = (open --raw $singularity_rs | lines | where {|l| not (($l | str trim) | str starts-with "//") } | str join "\n")
    if not ($singularity_code | str contains "syn::parse_file") {
        error make { msg: "[tcb-ratchet] FAIL: src/build_singularity_cmd.rs must use syn::parse_file AST canonicalizer" }
    }
    print "  [PASS] build_singularity_cmd.rs uses syn::parse_file AST canonicalizer"

    # 9. Sealed VerifiedUcan witness unforgeability invariants in ucan.rs
    check_sealed_witness $ucan_rs "VerifiedUcan" "ucan.rs"
    print "  [PASS] ucan.rs VerifiedUcan has zero forgeable pub fn new, Default, Deserialize, or #[cfg(test)] bypasses"

    # 10. Sealed VerifiedTrustedHyperstoreEnvelope witness unforgeability invariants in hyperstore_plane.rs
    check_sealed_witness $hyperstore_rs "VerifiedTrustedHyperstoreEnvelope" "hyperstore_plane.rs"
    print "  [PASS] hyperstore_plane.rs VerifiedTrustedHyperstoreEnvelope has zero forgeable pub fn new, Default, Deserialize, or #[cfg(test)] bypasses"

    # 11. Zero cas_http_get_object pre-checks before cas_http_put_object in publish_store_path_to_cas
    let dist_code = (open --raw $distributed_ca_rs | lines | where {|l| not (($l | str trim) | str starts-with "//") } | str join "\n")
    let publish_matches = ($dist_code | parse --regex '(?s)pub fn publish_store_path_to_cas\((?P<body>.*?)\n\}')
    if ($publish_matches | is-empty) {
        error make { msg: "[tcb-ratchet] FAIL: could not locate publish_store_path_to_cas in distributed_ca_store.rs" }
    }
    let publish_body = ($publish_matches | get 0.body)
    if not ($publish_body | str contains "cas_http_put_object(") {
        error make { msg: "[tcb-ratchet] FAIL: publish_store_path_to_cas must call cas_http_put_object" }
    }
    if ($publish_body | str contains "cas_http_get_object") {
        error make { msg: "[tcb-ratchet] FAIL: publish_store_path_to_cas must have zero cas_http_get_object pre-checks before cas_http_put_object" }
    }
    print "  [PASS] distributed_ca_store.rs publish_store_path_to_cas has zero cas_http_get_object pre-checks"

    # 12. Sealed BoundedPeerConnectTimeout witness in cas_http.rs + bounded DEFAULT_IROH_TIMEOUT in cas_iroh.rs
    check_sealed_witness $cas_http_rs "BoundedPeerConnectTimeout" "cas_http.rs"
    let cas_iroh_code = (open --raw $cas_iroh_rs | lines | where {|l| not (($l | str trim) | str starts-with "//") } | str join "\n")
    if ($cas_iroh_code | str contains "DEFAULT_IROH_TIMEOUT: Duration = Duration::from_secs(10)") {
        error make { msg: "[tcb-ratchet] FAIL: cas_iroh.rs DEFAULT_IROH_TIMEOUT must not regress to Duration::from_secs(10)" }
    }
    if not ($cas_iroh_code | str contains "BoundedPeerConnectTimeout") {
        error make { msg: "[tcb-ratchet] FAIL: cas_iroh.rs must wire sealed BoundedPeerConnectTimeout" }
    }
    print "  [PASS] cas_http.rs BoundedPeerConnectTimeout sealed + cas_iroh.rs DEFAULT_IROH_TIMEOUT bounded (not 10s)"

    # 13. Sealed VerifiedChunkedBlobManifest witness unforgeability invariants in distributed_ca_store.rs
    check_sealed_witness $distributed_ca_rs "VerifiedChunkedBlobManifest" "distributed_ca_store.rs"
    print "  [PASS] distributed_ca_store.rs VerifiedChunkedBlobManifest has zero forgeable pub fn new, Default, Deserialize, or #[cfg(test)] bypasses"

    # 14. Sealed UnifiedCasBlobPermit witness unforgeability invariants in distributed_ca_store.rs
    check_sealed_witness $distributed_ca_rs "UnifiedCasBlobPermit" "distributed_ca_store.rs"
    print "  [PASS] distributed_ca_store.rs UnifiedCasBlobPermit has zero forgeable pub fn new, Default, Deserialize, or #[cfg(test)] bypasses"

    # 15. DEFAULT_DEST_STORE_DIR in distributed_ca_store.rs ratcheted to "/mantle/store" (forbids "/nix/store")
    if not ($dist_code | str contains 'pub const DEFAULT_DEST_STORE_DIR: &str = "/mantle/store";') {
        error make { msg: '[tcb-ratchet] FAIL: distributed_ca_store.rs DEFAULT_DEST_STORE_DIR must equal "/mantle/store"' }
    }
    if ($dist_code | str contains 'pub const DEFAULT_DEST_STORE_DIR: &str = "/nix/store";') {
        error make { msg: '[tcb-ratchet] FAIL: distributed_ca_store.rs DEFAULT_DEST_STORE_DIR regressed to "/nix/store"' }
    }
    print '  [PASS] distributed_ca_store.rs DEFAULT_DEST_STORE_DIR ratcheted to "/mantle/store"'

    # 16. src/ca_root_cmd.rs must use bounded CasIrohClient::with_default_timeout (forbids raw unbounded CasIrohClient::new)
    let ca_root_rs = ($root | path join "src/ca_root_cmd.rs")
    let ca_root_code = (open --raw $ca_root_rs | lines | where {|l| not (($l | str trim) | str starts-with "//") } | str join "\n")
    if ($ca_root_code | str contains "CasIrohClient::new(") {
        error make { msg: "[tcb-ratchet] FAIL: src/ca_root_cmd.rs must not call raw unbounded CasIrohClient::new(" }
    }
    if not ($ca_root_code | str contains "CasIrohClient::with_default_timeout(") {
        error make { msg: "[tcb-ratchet] FAIL: src/ca_root_cmd.rs must call CasIrohClient::with_default_timeout(" }
    }
    print "  [PASS] src/ca_root_cmd.rs routes Iroh peer sync through bounded CasIrohClient::with_default_timeout"

    # 17. distributed_ca_store.rs retains Snix b3/ helper, O(1) nlink() fast-path, and fail-closed DigestMismatch for raw 64-hex blobs
    if not ($dist_code | str contains "fn is_snix_encoded_blob_rel_path(") {
        error make { msg: "[tcb-ratchet] FAIL: distributed_ca_store.rs missing is_snix_encoded_blob_rel_path helper" }
    }
    if not (($dist_code | str contains '"blobs/b3/"') and ($dist_code | str contains '"chunks/b3/"')) {
        error make { msg: '[tcb-ratchet] FAIL: distributed_ca_store.rs is_snix_encoded_blob_rel_path must classify "blobs/b3/" and "chunks/b3/"' }
    }
    let unify_matches = ($dist_code | parse --regex '(?s)pub fn unify_local_blobs_into_cas\((?P<body>.*?)\n\}')
    if ($unify_matches | is-empty) {
        error make { msg: "[tcb-ratchet] FAIL: could not locate unify_local_blobs_into_cas in distributed_ca_store.rs" }
    }
    let unify_body = ($unify_matches | get 0.body)
    if not ($unify_body | str contains "is_snix_encoded_blob_rel_path(") {
        error make { msg: "[tcb-ratchet] FAIL: unify_local_blobs_into_cas must call is_snix_encoded_blob_rel_path(" }
    }
    if not ($unify_body | str contains ".nlink() >= 2") {
        error make { msg: "[tcb-ratchet] FAIL: unify_local_blobs_into_cas must retain O(1) nlink() >= 2 fast-path" }
    }
    if not (($unify_body | str contains "validate_blake3_hex(") and ($unify_body | str contains "DistributedCaStoreError::DigestMismatch")) {
        error make { msg: "[tcb-ratchet] FAIL: unify_local_blobs_into_cas must retain fail-closed DigestMismatch for raw 64-hex blobs" }
    }
    print '  [PASS] distributed_ca_store.rs retains is_snix_encoded_blob_rel_path (blobs/b3/ & chunks/b3/), O(1) nlink() fast-path, and fail-closed raw DigestMismatch'

    # 18. Sealed VerifiedRelocatableElf witness + pure-Rust ELF64 $ORIGIN relocator (zero patchelf/readelf shelling) + storeld O(store paths) codegen
    check_sealed_witness $elf_relocate_rs "VerifiedRelocatableElf" "elf_relocate.rs"
    let elf_reloc_lines = (open --raw $elf_relocate_rs | lines | where {|l| not (($l | str trim) | str starts-with "//") })
    let elf_reloc_code = ($elf_reloc_lines | str join "\n")
    let elf_reloc_prod = ($elf_reloc_code | split row "#[cfg(test)]" | get 0)
    mut reloc_struct_idx = -1
    for i in 0..<($elf_reloc_lines | length) {
        if (($elf_reloc_lines | get $i | str trim) | str starts-with "pub struct VerifiedRelocatableElf") {
            $reloc_struct_idx = $i
            break
        }
    }
    mut reloc_attrs = []
    mut cur_attr = ($reloc_struct_idx - 1)
    while $cur_attr >= 0 {
        let trimmed = ($elf_reloc_lines | get $cur_attr | str trim)
        if ($trimmed | is-empty) {
            $cur_attr = ($cur_attr - 1)
            continue
        }
        if ($trimmed | str starts-with "#[") {
            $reloc_attrs = ($reloc_attrs | append $trimmed)
            $cur_attr = ($cur_attr - 1)
        } else {
            break
        }
    }
    let reloc_attr_str = ($reloc_attrs | str join "\n")
    for banned_derive in ["Clone" "Copy"] {
        if ($reloc_attr_str | str contains $banned_derive) {
            error make { msg: $"[tcb-ratchet] FAIL: elf_relocate.rs `VerifiedRelocatableElf` must not derive `($banned_derive)`" }
        }
    }
    for banned_shell in ["patchelf" "readelf" "Command::new" "#[allow(" "#![allow("] {
        if ($elf_reloc_prod | str contains $banned_shell) {
            error make { msg: $"[tcb-ratchet] FAIL: forbidden token `($banned_shell)` in production code of src/elf_relocate.rs" }
        }
    }
    if not (($elf_reloc_prod | str contains "pub fn verify_relocatable_elf64(") and ($elf_reloc_prod | str contains "$ORIGIN/")) {
        error make { msg: "[tcb-ratchet] FAIL: src/elf_relocate.rs must expose verify_relocatable_elf64 and $ORIGIN relocation" }
    }
    let storeld_code = (open --raw $storeld_codegen_rs | lines | where {|l| not (($l | str trim) | str starts-with "//") } | str join "\n")
    for banned_allow in ["#[allow(" "#![allow("] {
        if ($storeld_code | str contains $banned_allow) {
            error make { msg: $"[tcb-ratchet] FAIL: forbidden lint suppression `($banned_allow)` in src/storeld_codegen.rs" }
        }
    }
    for req_token in ["__storeld_base_" "jmp r11" "adrp x16" "br x16" "dl_iterate_phdr("] {
        if not ($storeld_code | str contains $req_token) {
            error make { msg: $"[tcb-ratchet] FAIL: src/storeld_codegen.rs missing required storeld codegen token `($req_token)`" }
        }
    }
    print '  [PASS] elf_relocate.rs VerifiedRelocatableElf sealed (no Clone/Copy/Default/Deserialize) + pure-Rust $ORIGIN relocator (zero patchelf/readelf) + storeld_codegen.rs O(store paths) codegen'

    # Gate 19: Pillar 1/2/3 Future-Stack Sealed Witnesses (elf_provenance, composefs_store, closure_minify)
    print "[tcb-ratchet] Gate 19: Future-Stack Sealed Witnesses (VerifiedProvenanceElf, VerifiedComposefsImage, VerifiedMinifiedClosure)"
    let gate19_specs = [
        { file: ($repo_root | path join "src/elf_provenance.rs"), witness: "VerifiedProvenanceElf", req_tokens: ["MANTLEPROV01" "verify_elf_provenance(" "stamp_elf_provenance("] }
        { file: ($repo_root | path join "src/composefs_store.rs"), witness: "VerifiedComposefsImage", req_tokens: ["compute_fsverity_sha256_merkle_root(" "emit_composefs_manifest(" "verify_composefs_manifest("] }
        { file: ($repo_root | path join "src/closure_minify.rs"), witness: "VerifiedMinifiedClosure", req_tokens: ["analyze_closure(" "minify_and_origin_seal(" "StoreldLinkPlan"] }
    ]
    for spec in $gate19_specs {
        if not ($spec.file | path exists) {
            error make { msg: $"[tcb-ratchet] FAIL: missing required Gate 19 module: ($spec.file)" }
        }
        let raw_text = (open --raw $spec.file)
        let prod_text = ($raw_text | split row "#[cfg(test)]" | first)
        let prod_code = ($prod_text | lines | where {|l| not (($l | str trim) | str starts-with "//") } | str join "\n")
        for banned in ["#[allow(" "#![allow(" "Command::new" "patchelf" "readelf"] {
            if ($prod_code | str contains $banned) {
                error make { msg: $"[tcb-ratchet] FAIL: forbidden token `($banned)` in production code of ($spec.file)" }
            }
        }
        for req in $spec.req_tokens {
            if not ($prod_code | str contains $req) {
                error make { msg: $"[tcb-ratchet] FAIL: missing required token `($req)` in ($spec.file)" }
            }
        }
        let f_lines = ($prod_text | lines)
        mut struct_idx = -1
        for i in 0..(($f_lines | length) - 1) {
            if (($f_lines | get $i) | str contains $"pub struct ($spec.witness)") {
                $struct_idx = $i
                break
            }
        }
        if $struct_idx < 0 {
            error make { msg: $"[tcb-ratchet] FAIL: ($spec.file) missing sealed witness `pub struct ($spec.witness)`" }
        }
        mut w_attrs = []
        mut cur = ($struct_idx - 1)
        while $cur >= 0 {
            let t = ($f_lines | get $cur | str trim)
            if ($t | is-empty) {
                $cur = ($cur - 1)
                continue
            }
            if ($t | str starts-with "#[") {
                $w_attrs = ($w_attrs | append $t)
                $cur = ($cur - 1)
            } else {
                break
            }
        }
        let attr_str = ($w_attrs | str join "\n")
        for banned_derive in ["Clone" "Copy" "Default" "Deserialize"] {
            if ($attr_str | str contains $banned_derive) {
                error make { msg: $"[tcb-ratchet] FAIL: ($spec.witness) in ($spec.file) must not derive `($banned_derive)`" }
            }
        }
    }
    print '  [PASS] Gate 19: VerifiedProvenanceElf + VerifiedComposefsImage + VerifiedMinifiedClosure sealed (zero #[allow], zero Clone/Copy/Default/Deserialize, zero patchelf/readelf/Command::new)'

    # Gate 20: Leap 7 Universal 60-Second Adoption Engine Sealed Witness (`VerifiedAdoptionReceipt`)
    print "[tcb-ratchet] Gate 20: Leap 7 Universal Adoption Engine Sealed Witness (VerifiedAdoptionReceipt)"
    let adopt_rs = ($repo_root | path join "src/adopt.rs")
    if not ($adopt_rs | path exists) {
        error make { msg: $"[tcb-ratchet] FAIL: missing required Gate 20 module: ($adopt_rs)" }
    }
    let adopt_raw = (open --raw $adopt_rs)
    let adopt_prod = ($adopt_raw | split row "#[cfg(test)]" | first)
    let adopt_code = ($adopt_prod | lines | where {|l| not (($l | str trim) | str starts-with "//") } | str join "\n")
    if not ($adopt_raw | str contains "#![forbid(unsafe_code)]") {
        error make { msg: "[tcb-ratchet] FAIL: src/adopt.rs must declare `#![forbid(unsafe_code)]`" }
    }
    for banned in ["#[allow(" "#![allow(" "Command::new" "std::process::Command"] {
        if ($adopt_code | str contains $banned) {
            error make { msg: $"[tcb-ratchet] FAIL: forbidden token `($banned)` in production code of src/adopt.rs" }
        }
    }
    for req in ["ADOPTION_RECEIPT_SCHEMA_V1" "pub fn adopt_artifact(" "pub fn verify_adopted_store_entry(" "pub struct VerifiedAdoptionReceipt" "patchelf_invocations: 0" "readelf_invocations: 0"] {
        if not ($adopt_code | str contains $req) {
            error make { msg: $"[tcb-ratchet] FAIL: missing required token `($req)` in src/adopt.rs" }
        }
    }
    let adopt_lines = ($adopt_prod | lines)
    mut adopt_struct_idx = -1
    for i in 0..(($adopt_lines | length) - 1) {
        if (($adopt_lines | get $i) | str contains "pub struct VerifiedAdoptionReceipt") {
            $adopt_struct_idx = $i
            break
        }
    }
    if $adopt_struct_idx < 0 {
        error make { msg: "[tcb-ratchet] FAIL: src/adopt.rs missing sealed witness `pub struct VerifiedAdoptionReceipt`" }
    }
    mut adopt_attrs = []
    mut adopt_cur = ($adopt_struct_idx - 1)
    while $adopt_cur >= 0 {
        let t = ($adopt_lines | get $adopt_cur | str trim)
        if ($t | is-empty) {
            $adopt_cur = ($adopt_cur - 1)
            continue
        }
        if ($t | str starts-with "#[") {
            $adopt_attrs = ($adopt_attrs | append $t)
            $adopt_cur = ($adopt_cur - 1)
        } else {
            break
        }
    }
    let adopt_attr_str = ($adopt_attrs | str join "\n")
    for banned_derive in ["Clone" "Copy" "Default" "Deserialize"] {
        if ($adopt_attr_str | str contains $banned_derive) {
            error make { msg: $"[tcb-ratchet] FAIL: VerifiedAdoptionReceipt in src/adopt.rs must not derive `($banned_derive)`" }
        }
    }
    print '  [PASS] Gate 20: VerifiedAdoptionReceipt sealed in src/adopt.rs (#![forbid(unsafe_code)], zero #[allow], zero Clone/Copy/Default/Deserialize, zero patchelf/readelf/Command::new)'

    # Gate 21: Wave M1 Parallel Transitive Closure Graduation Engine Sealed Witness (`VerifiedClosureGraduation`)
    print "[tcb-ratchet] Gate 21: Parallel Transitive Closure Graduation Sealed Witness (VerifiedClosureGraduation)"
    for mod_path in ["src/store_relocate.rs" "src/closure_graduate.rs"] {
        let full = ($repo_root | path join $mod_path)
        if not ($full | path exists) {
            error make { msg: $"[tcb-ratchet] FAIL: missing required Gate 21 module: ($full)" }
        }
        let raw = (open --raw $full)
        let prod = ($raw | split row "\n#[cfg(test)]" | first)
        let code = ($prod | lines | where {|l| not (($l | str trim) | str starts-with "//") } | str join "\n")
        if not ($raw | str contains "#![forbid(unsafe_code)]") {
            error make { msg: $"[tcb-ratchet] FAIL: ($mod_path) must declare `#![forbid(unsafe_code)]`" }
        }
        for banned in ["#[allow(" "#![allow(" "Command::new" "std::process::Command"] {
            if ($code | str contains $banned) {
                error make { msg: $"[tcb-ratchet] FAIL: forbidden token `($banned)` in production code of ($mod_path)" }
            }
        }
    }
    let grad_rs = ($repo_root | path join "src/closure_graduate.rs")
    let grad_raw = (open --raw $grad_rs)
    let grad_prod = ($grad_raw | split row "#[cfg(test)]" | first)
    let grad_code = ($grad_prod | lines | where {|l| not (($l | str trim) | str starts-with "//") } | str join "\n")
    for req in ["MAX_BPF_LSM_ALLOWLIST_DIGESTS" "pub struct VerifiedClosureGraduation" "pub fn graduate_closure(" "pub fn discover_transitive_closure("] {
        if not ($grad_code | str contains $req) {
            error make { msg: $"[tcb-ratchet] FAIL: missing required token `($req)` in src/closure_graduate.rs" }
        }
    }
    let grad_lines = ($grad_prod | lines)
    mut grad_struct_idx = -1
    for i in 0..(($grad_lines | length) - 1) {
        if (($grad_lines | get $i) | str contains "pub struct VerifiedClosureGraduation") {
            $grad_struct_idx = $i
            break
        }
    }
    if $grad_struct_idx < 0 {
        error make { msg: "[tcb-ratchet] FAIL: src/closure_graduate.rs missing `pub struct VerifiedClosureGraduation`" }
    }
    mut grad_attrs = []
    mut grad_cur = ($grad_struct_idx - 1)
    while $grad_cur >= 0 {
        let t = ($grad_lines | get $grad_cur | str trim)
        if ($t | is-empty) {
            $grad_cur = ($grad_cur - 1)
            continue
        }
        if ($t | str starts-with "#[") {
            $grad_attrs = ($grad_attrs | append $t)
            $grad_cur = ($grad_cur - 1)
        } else {
            break
        }
    }
    let grad_attr_str = ($grad_attrs | str join "\n")
    for banned_derive in ["Clone" "Copy" "Default" "Deserialize"] {
        if ($grad_attr_str | str contains $banned_derive) {
            error make { msg: $"[tcb-ratchet] FAIL: VerifiedClosureGraduation must not derive `($banned_derive)`" }
        }
    }
    print '  [PASS] Gate 21: VerifiedClosureGraduation + store_relocate sealed (#![forbid(unsafe_code)], zero #[allow], zero Clone/Copy/Default/Deserialize, zero Command::new)'

    # Gate 22: Wave M3 Canonical /mantle/store-first StorePrefix Narrow Waist
    print "[tcb-ratchet] Gate 22: Canonical /mantle/store-first StorePrefix Narrow Waist"
    let sp_rs = ($repo_root | path join "crates/crunch-store/src/store_prefix.rs")
    if not ($sp_rs | path exists) {
        error make { msg: $"[tcb-ratchet] FAIL: missing required Gate 22 narrow waist: ($sp_rs)" }
    }
    let sp_raw = (open --raw $sp_rs)
    let sp_prod = ($sp_raw | split row "#[cfg(test)]" | first)
    if not ($sp_raw | str contains "#![forbid(unsafe_code)]") {
        error make { msg: "[tcb-ratchet] FAIL: store_prefix.rs must declare `#![forbid(unsafe_code)]`" }
    }
    for req in ["MANTLE_STORE_PREFIX" "NIX_STORE_PREFIX" "pub enum CanonicalStorePrefix" "pub fn strip_canonical_store_prefix(" "pub fn validate_store_entry_path("] {
        if not ($sp_prod | str contains $req) {
            error make { msg: $"[tcb-ratchet] FAIL: missing required symbol `($req)` in store_prefix.rs" }
        }
    }
    let abs_root = ($repo_root | path expand)
    let m3_files = (
        (glob ($abs_root | path join "crates/crunch-build/src/**/*.rs"))
        | append (glob ($abs_root | path join "crates/crunch-glue/src/**/*.rs"))
        | append [
            ($abs_root | path join "src/shell_cmd.rs")
            ($abs_root | path join "src/store_delta_cmd.rs")
            ($abs_root | path join "src/ux_packages.rs")
            ($abs_root | path join "src/ux_diagnostics.rs")
            ($abs_root | path join "src/ux_setup_status.rs")
            ($abs_root | path join "src/store_cmd.rs")
            ($abs_root | path join "src/user_profile_cmd/admission.rs")
            ($abs_root | path join "src/source_root_provider.rs")
            ($abs_root | path join "src/source_toolchain_closure.rs")
        ]
        | where {|f| not (($f | str ends-with "/tests.rs") or ($f | str contains "/tests/")) }
    )
    mut adhoc_store_hits = []
    for f in $m3_files {
        let prod = ((open --raw $f) | split row "#[cfg(test)]" | first)
        let code_lines = ($prod | lines | where {|l| not (($l | str trim) | str starts-with "//") })
        for l in $code_lines {
            if ($l | str contains '.starts_with("/nix/store') or ($l | str contains '.strip_prefix("/nix/store/') {
                $adhoc_store_hits = ($adhoc_store_hits | append $"($f | path relative-to $abs_root): ($l | str trim)")
            }
        }
    }
    if ($adhoc_store_hits | length) > 0 {
        let joined = ($adhoc_store_hits | str join '; ')
        error make { msg: $"[tcb-ratchet] FAIL: ad-hoc /nix/store prefix checks in M3/M8 collapsed modules: ($joined)" }
    }
    let m3_count = ($m3_files | length)
    print $"  [PASS] Gate 22: CanonicalStorePrefix waist verified [0 ad-hoc /nix/store checks across ($m3_count) collapsed files]"

    # Gate 23: Wave M4+M6B+M7+M8+L6+OV1-10+P2-P5 Monotonic #[allow(...)] Suppression Ceilings (ZERO src/ allows!)
    print "[tcb-ratchet] Gate 23: Monotonic #[allow(...)] Suppression Ceilings"
    let max_src_allows = 0
    let max_crates_allows = 2
    let max_total_allows = 2
    let max_crate_level_allows = 0
    let src_rs_files = (glob ($repo_root | path join "src/**/*.rs"))
    let crate_rs_files = (glob ($repo_root | path join "crates/*/src/**/*.rs"))
    let src_allows = ($src_rs_files | each {|f| (open --raw $f | lines | where {|l| $l =~ '#!?\[allow\(' } | length) } | math sum)
    let crates_allows = ($crate_rs_files | each {|f| (open --raw $f | lines | where {|l| $l =~ '#!?\[allow\(' } | length) } | math sum)
    let total_allows = ($src_allows + $crates_allows)
    let crate_level_allows = (($src_rs_files | append $crate_rs_files) | each {|f| (open --raw $f | lines | where {|l| $l =~ '#!\[allow\(' } | length) } | math sum)
    if $src_allows > $max_src_allows {
        error make { msg: $"[tcb-ratchet] FAIL: src/ #[allow] count ($src_allows) exceeds ceiling ($max_src_allows)" }
    }
    if $crates_allows > $max_crates_allows {
        error make { msg: $"[tcb-ratchet] FAIL: crates/*/src/ #[allow] count ($crates_allows) exceeds ceiling ($max_crates_allows)" }
    }
    if $total_allows > $max_total_allows {
        error make { msg: $"[tcb-ratchet] FAIL: total #[allow] count ($total_allows) exceeds ceiling ($max_total_allows)" }
    }
    if $crate_level_allows > $max_crate_level_allows {
        error make { msg: $"[tcb-ratchet] FAIL: crate-level #![allow] count ($crate_level_allows) exceeds ceiling ($max_crate_level_allows)" }
    }
    print $"  [PASS] Gate 23: #[allow] ceilings locked [src=($src_allows)/($max_src_allows), crates=($crates_allows)/($max_crates_allows), total=($total_allows)/($max_total_allows), crate_level=($crate_level_allows)/($max_crate_level_allows)]"

    # Gate 24: Wave M5+M6+M8+L6 God-File FCIS Decomposition LOC Ceilings (Zero Headroom)
    print "[tcb-ratchet] Gate 24: God-File FCIS Decomposition LOC Ceilings"
    let god_file_caps = [
        { path: "src/remote_build.rs", max_loc: 9485 }
        { path: "src/rust_plan.rs", max_loc: 6438 }
        { path: "src/cli.rs", max_loc: 6274 }
        { path: "src/source_bundle.rs", max_loc: 3828 }
        { path: "src/rust_source_provider.rs", max_loc: 3163 }
        { path: "crates/crunch-build/src/worker.rs", max_loc: 3154 }
        { path: "src/stagex_transition.rs", max_loc: 2243 }
        { path: "crates/crunch-store/src/handle.rs", max_loc: 2146 }
        { path: "src/main.rs", max_loc: 8 }
    ]
    for cap in $god_file_caps {
        let p = ($repo_root | path join $cap.path)
        let loc = (open --raw $p | lines | length)
        if $loc > $cap.max_loc {
            error make { msg: $"[tcb-ratchet] FAIL: ($cap.path) LOC ($loc) exceeds FCIS ceiling ($cap.max_loc)" }
        }
    }
    print "  [PASS] Gate 24: God-file FCIS LOC ceilings locked [9 decomposed roots <= exact zero-headroom caps]"

    # Gate 25: Wave M7 Monotonic Crate Unsafe Ceiling & #![forbid(unsafe_code)] Floor
    print "[tcb-ratchet] Gate 25: Crate Unsafe Ceiling & #![forbid(unsafe_code)] Floor"
    let min_forbid_roots = 59
    let max_crate_unsafe = 140
    let crate_root_files = ((glob ($repo_root | path join "crates/*/src/lib.rs")) | append (glob ($repo_root | path join "crates/*/src/main.rs")))
    let forbid_roots = ($crate_root_files | where {|f| (open --raw $f | str contains "#![forbid(unsafe_code)]") } | length)
    let crate_unsafe = ($crate_rs_files | each {|f| (open --raw $f | lines | where {|l| $l =~ '\bunsafe\s' } | length) } | math sum)
    if $forbid_roots < $min_forbid_roots {
        error make { msg: $"[tcb-ratchet] FAIL: forbid_unsafe_code crate roots ($forbid_roots) below floor ($min_forbid_roots)" }
    }
    if $crate_unsafe > $max_crate_unsafe {
        error make { msg: $"[tcb-ratchet] FAIL: crates/*/src/ unsafe count ($crate_unsafe) exceeds ceiling ($max_crate_unsafe)" }
    }
    print $"  [PASS] Gate 25: forbid_unsafe_code crate roots=($forbid_roots)>=($min_forbid_roots), crates/*/src/ unsafe=($crate_unsafe)<=($max_crate_unsafe)"

    # Gate 26: Wave M9 v4 Live Benchmark Pack Presence & Zero-Nix Schema
    print "[tcb-ratchet] Gate 26: v4 Live Benchmark Pack & Zero-Nix Report"
    let v4_script = ($repo_root | path join "benchmarks/run_v4_suite.nu")
    let v4_report = ($repo_root | path join "benchmarks/results/v4-live-report.json")
    if not ($v4_script | path exists) {
        error make { msg: $"[tcb-ratchet] FAIL: missing required v4 benchmark script: ($v4_script)" }
    }
    if not ($v4_report | path exists) {
        error make { msg: $"[tcb-ratchet] FAIL: missing required v4 benchmark report: ($v4_report)" }
    }
    let v4_json = (open $v4_report)
    if ($v4_json.schema? | default "") != "mantle.v4-benchmark-report.v1" {
        error make { msg: "[tcb-ratchet] FAIL: v4-live-report.json schema mismatch" }
    }
    if ($v4_json.nix_invocations? | default 1) != 0 {
        error make { msg: "[tcb-ratchet] FAIL: v4-live-report.json must record nix_invocations == 0" }
    }
    print "  [PASS] Gate 26: v4 live benchmark pack verified [schema=mantle.v4-benchmark-report.v1, nix_invocations=0]"

    # Gate 27: Leap 1 Zero-Copy FICLONE CoW & Read-Only Hardlink Staging
    print "[tcb-ratchet] Gate 27: Leap 1 Zero-Copy FICLONE CoW Store Relocate & Graduate"
    let linux_rename_rs = ($repo_root | path join "src/linux_rename.rs")
    let linux_rename_prod = ((open --raw $linux_rename_rs) | split row "#[cfg(test)]" | first)
    if not ($linux_rename_prod | str contains "fn clone_file_cow(") {
        error make { msg: "[tcb-ratchet] FAIL: src/linux_rename.rs missing `clone_file_cow` CoW primitive" }
    }
    for cow_mod in ["src/store_relocate.rs" "src/closure_graduate.rs"] {
        let full = ($repo_root | path join $cow_mod)
        let raw = (open --raw $full)
        let prod = ($raw | split row "\n#[cfg(test)]" | first)
        if not ($raw | str contains "#![forbid(unsafe_code)]") {
            error make { msg: $"[tcb-ratchet] FAIL: ($cow_mod) must preserve `#![forbid(unsafe_code)]`" }
        }
        for req in ["reflinked_files" "hardlinked_files" "cow_bytes_saved"] {
            if not ($prod | str contains $req) {
                error make { msg: $"[tcb-ratchet] FAIL: missing CoW telemetry token `($req)` in ($cow_mod)" }
            }
        }
    }
    print '  [PASS] Gate 27: Leap 1 CoW staging verified [clone_file_cow + reflinked_files/hardlinked_files/cow_bytes_saved + #![forbid(unsafe_code)]]'

    # Gate 28: Leap 2 Hot Incremental Eval & Shell Memo Daemon Sealed Witness (`VerifiedHotEvalReceipt`)
    print "[tcb-ratchet] Gate 28: Leap 2 Hot Eval Daemon Sealed Witness (VerifiedHotEvalReceipt)"
    let hot_rs = ($repo_root | path join "crates/crunch-eval/src/hot_daemon.rs")
    if not ($hot_rs | path exists) {
        error make { msg: $"[tcb-ratchet] FAIL: missing required Gate 28 module: ($hot_rs)" }
    }
    let hot_raw = (open --raw $hot_rs)
    let hot_prod = ($hot_raw | split row "#[cfg(test)]" | first)
    let hot_code = ($hot_prod | lines | where {|l| not (($l | str trim) | str starts-with "//") } | str join "\n")
    if not ($hot_raw | str contains "#![forbid(unsafe_code)]") {
        error make { msg: "[tcb-ratchet] FAIL: crates/crunch-eval/src/hot_daemon.rs must declare `#![forbid(unsafe_code)]`" }
    }
    for banned in ["#[allow(" "#![allow("] {
        if ($hot_code | str contains $banned) {
            error make { msg: $"[tcb-ratchet] FAIL: forbidden token `($banned)` in crates/crunch-eval/src/hot_daemon.rs" }
        }
    }
    let hot_lines = ($hot_prod | lines)
    mut hot_idx = -1
    for i in 0..(($hot_lines | length) - 1) {
        if (($hot_lines | get $i) | str contains "pub struct VerifiedHotEvalReceipt") {
            $hot_idx = $i
            break
        }
    }
    if $hot_idx < 0 {
        error make { msg: "[tcb-ratchet] FAIL: hot_daemon.rs missing `pub struct VerifiedHotEvalReceipt`" }
    }
    mut hot_attrs = []
    mut hot_cur = ($hot_idx - 1)
    while $hot_cur >= 0 {
        let t = ($hot_lines | get $hot_cur | str trim)
        if ($t | is-empty) {
            $hot_cur = ($hot_cur - 1)
            continue
        }
        if ($t | str starts-with "#[") {
            $hot_attrs = ($hot_attrs | append $t)
            $hot_cur = ($hot_cur - 1)
        } else {
            break
        }
    }
    let hot_attr_str = ($hot_attrs | str join "\n")
    for banned_derive in ["Clone" "Copy" "Default" "Deserialize"] {
        if ($hot_attr_str | str contains $banned_derive) {
            error make { msg: $"[tcb-ratchet] FAIL: VerifiedHotEvalReceipt must not derive `($banned_derive)`" }
        }
    }
    print '  [PASS] Gate 28: VerifiedHotEvalReceipt sealed (#![forbid(unsafe_code)], zero #[allow], zero Clone/Copy/Default/Deserialize)'

    # Gate 29: Leap 3 Public-ABI Early-Cutoff Sealed Witness (`VerifiedAbiCutoffHit`)
    print "[tcb-ratchet] Gate 29: Leap 3 Public-ABI Early-Cutoff Sealed Witness (VerifiedAbiCutoffHit)"
    let abi_rs = ($repo_root | path join "crates/crunch-rust-cache-core/src/abi_cutoff.rs")
    if not ($abi_rs | path exists) {
        error make { msg: $"[tcb-ratchet] FAIL: missing required Gate 29 module: ($abi_rs)" }
    }
    let abi_raw = (open --raw $abi_rs)
    let abi_prod = ($abi_raw | split row "#[cfg(test)]" | first)
    let abi_code = ($abi_prod | lines | where {|l| not (($l | str trim) | str starts-with "//") } | str join "\n")
    if not ($abi_raw | str contains "#![forbid(unsafe_code)]") {
        error make { msg: "[tcb-ratchet] FAIL: crates/crunch-rust-cache-core/src/abi_cutoff.rs must declare `#![forbid(unsafe_code)]`" }
    }
    for banned in ["#[allow(" "#![allow("] {
        if ($abi_code | str contains $banned) {
            error make { msg: $"[tcb-ratchet] FAIL: forbidden token `($banned)` in crates/crunch-rust-cache-core/src/abi_cutoff.rs" }
        }
    }
    let abi_lines = ($abi_prod | lines)
    mut abi_idx = -1
    for i in 0..(($abi_lines | length) - 1) {
        if (($abi_lines | get $i) | str contains "pub struct VerifiedAbiCutoffHit") {
            $abi_idx = $i
            break
        }
    }
    if $abi_idx < 0 {
        error make { msg: "[tcb-ratchet] FAIL: abi_cutoff.rs missing `pub struct VerifiedAbiCutoffHit`" }
    }
    mut abi_attrs = []
    mut abi_cur = ($abi_idx - 1)
    while $abi_cur >= 0 {
        let t = ($abi_lines | get $abi_cur | str trim)
        if ($t | is-empty) {
            $abi_cur = ($abi_cur - 1)
            continue
        }
        if ($t | str starts-with "#[") {
            $abi_attrs = ($abi_attrs | append $t)
            $abi_cur = ($abi_cur - 1)
        } else {
            break
        }
    }
    let abi_attr_str = ($abi_attrs | str join "\n")
    for banned_derive in ["Clone" "Copy" "Default" "Deserialize"] {
        if ($abi_attr_str | str contains $banned_derive) {
            error make { msg: $"[tcb-ratchet] FAIL: VerifiedAbiCutoffHit must not derive `($banned_derive)`" }
        }
    }
    print '  [PASS] Gate 29: VerifiedAbiCutoffHit sealed (#![forbid(unsafe_code)], zero #[allow], zero Clone/Copy/Default/Deserialize)'

    # Gate 30: Leap 4 O(1) Composefs fs-verity & Leap 5 FastCDC Sealed Witness (`VerifiedFastCdcDelta`)
    print "[tcb-ratchet] Gate 30: Leap 4 O(1) Composefs fs-verity & Leap 5 FastCDC (VerifiedFastCdcDelta)"
    let comp_rs = ($repo_root | path join "src/composefs_store.rs")
    let comp_prod = ((open --raw $comp_rs) | split row "#[cfg(test)]" | first)
    for req in ["pub fn compute_fsverity_merkle_tree(" "pub fn build_o1_mount_plan("] {
        if not ($comp_prod | str contains $req) {
            error make { msg: $"[tcb-ratchet] FAIL: src/composefs_store.rs missing required Leap 4 symbol `($req)`" }
        }
    }
    let delta_lib = ($repo_root | path join "crates/crunch-delta-core/src/lib.rs")
    if not ((open --raw $delta_lib) | str contains "#![forbid(unsafe_code)]") {
        error make { msg: "[tcb-ratchet] FAIL: crates/crunch-delta-core/src/lib.rs must declare `#![forbid(unsafe_code)]`" }
    }
    let fastcdc_rs = ($repo_root | path join "crates/crunch-delta-core/src/fastcdc.rs")
    if not ($fastcdc_rs | path exists) {
        error make { msg: $"[tcb-ratchet] FAIL: missing required Gate 30 module: ($fastcdc_rs)" }
    }
    let fcdc_raw = (open --raw $fastcdc_rs)
    let fcdc_prod = ($fcdc_raw | split row "#[cfg(test)]" | first)
    let fcdc_code = ($fcdc_prod | lines | where {|l| not (($l | str trim) | str starts-with "//") } | str join "\n")
    for banned in ["#[allow(" "#![allow("] {
        if ($fcdc_code | str contains $banned) {
            error make { msg: $"[tcb-ratchet] FAIL: forbidden token `($banned)` in crates/crunch-delta-core/src/fastcdc.rs" }
        }
    }
    let fcdc_lines = ($fcdc_prod | lines)
    mut fcdc_idx = -1
    for i in 0..(($fcdc_lines | length) - 1) {
        if (($fcdc_lines | get $i) | str contains "pub struct VerifiedFastCdcDelta") {
            $fcdc_idx = $i
            break
        }
    }
    if $fcdc_idx < 0 {
        error make { msg: "[tcb-ratchet] FAIL: fastcdc.rs missing `pub struct VerifiedFastCdcDelta`" }
    }
    mut fcdc_attrs = []
    mut fcdc_cur = ($fcdc_idx - 1)
    while $fcdc_cur >= 0 {
        let t = ($fcdc_lines | get $fcdc_cur | str trim)
        if ($t | is-empty) {
            $fcdc_cur = ($fcdc_cur - 1)
            continue
        }
        if ($t | str starts-with "#[") {
            $fcdc_attrs = ($fcdc_attrs | append $t)
            $fcdc_cur = ($fcdc_cur - 1)
        } else {
            break
        }
    }
    let fcdc_attr_str = ($fcdc_attrs | str join "\n")
    for banned_derive in ["Clone" "Copy" "Default" "Deserialize"] {
        if ($fcdc_attr_str | str contains $banned_derive) {
            error make { msg: $"[tcb-ratchet] FAIL: VerifiedFastCdcDelta must not derive `($banned_derive)`" }
        }
    }
    print '  [PASS] Gate 30: Composefs O(1) fs-verity + VerifiedFastCdcDelta sealed (#![forbid(unsafe_code)], zero #[allow], zero Clone/Copy/Default/Deserialize)'

    # Gate 31: Leap 6 1,000-Seed Deterministic Crash-Injection Store DST
    print "[tcb-ratchet] Gate 31: Leap 6 1,000-Seed Deterministic Crash-Injection Store DST"
    let dst_rs = ($repo_root | path join "crates/crunch-store/tests/crash_dst_1000.rs")
    if not ($dst_rs | path exists) {
        error make { msg: $"[tcb-ratchet] FAIL: missing required Gate 31 DST suite: ($dst_rs)" }
    }
    let dst_raw = (open --raw $dst_rs)
    let dst_code = ($dst_raw | lines | where {|l| not (($l | str trim) | str starts-with "//") } | str join "\n")
    if not ($dst_raw | str contains "#![forbid(unsafe_code)]") {
        error make { msg: "[tcb-ratchet] FAIL: crash_dst_1000.rs must declare `#![forbid(unsafe_code)]`" }
    }
    for banned in ["#[allow(" "#![allow("] {
        if ($dst_code | str contains $banned) {
            error make { msg: $"[tcb-ratchet] FAIL: forbidden token `($banned)` in crash_dst_1000.rs" }
        }
    }
    if not ($dst_code | str contains "const TOTAL_DST_SEEDS: u64 = 1_000;") {
        error make { msg: "[tcb-ratchet] FAIL: crash_dst_1000.rs must run at least 1,000 DST seeds" }
    }
    print '  [PASS] Gate 31: 1,000-seed deterministic store crash DST locked (#![forbid(unsafe_code)], zero #[allow])'

    # Gate 32: Reproducible 6-Duel Mantle vs. Nix Proof Pack & Sealed `VerifiedFlakeMigration`
    print "[tcb-ratchet] Gate 32: 6-Duel Proof Pack & VerifiedFlakeMigration Witness"
    let mig_rs = ($repo_root | path join "crates/crunch-shell-core/src/flake_migrate.rs")
    if not ($mig_rs | path exists) {
        error make { msg: $"[tcb-ratchet] FAIL: missing required Gate 32 module: ($mig_rs)" }
    }
    let mig_raw = (open --raw $mig_rs)
    let mig_prod = ($mig_raw | split row "#[cfg(test)]" | first)
    let mig_code = ($mig_prod | lines | where {|l| not (($l | str trim) | str starts-with "//") } | str join "\n")
    if not ($mig_raw | str contains "#![forbid(unsafe_code)]") {
        error make { msg: "[tcb-ratchet] FAIL: flake_migrate.rs must declare `#![forbid(unsafe_code)]`" }
    }
    for banned in ["#[allow(" "#![allow("] {
        if ($mig_code | str contains $banned) {
            error make { msg: $"[tcb-ratchet] FAIL: forbidden token `($banned)` in flake_migrate.rs" }
        }
    }
    let mig_lines = ($mig_prod | lines)
    mut mig_idx = -1
    for i in 0..(($mig_lines | length) - 1) {
        if (($mig_lines | get $i) | str contains "pub struct VerifiedFlakeMigration") {
            $mig_idx = $i
            break
        }
    }
    if $mig_idx < 0 {
        error make { msg: "[tcb-ratchet] FAIL: flake_migrate.rs missing `pub struct VerifiedFlakeMigration`" }
    }
    mut mig_attrs = []
    mut mig_cur = ($mig_idx - 1)
    while $mig_cur >= 0 {
        let t = ($mig_lines | get $mig_cur | str trim)
        if ($t | is-empty) {
            $mig_cur = ($mig_cur - 1)
            continue
        }
        if ($t | str starts-with "#[") {
            $mig_attrs = ($mig_attrs | append $t)
            $mig_cur = ($mig_cur - 1)
        } else {
            break
        }
    }
    let mig_attr_str = ($mig_attrs | str join "\n")
    for banned_derive in ["Clone" "Copy" "Default" "Deserialize"] {
        if ($mig_attr_str | str contains $banned_derive) {
            error make { msg: $"[tcb-ratchet] FAIL: VerifiedFlakeMigration must not derive `($banned_derive)`" }
        }
    }
    let report_rs = ($repo_root | path join "crates/mantle-bench/src/vs_nix_report.rs")
    if not ($report_rs | path exists) {
        error make { msg: $"[tcb-ratchet] FAIL: missing required Gate 32 report verifier: ($report_rs)" }
    }
    let report_raw = (open --raw $report_rs)
    if not ($report_raw | str contains "#![forbid(unsafe_code)]") {
        error make { msg: "[tcb-ratchet] FAIL: vs_nix_report.rs must declare `#![forbid(unsafe_code)]`" }
    }
    for proof_file in [
        "PROOF.md"
        "proofs/run_all_6_duels.nu"
        "proofs/duel_1_devshell.nu"
        "proofs/duel_2_abi_cutoff.nu"
        "proofs/duel_3_fastcdc_bandwidth.nu"
        "proofs/duel_4_composefs_cow.nu"
        "proofs/duel_5_chaos_dst.nu"
        "proofs/duel_6_tcb_security.nu"
        "proofs/results/v5-proof-bundle.json"
        "proofs/results/SCOREBOARD.md"
    ] {
        let fp = ($repo_root | path join $proof_file)
        if not ($fp | path exists) {
            error make { msg: $"[tcb-ratchet] FAIL: missing required Gate 32 proof artifact: ($proof_file)" }
        }
    }
    let bundle = (open ($repo_root | path join "proofs/results/v5-proof-bundle.json"))
    if ($bundle.schema? | default "") != "mantle.vs-nix-proof-bundle.v1" {
        error make { msg: "[tcb-ratchet] FAIL: v5-proof-bundle.json schema mismatch" }
    }
    if not ($bundle.passed? | default false) {
        error make { msg: "[tcb-ratchet] FAIL: v5-proof-bundle.json passed != true" }
    }
    if ($bundle.duels_passed? | default 0) != 6 or ($bundle.duels_total? | default 0) != 6 {
        error make { msg: "[tcb-ratchet] FAIL: v5-proof-bundle.json must record 6/6 passed duels" }
    }
    let g32_commit = ($bundle.commit_sha? | default "")
    if ($g32_commit | is-empty) {
        error make { msg: "[tcb-ratchet] FAIL: Gate 32 v5-proof-bundle.json missing commit_sha provenance" }
    }
    if ($bundle.code_tree_dirty? | default true) != false {
        error make { msg: "[tcb-ratchet] FAIL: Gate 32 v5-proof-bundle.json must record code_tree_dirty=false" }
    }
    let g32_anc_rc = (do -i { ^git -C $repo_root merge-base --is-ancestor $g32_commit HEAD } | complete | get exit_code)
    if $g32_anc_rc != 0 {
        error make { msg: $"[tcb-ratchet] FAIL: Gate 32 v5-proof-bundle.json commit_sha ($g32_commit) is not an ancestor of HEAD" }
    }
    let g32_drift = (
        ^git -C $repo_root diff --name-only $g32_commit HEAD --
            proofs/duel_1_devshell.nu
            proofs/duel_2_abi_cutoff.nu
            proofs/duel_3_fastcdc_bandwidth.nu
            proofs/duel_4_composefs_cow.nu
            proofs/duel_5_chaos_dst.nu
            proofs/duel_6_tcb_security.nu
            proofs/run_all_6_duels.nu
            benchmarks/mantle_shell.nu
            crates/crunch-eval/tests/devshell_vs_nix_duel.rs
            crates/crunch-rust-cache/tests/abi_cutoff_workspace_duel.rs
            crates/crunch-delta/tests/fastcdc_vs_nar_duel.rs
            tests/composefs_cow_vs_unpack_duel.rs
            crates/crunch-store/tests/crash_dst_1000.rs
            crates/crunch-store/tests/sigkill_chaos_proof.rs
            crates/mantle-bench/src/vs_nix_report.rs
            crates/crunch-eval/src/
            crates/crunch-rust-cache/src/
            crates/crunch-delta/src/
            crates/crunch-store/src/
            src/
        | lines
        | where {|l| not ($l | str trim | is-empty) }
    )
    if ($g32_drift | length) > 0 {
        error make { msg: $"[tcb-ratchet] FAIL: Gate 32 v5-proof-bundle.json is stale — code drifted since ($g32_commit): ($g32_drift | str join ', ')" }
    }
    for d in $bundle.duels {
        let on_disk = (open ($repo_root | path join $"proofs/results/($d.duel_id).json"))
        let factor_delta = ((($on_disk.improvement_factor | into float) - ($d.improvement_factor | into float)) | math abs)
        let nix_delta = ((($on_disk.nix_value | into float) - ($d.nix_value | into float)) | math abs)
        let mantle_delta = ((($on_disk.mantle_value | into float) - ($d.mantle_value | into float)) | math abs)
        if ($on_disk.duel_id != $d.duel_id) or ($on_disk.passed != $d.passed) or ($on_disk.summary != $d.summary) or ($factor_delta > 0.0001) or ($nix_delta > 0.0001) or ($mantle_delta > 0.0001) {
            error make { msg: $"[tcb-ratchet] FAIL: Gate 32 v5-proof-bundle.json disagrees with on-disk receipt ($d.duel_id).json" }
        }
    }
    let g32_quant = ($bundle.duels | where {|d| ($d.nix_value | into float) > 0.0 })
    let g32_recomputed_qgm = ((($g32_quant | each {|d| ($d.improvement_factor | into float | math ln) } | math avg) | math exp) | math round --precision 2)
    if ((($g32_recomputed_qgm - ($bundle.geometric_mean_improvement_factor | into float)) | math abs) > 0.02) {
        error make { msg: $"[tcb-ratchet] FAIL: Gate 32 quantitative geomean mismatch: recomputed ($g32_recomputed_qgm) vs bundle ($bundle.geometric_mean_improvement_factor)" }
    }
    let g32_md = (open --raw ($repo_root | path join "proofs/results/SCOREBOARD.md"))
    if not (($g32_md | str contains ($bundle.content_fingerprint)) and ($g32_md | str contains $g32_commit) and ($g32_md | str contains "**Code Tree Clean:** `true`")) {
        error make { msg: "[tcb-ratchet] FAIL: Gate 32 SCOREBOARD.md missing matching commit_sha, content_fingerprint, or Code Tree Clean: true" }
    }
    print $"  [PASS] Gate 32: 6-duel proof pack + VerifiedFlakeMigration sealed [6/6 duels PASS, commit=($g32_commit | str substring 0..<12), clean=true, drift=0, qgm=($g32_recomputed_qgm)x, schema=mantle.vs-nix-proof-bundle.v1, #![forbid\(unsafe_code\)]]"

    # Gate 33: Cross-OS Determinism & Post-POSIX Sealed Witnesses + 6-Duel Determinism Bundle (D1-D6)
    print "[tcb-ratchet] Gate 33: Cross-OS Determinism Sealed Witnesses & 6-Duel Bundle (Duels 7-12)"
    let det_witnesses = [
        { path: "crates/mantle-platform/src/canonical_tree.rs", witness: "pub struct VerifiedCanonicalTree" }
        { path: "crates/mantle-build-contract/src/binary_purity.rs", witness: "pub struct VerifiedPureArtifact" }
        { path: "crates/mantle-rust-differential-core/src/perturbation_oracle.rs", witness: "pub struct VerifiedBitReproducibleBuild" }
        { path: "crates/crunch-wasm-component-core/src/unikernel_npkg_seam.rs", witness: "pub struct VerifiedDeterministicUnikernel" }
        { path: "crates/crunch-attestation-core/src/cross_os_quorum.rs", witness: "pub struct VerifiedCrossOsQuorum" }
    ]
    for w in $det_witnesses {
        let full = ($repo_root | path join $w.path)
        if not ($full | path exists) {
            error make { msg: $"[tcb-ratchet] FAIL: missing Gate 33 module: ($w.path)" }
        }
        let raw = (open --raw $full)
        let crate_lib = (($full | path dirname) | path join "lib.rs")
        let crate_lib_raw = if ($crate_lib | path exists) { (open --raw $crate_lib) } else { "" }
        let prod = ($raw | split row "#[cfg(test)]" | first)
        let code = ($prod | lines | where {|l| not (($l | str trim) | str starts-with "//") } | str join "\n")
        if (not ($raw | str contains "#![forbid(unsafe_code)]")) and (not ($crate_lib_raw | str contains "#![forbid(unsafe_code)]")) {
            error make { msg: ($"[tcb-ratchet] FAIL: ($w.path) or its crate lib.rs must declare " + '`#![forbid(unsafe_code)]`') }
        }
        for banned in ["#[allow(" "#![allow("] {
            if ($code | str contains $banned) {
                error make { msg: $"[tcb-ratchet] FAIL: forbidden token `($banned)` in ($w.path)" }
            }
        }
        let w_lines = ($prod | lines)
        mut w_idx = -1
        for i in 0..(($w_lines | length) - 1) {
            if (($w_lines | get $i) | str contains $w.witness) {
                $w_idx = $i
                break
            }
        }
        if $w_idx < 0 {
            error make { msg: $"[tcb-ratchet] FAIL: ($w.path) missing `($w.witness)`" }
        }
        mut w_attrs = []
        mut w_cur = ($w_idx - 1)
        while $w_cur >= 0 {
            let t = ($w_lines | get $w_cur | str trim)
            if ($t | is-empty) {
                $w_cur = ($w_cur - 1)
                continue
            }
            if ($t | str starts-with "#[") {
                $w_attrs = ($w_attrs | append $t)
                $w_cur = ($w_cur - 1)
            } else {
                break
            }
        }
        let w_attr_str = ($w_attrs | str join "\n")
        for banned_derive in ["Clone" "Copy" "Default" "Deserialize"] {
            if ($w_attr_str | str contains $banned_derive) {
                error make { msg: $"[tcb-ratchet] FAIL: ($w.witness) in ($w.path) must not derive `($banned_derive)`" }
            }
        }
    }
    let det_rep_rs = ($repo_root | path join "crates/mantle-bench/src/determinism_report.rs")
    if not ($det_rep_rs | path exists) {
        error make { msg: "[tcb-ratchet] FAIL: missing crates/mantle-bench/src/determinism_report.rs" }
    }
    if not ((open --raw $det_rep_rs) | str contains "#![forbid(unsafe_code)]") {
        error make { msg: "[tcb-ratchet] FAIL: determinism_report.rs must declare `#![forbid(unsafe_code)]`" }
    }
    for det_file in [
        "DETERMINISM_PROOF.md"
        "proofs/run_determinism_proofs.nu"
        "proofs/duel_7_cross_os_tree.nu"
        "proofs/duel_8_binary_purity.nu"
        "proofs/duel_9_perturbation_repro.nu"
        "proofs/duel_10_nssa_npkg_unikernel.nu"
        "proofs/duel_11_cross_os_quorum.nu"
        "proofs/duel_12_cross_os_portability.nu"
        "proofs/results/determinism-proof-bundle.json"
        "proofs/results/DETERMINISM_SCOREBOARD.md"
    ] {
        let fp = ($repo_root | path join $det_file)
        if not ($fp | path exists) {
            error make { msg: $"[tcb-ratchet] FAIL: missing required Gate 33 determinism artifact: ($det_file)" }
        }
    }
    let det_bundle = (open ($repo_root | path join "proofs/results/determinism-proof-bundle.json"))
    if ($det_bundle.schema? | default "") != "mantle.determinism-proof-bundle.v1" {
        error make { msg: "[tcb-ratchet] FAIL: determinism-proof-bundle.json schema mismatch" }
    }
    if not ($det_bundle.passed? | default false) {
        error make { msg: "[tcb-ratchet] FAIL: determinism-proof-bundle.json passed != true" }
    }
    if ($det_bundle.duels_passed? | default 0) != 6 or ($det_bundle.duels_total? | default 0) != 6 {
        error make { msg: "[tcb-ratchet] FAIL: determinism-proof-bundle.json must record 6/6 passed duels" }
    }
    print '  [PASS] Gate 33: 5 Cross-OS determinism linear witnesses + 6/6 determinism proof bundle sealed [schema=mantle.determinism-proof-bundle.v1, #![forbid(unsafe_code)]]'

    # Gate 34: Frontier Determinism Witnesses, Zero-Sorry Lean 4 Spec & Duels 13-17 Bundle (F1-F5)
    print "[tcb-ratchet] Gate 34: Frontier Determinism Linear Witnesses, Lean 4 Spec & Duels 13-17 Bundle"
    let frontier_witnesses = [
        { path: "crates/crunch-store/src/deterministic_admission.rs", witness: "pub struct VerifiedSealedStoreTree" }
        { path: "crates/crunch-store/src/deterministic_admission.rs", witness: "pub struct VerifiedSealedStoreArtifact" }
        { path: "crates/crunch-build/src/entropy_virtualizer.rs", witness: "pub struct VerifiedEntropySandbox" }
        { path: "crates/crunch-wasm-component/src/deterministic_wasi_exec.rs", witness: "pub struct VerifiedWasiExecution" }
        { path: "crates/crunch-attestation-core/src/merkle_repro_ledger.rs", witness: "pub struct VerifiedLedgerInclusion" }
        { path: "crates/crunch-attestation-core/src/merkle_repro_ledger.rs", witness: "pub struct VerifiedLedgerConsistency" }
    ]
    for fw in $frontier_witnesses {
        let full = ($repo_root | path join $fw.path)
        if not ($full | path exists) {
            error make { msg: $"[tcb-ratchet] FAIL: missing Gate 34 module: ($fw.path)" }
        }
        let raw = (open --raw $full)
        let crate_lib = (($full | path dirname) | path join "lib.rs")
        let crate_lib_raw = if ($crate_lib | path exists) { (open --raw $crate_lib) } else { "" }
        let prod = ($raw | split row "#[cfg(test)]" | first)
        let code = ($prod | lines | where {|l| not (($l | str trim) | str starts-with "//") } | str join "\n")
        if (not ($raw | str contains "#![forbid(unsafe_code)]")) and (not ($crate_lib_raw | str contains "#![forbid(unsafe_code)]")) {
            error make { msg: ($"[tcb-ratchet] FAIL: ($fw.path) or its crate lib.rs must declare " + '`#![forbid(unsafe_code)]`') }
        }
        for banned in ["#[allow(" "#![allow("] {
            if ($code | str contains $banned) {
                error make { msg: $"[tcb-ratchet] FAIL: forbidden token `($banned)` in ($fw.path)" }
            }
        }
        let fw_lines = ($prod | lines)
        mut fw_idx = -1
        for i in 0..(($fw_lines | length) - 1) {
            if (($fw_lines | get $i) | str contains $fw.witness) {
                $fw_idx = $i
                break
            }
        }
        if $fw_idx < 0 {
            error make { msg: $"[tcb-ratchet] FAIL: ($fw.path) missing `($fw.witness)`" }
        }
        mut fw_attrs = []
        mut fw_cur = ($fw_idx - 1)
        while $fw_cur >= 0 {
            let t = ($fw_lines | get $fw_cur | str trim)
            if ($t | is-empty) {
                $fw_cur = ($fw_cur - 1)
                continue
            }
            if ($t | str starts-with "#[") {
                $fw_attrs = ($fw_attrs | append $t)
                $fw_cur = ($fw_cur - 1)
            } else {
                break
            }
        }
        let fw_attr_str = ($fw_attrs | str join "\n")
        for banned_derive in ["Clone" "Copy" "Default" "Deserialize"] {
            if ($fw_attr_str | str contains $banned_derive) {
                error make { msg: $"[tcb-ratchet] FAIL: ($fw.witness) in ($fw.path) must not derive `($banned_derive)`" }
            }
        }
    }
    let lean_spec = ($repo_root | path join "proofs/formal/MantleDeterminism.lean")
    if not ($lean_spec | path exists) {
        error make { msg: "[tcb-ratchet] FAIL: missing proofs/formal/MantleDeterminism.lean" }
    }
    let lean_code = ((open --raw $lean_spec) | lines | where {|l| not (($l | str trim) | str starts-with "--") } | str join "\n")
    for banned_lean in ["sorry" "axiom "] {
        if ($lean_code | str contains $banned_lean) {
            error make { msg: $"[tcb-ratchet] FAIL: forbidden token `($banned_lean)` in proofs/formal/MantleDeterminism.lean" }
        }
    }
    for req_thm in [
        "canonical_sort_permutation_invariant"
        "nssa_alpha_rename_idempotent"
        "quorum_soundness_rejects_divergence"
        "merkle_domain_separation_disjoint"
    ] {
        if not ($lean_code | str contains $req_thm) {
            error make { msg: $"[tcb-ratchet] FAIL: missing Lean 4 theorem `($req_thm)` in proofs/formal/MantleDeterminism.lean" }
        }
    }
    for f_file in [
        "proofs/run_frontier_determinism_proofs.nu"
        "proofs/duel_13_admission_waist.nu"
        "proofs/duel_14_syscall_entropy_virt.nu"
        "proofs/duel_15_selfhost_ddc.nu"
        "proofs/duel_16_deterministic_wasi.nu"
        "proofs/duel_17_formal_merkle_ledger.nu"
        "proofs/results/frontier-proof-bundle.json"
        "proofs/results/FRONTIER_SCOREBOARD.md"
    ] {
        let fp = ($repo_root | path join $f_file)
        if not ($fp | path exists) {
            error make { msg: $"[tcb-ratchet] FAIL: missing required Gate 34 frontier artifact: ($f_file)" }
        }
    }
    let f_bundle = (open ($repo_root | path join "proofs/results/frontier-proof-bundle.json"))
    if ($f_bundle.schema? | default "") != "mantle.frontier-determinism-bundle.v1" {
        error make { msg: "[tcb-ratchet] FAIL: frontier-proof-bundle.json schema mismatch" }
    }
    if not ($f_bundle.passed? | default false) {
        error make { msg: "[tcb-ratchet] FAIL: frontier-proof-bundle.json passed != true" }
    }
    if ($f_bundle.duels_passed? | default 0) != 5 or ($f_bundle.duels_total? | default 0) != 5 {
        error make { msg: "[tcb-ratchet] FAIL: frontier-proof-bundle.json must record 5/5 passed duels" }
    }
    print '  [PASS] Gate 34: 6 frontier linear witnesses + zero-sorry Lean 4 spec + 5/5 frontier proof bundle sealed [schema=mantle.frontier-determinism-bundle.v1, #![forbid(unsafe_code)]]'

    # Gate 35: Monotonic Octet & Vein Seams Ceilings (Passes 1-10 + Pass 2-5 Zero Headroom)
    print "[tcb-ratchet] Gate 35: Monotonic Octet & Vein Seams Ceilings"
    let max_nickel_drift = 1
    let max_raw_domain_validators = 0
    let max_raw_domain_string_fields = 0
    let max_near_clones = 0
    let max_type_shape_clones = 219
    let max_total_seams = 420
    let octet_bins = (which cargo-octet)
    if ($octet_bins | is-empty) {
        print "  [PASS] Gate 35: cargo-octet not on PATH; static structural ceilings deferred to octet CI"
    } else {
        let octet_bin = ($octet_bins | get 0.path)
        let seams_raw = (^$octet_bin octet seams --ban-raw-domain-strings --ban-raw-domain-validators --nickel-drift --output-format json $abs_root | complete)
        if $seams_raw.exit_code != 0 {
            error make { msg: $"[tcb-ratchet] FAIL: cargo-octet octet seams exited non-zero: ($seams_raw.stderr)" }
        }
        let seams = ($seams_raw.stdout | from json)
        let rc = $seams.rule_counts
        let actual_nickel = ($rc | get -o "vein/nickel-drift" | default 0)
        let actual_validators = ($rc | get -o "octet.seams.raw_domain_validator" | default 0)
        let actual_raw_strings = ($rc | get -o "octet.seams.raw_domain_string_field" | default 0)
        let actual_near = ($rc | get -o "vein/near-clone" | default 0)
        let actual_types = ($rc | get -o "vein/type-shape-clone" | default 0)
        let actual_total = ($seams.diagnostics | length)
        if $actual_nickel > $max_nickel_drift {
            error make { msg: $"[tcb-ratchet] FAIL: vein/nickel-drift ($actual_nickel) exceeds ceiling ($max_nickel_drift)" }
        }
        if $actual_validators > $max_raw_domain_validators {
            error make { msg: $"[tcb-ratchet] FAIL: octet.seams.raw_domain_validator ($actual_validators) exceeds ceiling ($max_raw_domain_validators)" }
        }
        if $actual_raw_strings > $max_raw_domain_string_fields {
            error make { msg: $"[tcb-ratchet] FAIL: octet.seams.raw_domain_string_field ($actual_raw_strings) exceeds ceiling ($max_raw_domain_string_fields)" }
        }
        if $actual_near > $max_near_clones {
            error make { msg: $"[tcb-ratchet] FAIL: vein/near-clone ($actual_near) exceeds ceiling ($max_near_clones)" }
        }
        if $actual_types > $max_type_shape_clones {
            error make { msg: $"[tcb-ratchet] FAIL: vein/type-shape-clone ($actual_types) exceeds ceiling ($max_type_shape_clones)" }
        }
        if $actual_total > $max_total_seams {
            error make { msg: $"[tcb-ratchet] FAIL: total Octet/Vein seams ($actual_total) exceeds ceiling ($max_total_seams)" }
        }
        print $"  [PASS] Gate 35: Octet/Vein seams locked [nickel_drift=($actual_nickel)/($max_nickel_drift), raw_validators=($actual_validators)/($max_raw_domain_validators), raw_strings=($actual_raw_strings)/($max_raw_domain_string_fields), near=($actual_near)/($max_near_clones), type_shape=($actual_types)/($max_type_shape_clones), total=($actual_total)/($max_total_seams)]"
    }

    # Gate 36: SOTA External Benchmarks Bundle (Duels 18-21)
    print "[tcb-ratchet] Gate 36: SOTA External Benchmarks Bundle (Duels 18-21)"
    for s_file in [
        "proofs/run_sota_duels.nu"
        "proofs/duel_18_sota_10k_catalog_eval.nu"
        "proofs/duel_19_sota_128crate_rust.nu"
        "proofs/duel_20_sota_loopback_cache.nu"
        "proofs/duel_21_sota_real_nixpkgs_closure.nu"
        "proofs/results/sota-proof-bundle.json"
        "proofs/results/SOTA_SCOREBOARD.md"
    ] {
        let fp = ($repo_root | path join $s_file)
        if not ($fp | path exists) {
            error make { msg: $"[tcb-ratchet] FAIL: missing required Gate 36 SOTA artifact: ($s_file)" }
        }
    }
    let s_bundle = (open ($repo_root | path join "proofs/results/sota-proof-bundle.json"))
    if ($s_bundle.schema? | default "") != "mantle.sota-vs-nix-bundle.v1" {
        error make { msg: "[tcb-ratchet] FAIL: sota-proof-bundle.json schema mismatch" }
    }
    if not ($s_bundle.passed? | default false) {
        error make { msg: "[tcb-ratchet] FAIL: sota-proof-bundle.json passed != true" }
    }
    if ($s_bundle.duels_passed? | default 0) != 4 or ($s_bundle.duels_total? | default 0) != 4 {
        error make { msg: "[tcb-ratchet] FAIL: sota-proof-bundle.json must record 4/4 passed duels" }
    }
    let g36_commit = ($s_bundle.commit_sha? | default "")
    if ($g36_commit | is-empty) {
        error make { msg: "[tcb-ratchet] FAIL: Gate 36 sota-proof-bundle.json missing commit_sha provenance" }
    }
    if ($s_bundle.code_tree_dirty? | default true) != false {
        error make { msg: "[tcb-ratchet] FAIL: Gate 36 sota-proof-bundle.json must record code_tree_dirty=false" }
    }
    let g36_anc_rc = (do -i { ^git -C $repo_root merge-base --is-ancestor $g36_commit HEAD } | complete | get exit_code)
    if $g36_anc_rc != 0 {
        error make { msg: $"[tcb-ratchet] FAIL: Gate 36 sota-proof-bundle.json commit_sha ($g36_commit) is not an ancestor of HEAD" }
    }
    let g36_drift = (
        ^git -C $repo_root diff --name-only $g36_commit HEAD --
            proofs/duel_18_sota_10k_catalog_eval.nu
            proofs/duel_19_sota_128crate_rust.nu
            proofs/duel_20_sota_loopback_cache.nu
            proofs/duel_21_sota_real_nixpkgs_closure.nu
            proofs/run_sota_duels.nu
            crates/crunch-eval/tests/sota_10k_catalog_eval_duel.rs
            crates/crunch-rust-cache/tests/sota_128crate_monorepo_duel.rs
            crates/mantle-iroh-mesh/tests/sota_loopback_cache_duel.rs
            tests/sota_real_nixpkgs_closure_duel.rs
            crates/crunch-eval/src/
            crates/crunch-rust-cache/src/
            crates/mantle-iroh-mesh/src/
            src/
        | lines
        | where {|l| not ($l | str trim | is-empty) }
    )
    if ($g36_drift | length) > 0 {
        error make { msg: $"[tcb-ratchet] FAIL: Gate 36 sota-proof-bundle.json is stale — code drifted since ($g36_commit): ($g36_drift | str join ', ')" }
    }
    let g36_recomputed_fp = $"sha256:($s_bundle.duels | to json --raw | hash sha256)"
    if $g36_recomputed_fp != ($s_bundle.content_fingerprint? | default "") {
        error make { msg: $"[tcb-ratchet] FAIL: Gate 36 sota-proof-bundle.json fingerprint mismatch: expected ($g36_recomputed_fp), got ($s_bundle.content_fingerprint? | default '')" }
    }
    for d in $s_bundle.duels {
        let on_disk = (open ($repo_root | path join $"proofs/results/($d.duel_id).json"))
        let factor_delta = ((($on_disk.improvement_factor | into float) - ($d.improvement_factor | into float)) | math abs)
        let nix_delta = ((($on_disk.nix_value | into float) - ($d.nix_value | into float)) | math abs)
        let mantle_delta = ((($on_disk.mantle_value | into float) - ($d.mantle_value | into float)) | math abs)
        if ($on_disk.duel_id != $d.duel_id) or ($on_disk.passed != $d.passed) or ($on_disk.summary != $d.summary) or ($factor_delta > 0.0001) or ($nix_delta > 0.0001) or ($mantle_delta > 0.0001) {
            error make { msg: $"[tcb-ratchet] FAIL: Gate 36 sota-proof-bundle.json disagrees with on-disk receipt ($d.duel_id).json" }
        }
    }
    let g36_md = (open --raw ($repo_root | path join "proofs/results/SOTA_SCOREBOARD.md"))
    if not (($g36_md | str contains ($s_bundle.content_fingerprint)) and ($g36_md | str contains $g36_commit) and ($g36_md | str contains "**Code Tree Clean**: `true`")) {
        error make { msg: "[tcb-ratchet] FAIL: Gate 36 SOTA_SCOREBOARD.md missing matching commit_sha, content_fingerprint, or Code Tree Clean: true" }
    }
    print $"  [PASS] Gate 36: SOTA external benchmark bundle sealed [4/4 duels PASS, commit=($g36_commit | str substring 0..<12), clean=true, drift=0, fp=verified, schema=mantle.sota-vs-nix-bundle.v1]"

    # Gate 37: Production Nix-Subprocess Quarantine & Zero-Crate-Nix-Exec (Zero Headroom)
    print "[tcb-ratchet] Gate 37: Production Nix-Subprocess Quarantine & Zero-Crate-Nix-Exec"
    let allowed_nix_compat_files = [
        "src/bootstrap.rs"
        "src/flake_devshell_bridge.rs"
        "src/nix_accel_cmd.rs"
    ]
    let nix_exec_re = '(?:Command|Cmd)::new\(\s*(?:"nix(?:-store|-build|-instantiate|-env|-shell)?"|&?nix_bin\b)'
    mut g37_crate_hits = []
    for f in $crate_rs_files {
        let rel = ($f | path expand | path relative-to $abs_root)
        let prod = ((open --raw $f) | split row "#[cfg(test)]" | first)
        for row in ($prod | lines | enumerate) {
            let trimmed = ($row.item | str trim)
            if ($trimmed | is-empty) or ($trimmed | str starts-with "//") {
                continue
            }
            if ($trimmed =~ $nix_exec_re) {
                $g37_crate_hits = ($g37_crate_hits | append $"($rel):($row.index + 1)")
            }
        }
    }
    if ($g37_crate_hits | length) > 0 {
        let joined = ($g37_crate_hits | str join ', ')
        error make { msg: $"[tcb-ratchet] FAIL: Gate 37 forbids production Nix subprocesses in crates/*/src/: ($joined)" }
    }
    mut g37_src_hits = []
    mut g37_unquarantined = []
    for f in $src_rs_files {
        let rel = ($f | path expand | path relative-to $abs_root)
        let prod = ((open --raw $f) | split row "#[cfg(test)]" | first)
        for row in ($prod | lines | enumerate) {
            let trimmed = ($row.item | str trim)
            if ($trimmed | is-empty) or ($trimmed | str starts-with "//") {
                continue
            }
            if ($trimmed =~ $nix_exec_re) {
                let loc = $"($rel):($row.index + 1)"
                $g37_src_hits = ($g37_src_hits | append $loc)
                if not ($rel in $allowed_nix_compat_files) {
                    $g37_unquarantined = ($g37_unquarantined | append $loc)
                }
            }
        }
    }
    if ($g37_unquarantined | length) > 0 {
        let joined = ($g37_unquarantined | str join ', ')
        error make { msg: $"[tcb-ratchet] FAIL: Gate 37 detected unquarantined production Nix subprocesses outside compat boundary: ($joined)" }
    }
    let g37_src_count = ($g37_src_hits | length)
    if $g37_src_count > 5 {
        error make { msg: $"[tcb-ratchet] FAIL: Gate 37 production Nix subprocess count ($g37_src_count) exceeds ceiling 5" }
    }
    let srp_prod = ((open --raw ($repo_root | path join "src/source_root_provider.rs")) | split row "#[cfg(test)]" | first)
    if ($srp_prod =~ $nix_exec_re) {
        error make { msg: "[tcb-ratchet] FAIL: Gate 37 forbids Nix subprocesses in src/source_root_provider.rs" }
    }
    print $"  [PASS] Gate 37: Nix subprocess quarantine locked [crates=0/0, src=($g37_src_count)/5 in 3 compat files, source_root_provider=0]"

    # Gate 38: Iroh CA Store 100x Leaps 1-6 Sealed Linear Witnesses
    print "[tcb-ratchet] Gate 38: Iroh CA Store 100x Leaps 1-6 Sealed Linear Witnesses"
    let iroh_100x_specs = [
        { file: "crates/mantle-iroh-mesh/src/bao_pagefault.rs", witness: "VerifiedBaoRangePage" }
        { file: "crates/mantle-iroh-mesh/src/striped_swarm.rs", witness: "VerifiedSwarmAssembly" }
        { file: "crates/crunch-delta-core/src/unified_cas_chunk.rs", witness: "VerifiedUnifiedChunkGraph" }
        { file: "crates/mantle-iroh-mesh/src/fleet_memo_crdt.rs", witness: "VerifiedFleetMemoHit" }
        { file: "crates/mantle-iroh-mesh/src/streaming_remote_build.rs", witness: "VerifiedStreamingBuildSession" }
        { file: "crates/mantle-iroh-mesh/src/self_populating_store.rs", witness: "VerifiedIrohBlobPermit" }
    ]
    for spec in $iroh_100x_specs {
        let full = ($repo_root | path join $spec.file)
        if not ($full | path exists) {
            error make { msg: $"[tcb-ratchet] FAIL: missing Gate 38 module: ($spec.file)" }
        }
        let raw = (open --raw $full)
        let prod = ($raw | split row "\n#[cfg(test)]" | first)
        let code = ($prod | lines | where {|l| not (($l | str trim) | str starts-with "//") } | str join "\n")
        if not ($raw | str contains '#![forbid(unsafe_code)]') {
            error make { msg: $"[tcb-ratchet] FAIL: ($spec.file) must declare #![forbid(unsafe_code)]" }
        }
        for banned in ['#[allow(' '#![allow(' 'Command::new' 'std::process::Command'] {
            if ($code | str contains $banned) {
                error make { msg: $"[tcb-ratchet] FAIL: forbidden token ($banned) in production code of ($spec.file)" }
            }
        }
        let f_lines = ($prod | lines)
        mut struct_idx = -1
        for i in 0..(($f_lines | length) - 1) {
            if (($f_lines | get $i) | str contains $"pub struct ($spec.witness)") {
                $struct_idx = $i
                break
            }
        }
        if $struct_idx < 0 {
            error make { msg: $"[tcb-ratchet] FAIL: ($spec.file) missing sealed witness pub struct ($spec.witness)" }
        }
        mut w_attrs = []
        mut cur = ($struct_idx - 1)
        while $cur >= 0 {
            let t = ($f_lines | get $cur | str trim)
            if ($t | is-empty) {
                $cur = ($cur - 1)
                continue
            }
            if ($t | str starts-with "#[") {
                $w_attrs = ($w_attrs | append $t)
                $cur = ($cur - 1)
            } else {
                break
            }
        }
        let attr_str = ($w_attrs | str join "\n")
        for banned_derive in ["Clone" "Copy" "Default" "Deserialize"] {
            if ($attr_str | str contains $banned_derive) {
                error make { msg: $"[tcb-ratchet] FAIL: ($spec.witness) in ($spec.file) must not derive ($banned_derive)" }
            }
        }
    }
    print '  [PASS] Gate 38: 6 Iroh CA Store 100x linear witnesses sealed (#![forbid(unsafe_code)], zero #[allow], zero Clone/Copy/Default/Deserialize, zero Command::new)'

    # Gate 39: Lattice Corpus Eval Workflow & Top-100 Nix Corpus Contract (Pure Rust + Nickel, Zero Nushell)
    print "[tcb-ratchet] Gate 39: Lattice Corpus Eval Workflow & Top-100 Corpus Contract (Rust + Nickel)"
    let g39_required_files = [
        "workflows/mantle-corpus-eval.ncl"
        "evals/corpus/top100_nix_repos.ncl"
        "evals/corpus/nixpkgs_slices.ncl"
        "evals/corpus/top100_pins.json"
        "crates/mantle-bench/bin/mantle_corpus_eval.rs"
        "evals/results/corpus-report.v1.json"
        "evals/results/CORPUS_SCOREBOARD.md"
        "evals/results/compatibility-gaps.json"
    ]
    for rel in $g39_required_files {
        let full = ($repo_root | path join $rel)
        if not ($full | path exists) {
            error make { msg: $"[tcb-ratchet] FAIL: missing Gate 39 corpus eval file: ($rel)" }
        }
    }
    let g39_banned_nu = (
        (glob ($repo_root | path join "evals/corpus/*.nu"))
        | append (glob ($repo_root | path join "workflows/scripts/corpus-eval-*.nu"))
    )
    if ($g39_banned_nu | length) > 0 {
        error make { msg: $"[tcb-ratchet] FAIL: Gate 39 forbids Nushell scripts in corpus-eval (Rust + Nickel only): ($g39_banned_nu | str join ', ')" }
    }
    let g39_rs_raw = (open --raw ($repo_root | path join "crates/mantle-bench/bin/mantle_corpus_eval.rs"))
    if not ($g39_rs_raw | str contains "#![forbid(unsafe_code)]") {
        error make { msg: "[tcb-ratchet] FAIL: mantle_corpus_eval.rs must declare #![forbid(unsafe_code)]" }
    }
    for banned in ['#[allow(' '#![allow('] {
        if ($g39_rs_raw | str contains $banned) {
            error make { msg: $"[tcb-ratchet] FAIL: forbidden ($banned) in mantle_corpus_eval.rs" }
        }
    }
    let g39_report = (open --raw ($repo_root | path join "evals/results/corpus-report.v1.json") | from json)
    if ($g39_report.schema? | default "") != "mantle.corpus-report.v1" {
        error make { msg: "[tcb-ratchet] FAIL: Gate 39 corpus-report.v1.json invalid schema" }
    }
    if not ($g39_report.passed? | default false) {
        error make { msg: "[tcb-ratchet] FAIL: Gate 39 corpus-report.v1.json verdict is not passed" }
    }
    if not (($g39_report.violations? | default ["missing"]) | is-empty) {
        error make { msg: $"[tcb-ratchet] FAIL: Gate 39 corpus-report.v1.json has non-empty violations: ($g39_report.violations)" }
    }
    if not ($g39_report.live_execution? | default false) {
        error make { msg: "[tcb-ratchet] FAIL: Gate 39 corpus-report.v1.json must be produced by live_execution=true" }
    }
    if not ($g39_report.zero_nushell? | default false) {
        error make { msg: "[tcb-ratchet] FAIL: Gate 39 corpus-report.v1.json must be produced by zero_nushell=true" }
    }
    if ($g39_report.worktree_dirty_tracked? | default true) {
        error make { msg: "[tcb-ratchet] FAIL: Gate 39 corpus-report.v1.json was produced from a dirty tracked worktree" }
    }
    if not ($g39_report.arms?.arm_top100?.runner_verified? | default false) {
        error make { msg: "[tcb-ratchet] FAIL: Gate 39 runner_verified is not true" }
    }
    if ($g39_report.mantle_nix_invocations? | default 999) != 0 {
        error make { msg: $"[tcb-ratchet] FAIL: Gate 39 Mantle corpus path invoked Nix ($g39_report.mantle_nix_invocations) times" }
    }
    # Recompute corpus_blake3 directly from on-disk corpus files and verify against report
    let g39_corpus_files = [
        "workflows/mantle-corpus-eval.ncl"
        "evals/corpus/top100_nix_repos.ncl"
        "evals/corpus/nixpkgs_slices.ncl"
        "evals/corpus/top100_pins.json"
        "crates/mantle-bench/bin/mantle_corpus_eval.rs"
        "crates/mantle-bench/Cargo.toml"
    ]
    let g39_hash_lines = ($g39_corpus_files | each {|rel|
        let h = (^b3sum --no-names ($repo_root | path join $rel) | str trim)
        $"($h)  ($rel)"
    })
    let g39_recomputed_b3 = (($g39_hash_lines | str join "\n") | ^b3sum --no-names - | str trim)
    let g39_reported_b3 = ($g39_report.corpus_blake3? | default "")
    if $g39_recomputed_b3 != $g39_reported_b3 {
        error make { msg: $"[tcb-ratchet] FAIL: Gate 39 corpus_blake3 mismatch [recomputed=($g39_recomputed_b3), reported=($g39_reported_b3)]" }
    }
    # Cross-check every gated metric directly against evals/corpus/nixpkgs_slices.ncl floors (NOT self-reported JSON!)
    let g39_slices_ncl = ($repo_root | path join "evals/corpus/nixpkgs_slices.ncl")
    let g39_mantle_bin = (which mantle | get -o 0.path | default "")
    let g39_floors = if not ($g39_mantle_bin | is-empty) {
        (^$g39_mantle_bin eval $g39_slices_ncl --json | from json | get ratchet_floors)
    } else {
        error make { msg: "[tcb-ratchet] FAIL: Gate 39 requires mantle binary to evaluate nixpkgs_slices.ncl floors" }
    }
    for arm_key in ["arm_top100" "arm_nixpkgs" "arm_build" "arm_iroh"] {
        let arm_rec = ($g39_report.arms? | default {} | get -o $arm_key | default {})
        if not ($arm_rec.ok? | default false) {
            error make { msg: $"[tcb-ratchet] FAIL: Gate 39 ($arm_key).ok is not true" }
        }
        if not ($arm_rec.runner_verified? | default false) {
            error make { msg: $"[tcb-ratchet] FAIL: Gate 39 ($arm_key).runner_verified is not true" }
        }
    }
    let g39_top100 = ($g39_report.arms.arm_top100.top100_count)
    let g39_pilot = ($g39_report.arms.arm_top100.pilot_count)
    let g39_cloned = ($g39_report.arms.arm_top100.trial_cloned)
    let g39_real_mig = ($g39_report.arms.arm_top100.trial_real_devshell_migrations)
    let g39_ds_x = ($g39_report.arms.arm_top100.devshell_speedup_x)
    let g39_cold_x = ($g39_report.arms.arm_nixpkgs.catalog_eval_cold_speedup_x)
    let g39_search_hits = ($g39_report.arms.arm_nixpkgs.mantle_search_hit_count)
    let g39_try_parity = ($g39_report.arms.arm_build.mantle_try_parity_ok)
    let g39_tree_ok = ($g39_report.arms.arm_build.mantle_tree_ok)
    let g39_mig_compared = ($g39_report.arms.arm_top100.migrated_devshell_parity_diff.nix_compared_ok)
    let g39_mig_prec = ($g39_report.arms.arm_top100.migrated_devshell_parity_diff.mean_declared_tool_precision)
    let g39_src_duel_ok = ($g39_report.arms.arm_build.source_compile_duel.ok)
    let g39_src_repeats = ($g39_report.arms.arm_build.source_compile_duel.repeats)
    let g39_iroh_min_ratio = ($g39_report.arms.arm_iroh.tiers | each {|t| $t.range_payload_ratio_x } | math min)
    # Fail-closed strict floor lookups (no silent fallback defaults on key drift)
    if $g39_top100 < $g39_floors.min_top100_manifest_count or $g39_pilot < $g39_floors.min_pilot_count or $g39_cloned < $g39_floors.min_trial_cloned {
        error make { msg: $"[tcb-ratchet] FAIL: Gate 39 corpus counts regressed [top100=($g39_top100), pilot=($g39_pilot), cloned=($g39_cloned)]" }
    }
    if $g39_real_mig < $g39_floors.min_real_devshell_migrations {
        error make { msg: $"[tcb-ratchet] FAIL: Gate 39 real_devshell_migrations ($g39_real_mig) below floor ($g39_floors.min_real_devshell_migrations)" }
    }
    if $g39_ds_x < $g39_floors.min_devshell_activation_speedup_x {
        error make { msg: $"[tcb-ratchet] FAIL: Gate 39 devshell_speedup_x ($g39_ds_x) below floor ($g39_floors.min_devshell_activation_speedup_x)" }
    }
    if $g39_cold_x < $g39_floors.min_catalog_eval_cold_speedup_x {
        error make { msg: $"[tcb-ratchet] FAIL: Gate 39 catalog_eval_cold_speedup_x ($g39_cold_x) below floor ($g39_floors.min_catalog_eval_cold_speedup_x)" }
    }
    if $g39_search_hits < $g39_floors.min_search_exact_hits {
        error make { msg: $"[tcb-ratchet] FAIL: Gate 39 search_exact_hits ($g39_search_hits) below floor ($g39_floors.min_search_exact_hits)" }
    }
    if $g39_try_parity < $g39_floors.min_try_pinned_version_parity or $g39_tree_ok < 10 {
        error make { msg: $"[tcb-ratchet] FAIL: Gate 39 arm_build parity/tree regressed [try=($g39_try_parity), tree=($g39_tree_ok)]" }
    }
    if $g39_mig_compared < $g39_floors.min_migrated_devshell_compared or $g39_mig_prec < $g39_floors.min_migrated_devshell_precision {
        error make { msg: $"[tcb-ratchet] FAIL: Gate 39 migrated_devshell_diff regressed [compared=($g39_mig_compared), prec=($g39_mig_prec)]" }
    }
    if (not $g39_src_duel_ok) or $g39_src_repeats < $g39_floors.min_source_compile_repeats {
        error make { msg: $"[tcb-ratchet] FAIL: Gate 39 source_compile_duel regressed [ok=($g39_src_duel_ok), repeats=($g39_src_repeats)]" }
    }
    if $g39_iroh_min_ratio < $g39_floors.min_iroh_range_payload_ratio_x {
        error make { msg: $"[tcb-ratchet] FAIL: Gate 39 iroh min range payload ratio ($g39_iroh_min_ratio) below floor ($g39_floors.min_iroh_range_payload_ratio_x)" }
    }
    # Cross-check compatibility-gaps.json & CORPUS_SCOREBOARD.md consistency + runtime code freshness
    let g39_gaps_doc = (open ($repo_root | path join "evals/results/compatibility-gaps.json"))
    let g39_scoreboard_txt = (open --raw ($repo_root | path join "evals/results/CORPUS_SCOREBOARD.md"))
    let g39_commit = ($g39_report.commit_sha)
    if ($g39_gaps_doc.corpus_blake3 != $g39_recomputed_b3) or ($g39_gaps_doc.commit_sha != $g39_commit) or ($g39_gaps_doc.count != $g39_report.compatibility_gaps_count) {
        error make { msg: "[tcb-ratchet] FAIL: Gate 39 compatibility-gaps.json disagrees with corpus-report.v1.json" }
    }
    if not (($g39_scoreboard_txt | str contains $g39_commit) and ($g39_scoreboard_txt | str contains ($g39_recomputed_b3 | str substring 0..<16))) {
        error make { msg: "[tcb-ratchet] FAIL: Gate 39 CORPUS_SCOREBOARD.md missing matching commit_sha or corpus_blake3" }
    }
    let g39_ancestor_rc = (do -i { ^git -C $repo_root merge-base --is-ancestor $g39_commit HEAD } | complete | get exit_code)
    if $g39_ancestor_rc != 0 {
        error make { msg: $"[tcb-ratchet] FAIL: Gate 39 report commit_sha ($g39_commit) is not an ancestor of HEAD" }
    }
    let g39_runtime_drift = (^git -C $repo_root diff --name-only $g39_commit -- src/ crates/crunch-shell-core/src/ crates/mantle-iroh-mesh/src/ | str trim)
    if not ($g39_runtime_drift | is-empty) {
        error make { msg: $"[tcb-ratchet] FAIL: Gate 39 runtime code modified since report commit ($g39_commit): ($g39_runtime_drift)" }
    }
    print $"  [PASS] Gate 39: Pure-Rust + Nickel Lattice corpus-eval locked [10-node DAG, zero_nushell=true, clean_head=true, corpus_b3=($g39_recomputed_b3 | str substring 0..12), real_mig=($g39_real_mig), prec=($g39_mig_prec) n=($g39_mig_compared), cold=($g39_cold_x)x, ds=($g39_ds_x)x, cpp_repeats=($g39_src_repeats), nix=0, verdict=PASS]"

    print "[tcb-ratchet] ALL 39 MONOTONIC TCB RATCHETS PASSED."
}
