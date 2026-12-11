# crunch stdlib: Derivation contract.
#
# Native Nickel 1.18 closed record contract describing what the Rust glue layer
# consumes, plus overridable `not_exported` builder metadata (`pname`, `version`,
# `meta`, `passthru`) that stay invisible to JSON/Serde export while enabling
# lazy `&` overrides (e.g. `Pkg & { version = "2.0" }`).
# Every field has a doc annotation for `nickel query` discoverability.

let { Name, System, Input, Sandbox, SymbolicOrString, .. } = import "contracts.ncl" in
let { FixedOutput } = import "fixed_output.ncl" in
let Gate = (import "finish_gates.ncl").Gate in
let PositiveNumber = std.contract.from_validator (fun value =>
  if std.is_number value && value > 0 then 'Ok
  else 'Error { message = "expected a positive bounded workspace number" }
) in
let Workspace = {
  schema | String | default = "mantle-stateful-workspace-policy-v1",
  mode | [| 'none, 'immutable-snapshot, 'mutable-session |] | default = 'none,
  fallback | [| 'fail, 'to-none |] | default = 'fail,
  workspace_id | String | optional,
  snapshot_ref | String | optional,
  guest_path | String | default = "/build/.mantle-workspace",
  compatibility | {
    authority_class | String | default = "local-default",
    action_class | String | default = "default",
    toolchain_refs | Array String | default = [],
  } | default = {},
  quota | {
    bytes_max | PositiveNumber | default = 4294967296,
    files_max | PositiveNumber | default = 100000,
    snapshots_max | PositiveNumber | default = 8,
  } | default = {},
  retention | {
    workspace_count_max | PositiveNumber | default = 64,
    idle_generations_max | PositiveNumber | default = 16,
    age_generations_max | PositiveNumber | default = 256,
    quarantine_count_max | PositiveNumber | default = 16,
  } | default = {},
  scrub | {
    sensitive_paths | Array String | default = [".netrc", ".npmrc", ".pypirc"],
    secret_markers | Array String | default = ["authorization", "bearer ", "credential", "password", "private-key", "secret", "token="],
    scan_depth_max | PositiveNumber | default = 128,
    path_bytes_max | PositiveNumber | default = 4096,
    reject_host_paths | Bool | default = true,
  } | default = {},
  snapshot | {
    enabled | Bool | default = false,
    require_clean_scrub | Bool | default = true,
  } | default = {},
  clean_rebuild | {
    enabled | Bool | default = false,
    require_declared_inputs | Bool | default = true,
  } | default = {},
} in
let PlanInputs = std.contract.from_validator (fun value =>
  let checked = value | Array Input in
  let names = std.array.fold_left (fun acc input =>
    if std.is_enum input then
      input |> match {
        'PlanOutput ref => acc @ [ref.name],
        _ => acc,
      }
    else if std.is_record input && std.record.has_field "producer" input then
      acc @ [input.name]
    else
      acc
  ) [] checked in
  let unique = std.array.fold_left (fun seen name =>
    if std.array.elem name seen then seen else seen @ [name]
  ) [] names in
  if std.array.length names <= 16 && std.array.length unique == std.array.length names
  then 'Ok
  else 'Error { message = "plan-output input names must be unique and at most 16 references are allowed" }
) in
{
  name | Name
    | doc "Derivation name used in store paths (e.g. `hello-1.0`).",

  builder | SymbolicOrString
    | doc m%%"Executable path or Nickel 1.18 symbolic string (`drv-s%"%{dep}/bin/tool"%`) invoked to run the build."%%,

  pname | String
    | doc "Optional overridable package name metadata for lazy `&` overrides. Never exported to JSON or Serde."
    | optional
    | not_exported,

  version | String
    | doc "Optional overridable package version metadata for lazy `&` overrides. Never exported to JSON or Serde."
    | optional
    | not_exported,

  meta | { _ : Dyn }
    | doc "Optional non-exported package metadata (description, license, maintainers, etc.). Never exported to JSON or Serde."
    | optional
    | not_exported,

  passthru | { _ : Dyn }
    | doc "Optional non-exported auxiliary values attached for downstream Nickel consumers. Never exported to JSON or Serde."
    | optional
    | not_exported,

  system | System
    | doc "Target platform."
    | default = 'x86_64-linux,

  args | Array SymbolicOrString
    | doc "Arguments passed to the builder. Plain strings or Nickel 1.18 symbolic strings."
    | default = [],

  outputs | Array String
    | doc "Output names. Each gets its own store path."
    | default = ["out"],

  dynamic_plan_outputs | Array String
    | doc "Output names that may contain native mantle-plan-v1 or mantle-plan-v2 dynamic build plans. Each name must also appear in outputs."
    | default = [],

  finish_gates | Gate
    | doc "Optional explicit adoption of versioned post-install gates. Existing derivations without this field keep their legacy behavior."
    | optional,

  env | { _ : SymbolicOrString }
    | doc "Environment variables set during the build. Values may be plain strings or Nickel 1.18 symbolic strings. Output paths and system are auto-populated by the glue layer."
    | default = {},

  inputs | PlanInputs
    | doc "Build inputs. Accepts typed ADT variants (`'StorePath`, `'Drv`, `'DrvFile`, `'Output`, `'PlanOutput`) or legacy untagged forms. Each plan-root name is unique (at most 16); use `{{mantle-plan-output:<name>}}` or symbolic strings in builder/args/env."
    | default = [],

  fixed_output | FixedOutput
    | doc "Fixed-output derivation parameters. Only set for FODs (fetchers, fixed downloads)."
    | optional,

  addressing_mode | [| 'input-addressed, 'content-addressed |]
    | doc "How output paths are computed. 'input-addressed: from derivation inputs (deterministic before build). 'content-addressed: from build output content (deterministic after build)."
    | default = 'content-addressed,

  sandbox | Sandbox
    | doc "Sandbox preference. Build execution ships only for 'native today; 'oci and 'wasm stay reserved for future backends."
    | default = 'native,

  workspace | Workspace
    | doc "Explicit retained-tool workspace policy. Mutable sessions are practical-only and never publish strong shared action results."
    | optional,
}
