# Typed contracts for identity-bound foreign execution profiles.

let NonEmptyString = (import "../../contracts/vein_shared.ncl").NonEmptyString in

let NonNegativeInteger = (import "../../contracts/vein_shared.ncl").NonNegativeInteger in

let ForeignScope = std.contract.from_predicate (fun value =>
  value == "foreign-bound"
) in

let DeclaredEnvironment = std.contract.from_predicate (fun value =>
  value == "declared-only"
) in

let NetworkMode = std.contract.from_predicate (fun value =>
  value == "deny" || value == "allow-declared"
) in

let FalseOnly = std.contract.from_predicate (fun value =>
  value == false
) in

let EmptyArray = std.contract.from_predicate (fun value =>
  std.is_array value && std.array.length value == 0
) in

let ExactFields = (import "../../contracts/vein_shared.ncl").ExactFields in

let ResourceLimits = {
  min_memory_bytes | NonNegativeInteger,
} in

let ExactResourceLimits = ExactFields ["min_memory_bytes"] in

let ExecutionProfileContract = {
  schema | NonEmptyString,
  profile_id | NonEmptyString,
  scope | ForeignScope,
  environment_mode | DeclaredEnvironment,
  fixed_environment | { _ | String },
  protected_variables | Array NonEmptyString,
  provide_bin_sh | Bool,
  work_directory | NonEmptyString,
  network_mode | NetworkMode,
  allow_setid | FalseOnly,
  syscall_exceptions | EmptyArray,
  writable_prefixes | Array NonEmptyString,
  resource_limits | ResourceLimits | ExactResourceLimits,
  unsupported_capabilities | EmptyArray,
} in

{
  ExecutionProfile = ExecutionProfileContract,
  ExactExecutionProfile = ExactFields [
    "schema",
    "profile_id",
    "scope",
    "environment_mode",
    "fixed_environment",
    "protected_variables",
    "provide_bin_sh",
    "work_directory",
    "network_mode",
    "allow_setid",
    "syscall_exceptions",
    "writable_prefixes",
    "resource_limits",
    "unsupported_capabilities",
  ],
}
