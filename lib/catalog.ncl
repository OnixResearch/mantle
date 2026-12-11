# crunch stdlib: pre-admitted binary catalog (zero-nixpkgs hot path).
#
# Matches OnixOS's `CatalogLock` schema (`schema_version = 1`,
# `system | [| 'X86_64Linux, 'Aarch64Linux |]`, `packages | { _ : CatalogEntry }`)
# with fail-closed store-path, BLAKE3, revision, SRI NAR-hash, and cross-arch
# validators. Provides `resolve`, `bin`, `store_roots`, and `to_drv_input` so
# Mantle Nickel derivations consume pre-admitted base tools with ZERO `nixpkgs`
# evaluation.

let max_package_name_bytes = 128 in
let max_bin_name_bytes = 128 in
let max_catalog_packages = 4096 in

# Nix base32 alphabet excludes e, o, t, u (32 characters: 0-9, a-d, f-n, p-s, v-z).
let nix_store_path_regex = "^/nix/store/[0-9a-df-np-sv-z]{32}-[A-Za-z0-9+_?=-][A-Za-z0-9+._?=-]{0,210}$" in
let blake3_hex_regex = "^[0-9a-f]{64}$" in
let sha1_hex_regex = "^[0-9a-f]{40}$" in
let sri_nar_hash_regex = "^(sha256|sha512|blake3)-[A-Za-z0-9+/]+=*$" in
let package_name_regex = "^[A-Za-z0-9][A-Za-z0-9._+-]*$" in
let bin_name_regex = "^[A-Za-z0-9._+-]+$" in

let is_valid_nix_store_path_str : String -> Bool = fun value =>
  std.string.is_match nix_store_path_regex value
  && !std.string.contains ".." value
in

let is_valid_blake3_hex_str : String -> Bool = fun value =>
  std.string.is_match blake3_hex_regex value
in

let is_valid_source_rev_str : String -> Bool = fun value =>
  std.string.is_match sha1_hex_regex value
  || std.string.is_match blake3_hex_regex value
in

let is_valid_sri_nar_hash_str : String -> Bool = fun value =>
  let len = std.string.length value in
  len >= 12
  && len <= 256
  && std.string.is_match sri_nar_hash_regex value
in

let is_valid_package_name_str : String -> Bool = fun value =>
  let len = std.string.length value in
  len >= 1
  && len <= max_package_name_bytes
  && !std.string.contains ".." value
  && std.string.is_match package_name_regex value
in

let is_valid_bin_name_str : String -> Bool = fun value =>
  let len = std.string.length value in
  len >= 1
  && len <= max_bin_name_bytes
  && value != "."
  && value != ".."
  && !std.string.contains "/" value
  && !std.string.contains "\\" value
  && std.string.is_match bin_name_regex value
in

let CatalogSystem
  | doc "Target Linux architecture enum matching OnixOS's `CatalogLock` schema."
  = [| 'X86_64Linux, 'Aarch64Linux |]
in

let system_to_tag_fn
  : [| 'X86_64Linux, 'Aarch64Linux |] -> String
  = std.string.from_enum
in

let system_to_triple_fn
  : [| 'X86_64Linux, 'Aarch64Linux |] -> String
  = fun sys =>
    sys
    |> match {
      'X86_64Linux => "x86_64-linux",
      'Aarch64Linux => "aarch64-linux",
    }
in

let SchemaVersion
  | doc "Exact schema version 1 for `CatalogLock`."
  = std.contract.from_validator (fun value =>
    if std.is_number value && value == 1 then
      'Ok
    else
      'Error { message = "CatalogLock schema_version must be 1, got: %{std.serialize 'Json value}" }
  )
in

let NixStorePath
  | doc "Validates a canonical `/nix/store/<32-nixbase32>-<name>` store path."
  = std.contract.from_validator (fun value =>
    if std.is_string value && is_valid_nix_store_path_str value then
      'Ok
    else
      'Error { message = "expected a valid /nix/store/<32-nixbase32>-<name> path, got: %{std.serialize 'Json value}" }
  )
in

let Blake3Hex
  | doc "Validates a 64-character lowercase hexadecimal BLAKE3 digest."
  = std.contract.from_validator (fun value =>
    if std.is_string value && is_valid_blake3_hex_str value then
      'Ok
    else
      'Error { message = "expected a 64-char lowercase hex BLAKE3 digest, got: %{std.serialize 'Json value}" }
  )
in

let SourceRev
  | doc "Validates an immutable lowercase hex source revision (40-char SHA-1 or 64-char SHA-256)."
  = std.contract.from_validator (fun value =>
    if std.is_string value && is_valid_source_rev_str value then
      'Ok
    else
      'Error { message = "source_rev must be an immutable lowercase 40-char SHA-1 or 64-char SHA-256 hex digest, got: %{std.serialize 'Json value}" }
  )
in

let SriNarHash
  | doc "Validates an SRI NAR hash (`sha256-...`, `sha512-...`, or `blake3-...`)."
  = std.contract.from_validator (fun value =>
    if std.is_string value && is_valid_sri_nar_hash_str value then
      'Ok
    else
      'Error { message = "nar_hash must be a valid SRI hash (sha256-..., sha512-..., or blake3-...), got: %{std.serialize 'Json value}" }
  )
