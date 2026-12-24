# Mantle TCB stdlib contracts.
#
# First-class typed Nickel contracts mirroring Mantle's Verus-verified TCB
# invariants (sealed store hashes, store paths, BLAKE3/SHA-256 digests,
# safe crate names, loopback-only HTTP endpoints, RFC1918 direct LAN IPs,
# and strict SemVer 2.0.0 versions).

let nixbase32_char = "[0123456789abcdfghijklmnpqrsvwxyz]" in
let store_name_chars = "[A-Za-z0-9._+?=-]+" in

let store_hash32_regex = "^%{nixbase32_char}{32}$" in
let nix_store_path_regex = "^/nix/store/%{nixbase32_char}{32}-%{store_name_chars}$" in
let mantle_store_path_regex = "^/mantle/store/%{nixbase32_char}{32}-%{store_name_chars}$" in
let blake3_hex64_regex = "^[0-9a-f]{64}$" in
let sha256_sri_hash_regex = "^sha256-[A-Za-z0-9+/]{43}=$" in
let safe_crate_name_regex = "^[a-zA-Z_][a-zA-Z0-9_-]{0,63}$" in

let port_1_to_65535 = "([1-9][0-9]{0,3}|[1-5][0-9]{4}|6[0-4][0-9]{3}|65[0-4][0-9]{2}|655[0-2][0-9]|6553[0-5])" in
let loopback_http_url_regex = "^http://(127\\.0\\.0\\.1|localhost|\\[::1\\]):%{port_1_to_65535}$" in

let ipv4_octet = "(25[0-5]|2[0-4][0-9]|1[0-9]{2}|[1-9][0-9]|[0-9])" in
let direct_lan_ipv4_regex =
  "^(10\\.%{ipv4_octet}\\.%{ipv4_octet}\\.%{ipv4_octet}"
  ++ "|172\\.(1[6-9]|2[0-9]|3[0-1])\\.%{ipv4_octet}\\.%{ipv4_octet}"
  ++ "|192\\.168\\.%{ipv4_octet}\\.%{ipv4_octet})$"
in

let semver_num = "(0|[1-9][0-9]*)" in
let semver_pre_id = "(0|[1-9][0-9]*|[0-9]*[a-zA-Z-][0-9a-zA-Z-]*)" in
let semver_build_id = "[0-9a-zA-Z-]+" in
let semver_regex =
  "^%{semver_num}\\.%{semver_num}\\.%{semver_num}"
  ++ "(-%{semver_pre_id}(\\.%{semver_pre_id})*)?"
  ++ "(\\+%{semver_build_id}(\\.%{semver_build_id})*)?$"
in

let is_store_hash32 = fun value =>
  std.is_string value
  && std.string.length value == 32
  && std.string.is_match store_hash32_regex value
in

let is_nix_store_path = fun value =>
  std.is_string value
  && !std.string.is_match "\\.\\." value
  && std.string.is_match nix_store_path_regex value
in

let is_mantle_store_path = fun value =>
  std.is_string value
  && !std.string.is_match "\\.\\." value
  && std.string.is_match mantle_store_path_regex value
in

let is_blake3_hex64 = fun value =>
  std.is_string value
  && std.string.length value == 64
  && std.string.is_match blake3_hex64_regex value
in

let is_sha256_sri_hash = fun value =>
  std.is_string value
  && std.string.length value == 51
  && std.string.is_match sha256_sri_hash_regex value
in

let is_safe_crate_name = fun value =>
  std.is_string value
  && std.string.length value >= 1
  && std.string.length value <= 64
  && std.string.is_match safe_crate_name_regex value
in

let is_loopback_http_url = fun value =>
  std.is_string value
  && std.string.is_match loopback_http_url_regex value
in

let is_direct_lan_ipv4 = fun value =>
  std.is_string value
  && std.string.is_match direct_lan_ipv4_regex value
in

let is_semver = fun value =>
  std.is_string value
  && std.string.is_match semver_regex value
in

