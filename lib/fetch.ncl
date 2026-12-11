# crunch stdlib: fetch helpers.
#
# Produce fixed-output derivation records for downloading files,
# tarballs, and git repositories. The Rust orchestrator recognises
# `builder = "builtin:fetchurl"` and executes the fetch directly
# (no sandbox).

let contracts = import "contracts.ncl" in
let Derivation = import "derivation.ncl" in

let Url
  | doc "Validates a URL string (http://, https://, or file://)."
  = std.contract.from_validator (fun value =>
    if std.is_string value
      && std.string.length value > 0
      && std.string.is_match "^(https?|file)://" value
    then 'Ok
    else 'Error { message = "expected a URL (http://, https://, or file://), got: %{std.serialize 'Json value}" }
  )
in

let Hash
  | doc "Validates an SRI hash (algo-base64) or a hex hash (64+ hex chars for sha256)."
  = std.contract.from_validator (fun value =>
    if std.is_string value
      && std.string.length value > 0
      && (std.string.is_match "^(sha256|sha512|sha1|md5|blake3)-[A-Za-z0-9+/]+=*$" value
          || std.string.is_match "^[0-9a-f]{32,}$" value)
    then 'Ok
    else 'Error { message = "expected an SRI hash (sha256-...) or hex hash, got: %{std.serialize 'Json value}" }
  )
in

# Extract the filename from a URL (everything after the last /).
let url_basename = fun url =>
  let parts = std.string.split "/" url in
  std.array.last parts
in

# Detect hash algorithm from SRI prefix ("blake3-..." -> 'blake3).
# Falls back to 'sha256 for hex hashes or unknown prefixes.
let detect_algo = fun hash =>
  if std.string.is_match "^blake3-" hash then 'blake3
  else if std.string.is_match "^sha512-" hash then 'sha512
  else if std.string.is_match "^sha1-" hash then 'sha1
  else if std.string.is_match "^md5-" hash then 'md5
  else 'sha256
in

let add_fetch_policy_env = fun params env =>
  if std.record.has_field "fetch_policy" params then
    std.record.insert "fetch_policy" params.fetch_policy env
  else
    env
in

let UrlContract = Url in
let HashContract = Hash in

let GitRev
  | doc "Validates an immutable lowercase hex git revision (40-char SHA-1 or 64-char SHA-256)."
  = std.contract.from_validator (fun value =>
    if std.is_string value
      && (std.string.is_match "^[0-9a-f]{40}$" value
          || std.string.is_match "^[0-9a-f]{64}$" value)
    then
      'Ok
    else
      'Error { message = "git rev must be an immutable lowercase 40-char SHA-1 or 64-char SHA-256 hex digest" }
  )
in

let FromSourceOpts
  | doc "Optional overrides (`name`, `fetch_policy`) when lowering a typed `Source` ADT to a fixed-output derivation."
  = {
    name | contracts.Name | optional,
    fetch_policy | String | optional,
  }
in

let apply_from_source_opts = fun opts base =>
  let with_name =
    if std.record.has_field "name" opts then
      std.record.insert "name" opts.name base
    else
      base
  in
  if std.record.has_field "fetch_policy" opts then
    std.record.insert "fetch_policy" opts.fetch_policy with_name
  else
    with_name
in