in

let CatalogEntry
  | doc m%"
    Closed record contract for a single pre-admitted binary package entry in a
    `CatalogLock`.
  "%
  = {
    store_path | NixStorePath,
    blake3 | Blake3Hex,
    system | CatalogSystem,
    source_rev | SourceRev,
    nar_hash | SriNarHash | optional,
  }
in

let CatalogLockRecord = {
  schema_version | SchemaVersion | default = 1,
  system | CatalogSystem,
  packages | { _ : CatalogEntry },
} in

let CatalogLock
  | doc m%"
    Closed record contract matching OnixOS's `CatalogLock` schema (`schema_version = 1`,
    `system`, `packages`). Enforces fail-closed validation of package keys, bounded
    catalog size, and exact cross-architecture consistency (`entry.system == lock.system`).
  "%
  = std.contract.Sequence [
    CatalogLockRecord,
    std.contract.from_validator (fun lock =>
      let names = std.record.fields lock.packages in
      let count = std.array.length names in
      if count > max_catalog_packages then
        'Error {
          message = "CatalogLock packages count exceeds maximum of %{std.string.from_number max_catalog_packages}",
        }
      else
        let bad_names = std.array.filter (fun name => !(is_valid_package_name_str name)) names in
        if std.array.length bad_names > 0 then
          'Error {
            message = "CatalogLock contains invalid package name '%{std.array.at 0 bad_names}'",
          }
        else
          let mismatched =
            std.array.filter
              (fun name => (std.record.get name lock.packages).system != lock.system)
              names
          in
          if std.array.length mismatched > 0 then
            let bad_pkg = std.array.at 0 mismatched in
            let bad_sys = (std.record.get bad_pkg lock.packages).system in
            'Error {
              message = "cross-arch catalog mismatch for package '%{bad_pkg}': lock targets %{system_to_tag_fn lock.system} but entry targets %{system_to_tag_fn bad_sys}",
            }
          else
            'Ok
    ),
  ]
in

let CatalogLockContract = CatalogLock in

let resolve_fn = fun lock pkg_name =>
  let checked_lock = lock | CatalogLockContract in
  let name_str = pkg_name | String in
  if !(is_valid_package_name_str name_str) then
    std.fail_with "catalog.resolve: invalid package name '%{name_str}'"
  else if !(std.record.has_field name_str checked_lock.packages) then
    std.fail_with "catalog.resolve: package '%{name_str}' not found in pre-admitted catalog for %{system_to_triple_fn checked_lock.system}"
  else
    std.record.get name_str checked_lock.packages
in

let bin_fn = fun lock pkg_name bin_name =>
  let entry = resolve_fn lock pkg_name in
  let binary = bin_name | String in
  if !(is_valid_bin_name_str binary) then
    std.fail_with "catalog.bin: invalid binary name '%{binary}' (must be a single safe filename without '/' or '..')"
  else
    "%{entry.store_path}/bin/%{binary}"
in

let store_roots_fn = fun lock =>
  let checked_lock = lock | CatalogLockContract in
  let names = std.record.fields checked_lock.packages in
  std.array.map (fun name => (std.record.get name checked_lock.packages).store_path) names
in

let to_drv_input_fn = fun lock pkg_name =>
  let entry = resolve_fn lock pkg_name in
  'StorePath entry.store_path
in

let CatalogSystemContract = CatalogSystem in
let SchemaVersionContract = SchemaVersion in
let NixStorePathContract = NixStorePath in
let Blake3HexContract = Blake3Hex in
let SourceRevContract = SourceRev in
let SriNarHashContract = SriNarHash in
let CatalogEntryContract = CatalogEntry in

{
  # Atomic validators & enums
  CatalogSystem = CatalogSystemContract,
  SchemaVersion = SchemaVersionContract,
  NixStorePath = NixStorePathContract,
  Blake3Hex = Blake3HexContract,
  SourceRev = SourceRevContract,
  SriNarHash = SriNarHashContract,

  # Schema contracts
  CatalogEntry = CatalogEntryContract,
  CatalogLock = CatalogLockContract,

  # Static-typed architecture helpers
  system_to_tag = system_to_tag_fn,
  system_to_triple = system_to_triple_fn,

  # Zero-nixpkgs hot-path consumption helpers
  resolve
    | doc "Look up a pre-admitted `CatalogEntry` by package name in a validated `CatalogLock`. Fails closed on unknown package or arch mismatch."
    = resolve_fn,

  bin
    | doc "Resolve `<store_path>/bin/<bin_name>` for a pre-admitted package without evaluating `nixpkgs`."
    = bin_fn,

  store_roots
    | doc "Return the deterministic array of all pre-admitted `/nix/store/...` roots declared in a `CatalogLock`."
    = store_roots_fn,

  to_drv_input
    | doc "Convert a pre-admitted catalog package into a typed Mantle `'StorePath` derivation input variant for direct consumption in `inputs` or `drv-s%\"...\"%`."
    = to_drv_input_fn,
}
