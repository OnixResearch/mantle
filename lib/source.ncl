# crunch stdlib: typed Source ADT aligned with `crunch-source-core`.
#
# Provides an algebraic data type for declaring build sources (`'Local`, `'Git`,
# `'Url`) with boundary contracts validating non-traversal relative paths,
# immutable git revisions (SHA-1 or SHA-256 hex), safe locators, and hashes.

let fetch = import "fetch.ncl" in

let max_projection_components = 64 in
let max_locator_bytes = 4096 in
let secret_query_fields = ["token", "key", "password", "secret", "signature", "sig", "auth"] in

let has_secret_query = fun url =>
  let parts = std.string.split "?" url in
  if std.array.length parts <= 1 then
    false
  else
    let query = std.array.at 1 parts in
    let fields = std.string.split "&" query |> std.array.filter (fun f => std.string.length f > 0) in
    std.array.any (fun field =>
      let key = std.array.at 0 (std.string.split "=" field) |> std.string.lowercase in
      std.array.elem key secret_query_fields
    ) fields
in

let is_valid_relative_segments = fun value =>
  std.is_string value
  && std.string.length value > 0
  && !std.string.is_match "^/" value
  && !std.string.contains "\\" value
  && (
    let segments = std.string.split "/" value in
    std.array.length segments > 0
    && std.array.length segments <= max_projection_components
    && std.array.all (fun seg => std.string.length seg > 0 && seg != "." && seg != "..") segments
  )
in

let RelativeRoot
  | doc "Validates a non-traversal relative source root (`.` or normalized relative path)."
  = std.contract.from_validator (fun value =>
    if value == "." || is_valid_relative_segments value then
      'Ok
    else
      'Error { message = "source root must be '.' or a normalized relative path without leading '/', '\\', empty segments, '.' or '..'" }
  )
in

let RelativePattern
  | doc "Validates a non-traversal relative include/exclude pattern (e.g. `**`, `src/**/*.rs`)."
  = std.contract.from_validator (fun value =>
    if is_valid_relative_segments value then
      'Ok
    else
      'Error { message = "source pattern must be a normalized relative pattern without leading '/', '\\', empty segments, '.' or '..'" }
  )
in

let Url
  | doc "Validates a locator URL (http://, https://, or file://) without userinfo (`@`), fragments (`#`), or secret query parameters."
  = std.contract.from_validator (fun value =>
    if std.is_string value
      && std.string.length value > 0
      && std.string.length value <= max_locator_bytes
      && std.string.is_match "^(https?|file)://" value
      && !std.string.contains "@" value
      && !std.string.contains "#" value
      && !has_secret_query value
    then
      'Ok
    else
      'Error { message = "source url must be a bounded http(s):// or file:// locator without userinfo, fragment, or secret query fields" }
  )
in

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

let Hash = fetch.Hash in

let Source
  | doc m%"
    Typed source algebraic data type aligned with `crunch-source-core`:
    - `'Local { root, include?, exclude? }`
    - `'Git { url, rev, hash }`
    - `'Url { url, hash, unpack? }`
  "%
  = [|
    'Local {
      root | RelativeRoot,
      include | Array RelativePattern | default = ["**"],
      exclude | Array RelativePattern | default = [],
    },
    'Git {
      url | Url,
      rev | GitRev,
      hash | Hash,
    },
    'Url {
      url | Url,
      hash | Hash,
      unpack | Bool | default = false,
    },
  |]
in

let RelativeRootContract = RelativeRoot in
let RelativePatternContract = RelativePattern in
let UrlContract = Url in
let GitRevContract = GitRev in
let HashContract = Hash in
let SourceContract = Source in

{
  RelativeRoot = RelativeRootContract,
  RelativePattern = RelativePatternContract,
  Url = UrlContract,
  GitRev = GitRevContract,
  Hash = HashContract,
  Source = SourceContract,

  local
    | doc "Construct a validated `'Local` source variant with default `include = [\"**\"]` and `exclude = []`."
    = fun spec => ('Local spec) | SourceContract,

  git
    | doc "Construct a validated `'Git` source variant requiring an immutable git revision and hash."
    = fun spec => ('Git spec) | SourceContract,

  url
    | doc "Construct a validated `'Url` source variant with default `unpack = false`."
    = fun spec => ('Url spec) | SourceContract,
}