{
  StoreHash32
    | doc "32-character lowercase Nix base32 hash (`0123456789abcdfghijklmnpqrsvwxyz`; strictly excludes e, o, t, u)."
    = std.contract.from_validator (fun value =>
      if is_store_hash32 value then
        'Ok
      else
        'Error { message = "expected 32-char lowercase nixbase32 StoreHash32 (excluding e, o, t, u), got: %{std.serialize 'Json value}" }
    ),

  NixStorePath
    | doc "Validated `/nix/store/<32-char nixbase32>-<name>` path with no `..` traversal."
    = std.contract.from_validator (fun value =>
      if is_nix_store_path value then
        'Ok
      else
        'Error { message = "expected valid /nix/store/<hash32>-<name> NixStorePath without '..', got: %{std.serialize 'Json value}" }
    ),

  MantleStorePath
    | doc "Validated `/mantle/store/<32-char nixbase32>-<name>` path with no `..` traversal."
    = std.contract.from_validator (fun value =>
      if is_mantle_store_path value then
        'Ok
      else
        'Error { message = "expected valid /mantle/store/<hash32>-<name> MantleStorePath without '..', got: %{std.serialize 'Json value}" }
    ),

  StorePath
    | doc "Validated store path under either `/nix/store/` or `/mantle/store/`."
    = std.contract.from_validator (fun value =>
      if is_nix_store_path value || is_mantle_store_path value then
        'Ok
      else
        'Error { message = "expected valid NixStorePath or MantleStorePath, got: %{std.serialize 'Json value}" }
    ),

  Blake3Hex64
    | doc "64-character lowercase hexadecimal BLAKE3 digest."
    = std.contract.from_validator (fun value =>
      if is_blake3_hex64 value then
        'Ok
      else
        'Error { message = "expected 64-char lowercase hex Blake3Hex64, got: %{std.serialize 'Json value}" }
    ),

  Sha256SriHash
    | doc "Subresource Integrity SHA-256 hash (`sha256-<43 base64 chars>=`)."
    = std.contract.from_validator (fun value =>
      if is_sha256_sri_hash value then
        'Ok
      else
        'Error { message = "expected valid Sha256SriHash (`sha256-<43 base64>=`), got: %{std.serialize 'Json value}" }
    ),

  SafeCrateName
    | doc "Validated crate identifier (`^[a-zA-Z_][a-zA-Z0-9_-]{0,63}$`) rejecting traversal, slashes, whitespace, and control bytes."
    = std.contract.from_validator (fun value =>
      if is_safe_crate_name value then
        'Ok
      else
        'Error { message = "expected valid SafeCrateName (`^[a-zA-Z_][a-zA-Z0-9_-]{0,63}$`), got: %{std.serialize 'Json value}" }
    ),

  LoopbackHttpUrl
    | doc "Strict loopback HTTP origin (`http://127.0.0.1:<port>`, `http://localhost:<port>`, or `http://[::1]:<port>`) with port 1..=65535 and no path, query, fragment, or userinfo."
    = std.contract.from_validator (fun value =>
      if is_loopback_http_url value then
        'Ok
      else
        'Error { message = "expected strict loopback HTTP URL with port 1..=65535 and no path/query/fragment/userinfo, got: %{std.serialize 'Json value}" }
    ),

  DirectLanIpv4
    | doc "Strict RFC1918 private LAN IPv4 address (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`); rejects CGNAT `100.64.0.0/10`, `0.0.0.0`, loopback, and public IPs."
    = std.contract.from_validator (fun value =>
      if is_direct_lan_ipv4 value then
        'Ok
      else
        'Error { message = "expected RFC1918 DirectLanIpv4 (10/8, 172.16/12, 192.168/16), got: %{std.serialize 'Json value}" }
    ),

  Semver
    | doc "Strict Semantic Versioning 2.0.0 string (`MAJOR.MINOR.PATCH` with optional prerelease and build metadata)."
    = std.contract.from_validator (fun value =>
      if is_semver value then
        'Ok
      else
        'Error { message = "expected strict Semver (MAJOR.MINOR.PATCH[-pre][+build]), got: %{std.serialize 'Json value}" }
    ),
}