let fetchurl_fn = fun params =>
  let the_url = params.url in
  let the_hash = params.hash in
  let the_name =
    if std.record.has_field "name" params
    then params.name
    else url_basename the_url
  in
  let the_algo = detect_algo the_hash in
  let the_fixed_output = { hash = the_hash, algo = the_algo, mode = 'flat } in
  let the_env = add_fetch_policy_env params { url = the_url } in
  {
    name = the_name,
    builder = "builtin:fetchurl",
    system = 'x86_64-linux,
    args = [],
    outputs = ["out"],
    env = the_env,
    inputs = [],
    fixed_output = the_fixed_output,
    addressing_mode = 'input-addressed,
    sandbox = 'native,
  }
in

let fetchTarball_fn = fun params =>
  let the_url = params.url in
  let the_hash = params.hash in
  let the_name =
    if std.record.has_field "name" params
    then params.name
    else
      url_basename the_url
        |> std.string.replace ".tar.gz" ""
        |> std.string.replace ".tar.xz" ""
        |> std.string.replace ".tar.bz2" ""
        |> std.string.replace ".tar.zst" ""
        |> std.string.replace ".tgz" ""
        |> std.string.replace ".txz" ""
  in
  let the_algo = detect_algo the_hash in
  let the_fixed_output = { hash = the_hash, algo = the_algo, mode = 'recursive } in
  let the_env = add_fetch_policy_env params { url = the_url, unpack = "1" } in
  {
    name = the_name,
    builder = "builtin:fetchurl",
    system = 'x86_64-linux,
    args = [],
    outputs = ["out"],
    env = the_env,
    inputs = [],
    fixed_output = the_fixed_output,
    addressing_mode = 'input-addressed,
    sandbox = 'native,
  }
in

let fetchGit_fn = fun params =>
  let the_url = params.url in
  let the_rev = params.rev in
  let the_hash = params.hash in
  let the_name =
    if std.record.has_field "name" params
    then params.name
    else
      url_basename the_url
        |> std.string.replace ".git" ""
  in
  let the_algo = detect_algo the_hash in
  let the_fixed_output = { hash = the_hash, algo = the_algo, mode = 'recursive } in
  let the_env = add_fetch_policy_env params { url = the_url, type = "git", rev = the_rev } in
  {
    name = the_name,
    builder = "builtin:fetchurl",
    system = 'builtin,
    args = [],
    outputs = ["out"],
    env = the_env,
    inputs = [],
    fixed_output = the_fixed_output,
    addressing_mode = 'input-addressed,
    sandbox = 'native,
  }
in

let FromSourceOptsContract = FromSourceOpts in

let from_source_with_fn = fun opts src =>
  let checked_opts = opts | FromSourceOptsContract in
  src
  |> match {
    'Git { url = src_url, rev = src_rev, hash = src_hash } =>
      fetchGit_fn (
        apply_from_source_opts
          checked_opts
          {
            url = src_url | UrlContract,
            rev = src_rev | GitRev,
            hash = src_hash | HashContract,
          }
      ),
    'Url { url = src_url, hash = src_hash, unpack ? false } =>
      let params =
        apply_from_source_opts
          checked_opts
          {
            url = src_url | UrlContract,
            hash = src_hash | HashContract,
          }
      in
      if (unpack | Bool) then
        fetchTarball_fn params
      else
        fetchurl_fn params,
    'Local { root, .. } =>
      std.fail_with "fetch.from_source: cannot lower 'Local source (root = \"%{root}\") to a builtin:fetchurl fixed-output derivation; local workspace trees are ingested via crunch-source-core",
  }
in

{
  fetchurl
    | doc "Download a file by URL. Hash is over raw file bytes (flat mode)."
    = fetchurl_fn,

  fetchTarball
    | doc "Download a tarball, decompress, extract, strip top-level dir. Hash is NAR of unpacked tree."
    = fetchTarball_fn,

  fetchGit
    | doc "Clone a git repository at a specific revision. Hash is NAR of the checkout (no .git/)."
    = fetchGit_fn,

  from_source_with
    | doc m%"
      Lower a typed `lib/source.ncl` `Source` ADT (`'Git` or `'Url`) to a
      `builtin:fetchurl` fixed-output derivation with optional `{ name?, fetch_policy? }`
      overrides. Fails closed on `'Local` sources, which are ingested via
      `crunch-source-core`.
    "%
    = from_source_with_fn,

  from_source
    | doc m%"
      Lower a typed `lib/source.ncl` `Source` ADT (`'Git` or `'Url`) to a
      `builtin:fetchurl` fixed-output derivation. Delegates to `fetchGit`,
      `fetchTarball` (`unpack == true`), or `fetchurl` (`unpack == false`), and
      fails closed on `'Local`.
    "%
    = fun src => from_source_with_fn {} src,

  from_source_named
    | doc "Lower a typed `lib/source.ncl` `Source` ADT (`'Git` or `'Url`) to a `builtin:fetchurl` fixed-output derivation with an explicit derivation `name`."
    = fun drv_name src => from_source_with_fn { name = drv_name } src,

  # Re-export contracts for external use.
  Url = UrlContract,
  Hash = HashContract,
  FromSourceOpts = FromSourceOptsContract,
}
