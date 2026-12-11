# crunch stdlib: typed build & runtime capability contracts.
#
# Pure Nickel 1.18 algebraic data types and closed record contracts declaring
# exact build/runtime capabilities verified statically before any builder
# sandbox spawns. Mirrors `crates/crunch-glue/src/capabilities.rs` fail-closed.

let max_host_bytes = 253 in
let max_allowed_hosts = 64 in
let max_device_path_bytes = 256 in
let max_passthrough_devices = 32 in
let max_secret_id_bytes = 128 in
let max_secret_id_segments = 8 in
let max_secret_segment_bytes = 64 in
let max_unit_name_bytes = 128 in
let max_vault_secrets = 32 in

let is_valid_port_str : String -> Bool = fun port_str =>
  std.string.is_match "^[1-9][0-9]{0,4}$" port_str
  && (
    let n = std.string.to_number port_str in
    n >= 1 && n <= 65535
  )
in

let is_valid_host_str : String -> Bool = fun value =>
  let len = std.string.length value in
  len > 0
  && len <= max_host_bytes
  && !std.string.contains "*" value
  && !std.string.contains ".." value
  && !std.string.contains "/" value
  && !std.string.contains "\\" value
  && !std.string.contains "@" value
  && !std.string.contains "?" value
  && !std.string.contains "#" value
  && std.string.is_match
    "^[A-Za-z0-9]([A-Za-z0-9-]{0,61}[A-Za-z0-9])?(\\.[A-Za-z0-9]([A-Za-z0-9-]{0,61}[A-Za-z0-9])?)*(:[0-9]{1,5})?$"
    value
  && (
    let parts = std.string.split ":" value in
    if std.array.length parts == 1 then
      true
    else if std.array.length parts == 2 then
      is_valid_port_str (std.array.at 1 parts)
    else
      false
  )
in

let is_valid_device_path_str : String -> Bool = fun value =>
  let len = std.string.length value in
  len > 5
  && len <= max_device_path_bytes
  && std.string.is_match "^/dev/" value
  && !std.string.contains ".." value
  && !std.string.contains "//" value
  && !std.string.contains "\\" value
  && !std.string.contains "*" value
  && (
    let tail = std.string.substring 5 len value in
    let segments = std.string.split "/" tail in
    std.array.length segments > 0
    && std.array.all
      (fun seg =>
        std.string.length seg > 0
        && seg != "."
        && seg != ".."
        && std.string.is_match "^[A-Za-z0-9._+-]+$" seg
      )
      segments
  )
in

let is_valid_secret_id_str : String -> Bool = fun value =>
  let len = std.string.length value in
  len >= 3
  && len <= max_secret_id_bytes
  && !std.string.contains ".." value
  && !std.string.contains "*" value
  && std.string.is_match "^[a-z0-9][a-z0-9._-]*(\\/[a-z0-9][a-z0-9._-]*)+$" value
  && (
    let segments = std.string.split "/" value in
    let count = std.array.length segments in
    count >= 2
    && count <= max_secret_id_segments
    && std.array.all
      (fun seg =>
        let seg_len = std.string.length seg in
        seg_len > 0 && seg_len <= max_secret_segment_bytes
      )
      segments
  )
in

let is_valid_unit_name_str : String -> Bool = fun value =>
  let len = std.string.length value in
  len >= 1
  && len <= max_unit_name_bytes
  && !std.string.contains ".." value
  && !std.string.contains "/" value
  && !std.string.contains "\\" value
  && !std.string.contains "*" value
  && std.string.is_match "^[A-Za-z0-9][A-Za-z0-9._@:-]*$" value
in

let AllowedHost
  | doc "Validates a concrete DNS hostname (optional :port) with wildcards (`*`), paths, userinfo, and traversal forbidden."
  = std.contract.from_validator (fun value =>
    if std.is_string value && is_valid_host_str value then
      'Ok
    else
      'Error {
        message = "allowed_hosts entry must be a concrete hostname (optional :port) without wildcards ('*'), schemes, or paths; got: %{std.serialize 'Json value}",
      }
  )
in

let AllowedHosts
  | doc "Validates a non-empty bounded array of concrete allowed hosts (1..=64 entries, no wildcards)."
  = std.contract.Sequence [
    Array AllowedHost,
    std.contract.from_validator (fun value =>
      let count = std.array.length value in
      if count >= 1 && count <= max_allowed_hosts then
        'Ok
      else
        'Error {
          message = "allowed_hosts must contain between 1 and %{std.string.from_number max_allowed_hosts} concrete hosts",
        }
    ),
  ]
in

let DevicePath
  | doc "Validates a canonical `/dev/...` device node path with `..` traversal, wildcards, and empty segments forbidden."
  = std.contract.from_validator (fun value =>
    if std.is_string value && is_valid_device_path_str value then
      'Ok
    else
      'Error {
        message = "device passthrough path must be a canonical '/dev/...' path without '..' traversal, empty segments, or wildcards; got: %{std.serialize 'Json value}",
      }
  )
in

let DevicePaths
  | doc "Validates a non-empty bounded array of canonical `/dev/...` device paths (1..=32 entries)."
  = std.contract.Sequence [
    Array DevicePath,
    std.contract.from_validator (fun value =>
      let count = std.array.length value in
      if count >= 1 && count <= max_passthrough_devices then
        'Ok
      else
        'Error {
          message = "devices must contain between 1 and %{std.string.from_number max_passthrough_devices} canonical '/dev/...' paths",
        }
    ),
  ]
in

let SecretId
  | doc "Validates a hierarchical vault secret coordinate (`<namespace>/<name>[/<subkey>...]`) with traversal and wildcards forbidden."
  = std.contract.from_validator (fun value =>
    if std.is_string value && is_valid_secret_id_str value then
      'Ok
    else
      'Error {
        message = "secret_id must be a lowercase hierarchical coordinate '<namespace>/<name>' (2..=8 segments, no '..' or '*'); got: %{std.serialize 'Json value}",
      }
  )
in

let UnitName
  | doc "Validates a systemd/service unit identifier consuming a vault secret."
  = std.contract.from_validator (fun value =>
    if std.is_string value && is_valid_unit_name_str value then
      'Ok
    else
      'Error {
        message = "unit must be a valid bounded unit name without '/' or '..'; got: %{std.serialize 'Json value}",
      }
  )
in

let GpuVendor
  | doc "Supported GPU hardware accelerator vendor enum."
  = [| 'Amd, 'Nvidia, 'AppleMetal |]
in

let VaultMountMode
  | doc "Vault secret delivery mode. Only `'SocketEphemeral` is permitted; plaintext disk secret mounts are forbidden."
  = [| 'SocketEphemeral |]
in

let NetworkCap
  | doc m%"
    Typed network capability ADT verified before builder spawn:
    - `'None`: strictly offline (required for hermetic non-FOD builds)
    - `'FixedOutputOnly { allowed_hosts }`: bounded concrete host allowlist for FODs only
    - `'LoopbackOnly`: loopback interface only (127.0.0.1 / ::1), disallowed for hermetic builds
  "%
  = [|
    'None,
    'FixedOutputOnly { allowed_hosts | AllowedHosts },
    'LoopbackOnly,
  |]
in

let SandboxCap
  | doc m%"
    Typed sandbox isolation capability ADT:
    - `'StrictHermetic`: isolated namespace with no host device passthrough
    - `'DevicePassthrough { devices }`: explicit bounded `/dev/...` passthrough (forbidden in hermetic builds)
  "%
  = [|
    'StrictHermetic,
    'DevicePassthrough { devices | DevicePaths },
  |]
in

let HardwareCap
  | doc m%"
    Typed hardware capability ADT:
    - `'CpuOnly`: standard CPU execution (required for hermetic builds)
    - `'Gpu { vendor }`: GPU compute access for `'Amd`, `'Nvidia`, or `'AppleMetal`
    - `'Tpm2`: host TPM2 device attestation access
  "%
  = [|
    'CpuOnly,
    'Gpu { vendor | GpuVendor },
    'Tpm2,
  |]
in

let VaultSecretCap
  | doc "Closed record declaring an ephemeral socket-mounted vault secret. Plaintext disk mounts are structurally unrepresentable."
  = {
    secret_id | SecretId,
    unit | UnitName,
    mount_mode | VaultMountMode | default = 'SocketEphemeral,
  }
in

let VaultSecrets
  | doc "Bounded array of `VaultSecretCap` entries (<= 32) with unique `secret_id` coordinates."
  = std.contract.Sequence [
    Array VaultSecretCap,
    std.contract.from_validator (fun value =>
      let count = std.array.length value in
      if count > max_vault_secrets then
        'Error {
          message = "vault_secrets count exceeds maximum of %{std.string.from_number max_vault_secrets}",
        }
      else
        let unique_ids =
          std.array.fold_left
            (fun seen entry =>
              if std.array.elem entry.secret_id seen then seen else seen @ [entry.secret_id]
            )
            []
            value
        in
        if std.array.length unique_ids == count then
          'Ok
        else
          'Error { message = "vault_secrets must not contain duplicate secret_id coordinates" }
    ),
  ]
in

let CapabilityProfile
  | doc m%"
    Closed record contract describing a build or runtime capability profile.
    Defaults to maximally hermetic (`'None`, `'StrictHermetic`, `'CpuOnly`, `[]`).
  "%
  = {
    network | NetworkCap | default = 'None,
    sandbox | SandboxCap | default = 'StrictHermetic,
    hardware | HardwareCap | default = 'CpuOnly,
    vault_secrets | VaultSecrets | default = [],
  }
in

let network_is_none_fn
  : [| 'None, 'FixedOutputOnly { allowed_hosts : Array String }, 'LoopbackOnly |] -> Bool
  = fun cap =>
    cap
    |> match {
      'None => true,
      'FixedOutputOnly _ => false,
      'LoopbackOnly => false,
    }
in

let network_allows_fod_fn
  : [| 'None, 'FixedOutputOnly { allowed_hosts : Array String }, 'LoopbackOnly |] -> Bool
  = fun cap =>
    cap
    |> match {
      'None => true,
      'FixedOutputOnly _ => true,
      'LoopbackOnly => false,
    }
in

let sandbox_is_strict_fn
  : [| 'StrictHermetic, 'DevicePassthrough { devices : Array String } |] -> Bool
  = fun cap =>
    cap
    |> match {
      'StrictHermetic => true,
      'DevicePassthrough _ => false,
    }
in

let hardware_is_cpu_only_fn
  : [| 'CpuOnly, 'Gpu { vendor : [| 'Amd, 'Nvidia, 'AppleMetal |] }, 'Tpm2 |] -> Bool
  = fun cap =>
    cap
    |> match {
      'CpuOnly => true,
      'Gpu _ => false,
      'Tpm2 => false,
    }
in

let gpu_vendor_to_string_fn
  : [| 'Amd, 'Nvidia, 'AppleMetal |] -> String
  = std.string.from_enum
in

let mount_mode_to_string_fn
  : [| 'SocketEphemeral |] -> String
  = std.string.from_enum
in

let HermeticBuildProfile
  | doc m%"
    Fail-closed contract for non-FOD hermetic builds. Enforces `CapabilityProfile`
    and rejects non-`'None` network, device passthrough, non-CPU hardware, and
    vault secret mounts before any builder spawns.
  "%
  = std.contract.Sequence [
    CapabilityProfile,
    std.contract.from_validator (fun profile =>
      if !(network_is_none_fn profile.network) then
        'Error { message = "hermetic non-FOD build requires network = 'None" }
      else if !(sandbox_is_strict_fn profile.sandbox) then
        'Error { message = "hermetic build requires sandbox = 'StrictHermetic (device passthrough is forbidden)" }
      else if !(hardware_is_cpu_only_fn profile.hardware) then
        'Error { message = "hermetic build requires hardware = 'CpuOnly" }
      else if std.array.length profile.vault_secrets > 0 then
        'Error { message = "hermetic build forbids vault_secrets mounts" }
      else
        'Ok
    ),
  ]
in

let FodBuildProfile
  | doc m%"
    Fail-closed contract for fixed-output derivation (FOD) builds. Permits
    `'None` or `'FixedOutputOnly { allowed_hosts }` network while forbidding
    `'LoopbackOnly`, device passthrough, non-CPU hardware, and vault secrets.
  "%
  = std.contract.Sequence [
    CapabilityProfile,
    std.contract.from_validator (fun profile =>
      if !(network_allows_fod_fn profile.network) then
        'Error { message = "FOD build requires network = 'None or 'FixedOutputOnly { allowed_hosts }" }
      else if !(sandbox_is_strict_fn profile.sandbox) then
        'Error { message = "FOD build requires sandbox = 'StrictHermetic" }
      else if !(hardware_is_cpu_only_fn profile.hardware) then
        'Error { message = "FOD build requires hardware = 'CpuOnly" }
      else if std.array.length profile.vault_secrets > 0 then
        'Error { message = "FOD build forbids vault_secrets mounts" }
      else
        'Ok
    ),
  ]
in

let network_to_json_value = fun cap =>
  cap
  |> match {
    'None => "None",
    'FixedOutputOnly payload => { FixedOutputOnly = { allowed_hosts = payload.allowed_hosts } },
    'LoopbackOnly => "LoopbackOnly",
  }
in

let sandbox_to_json_value = fun cap =>
  cap
  |> match {
    'StrictHermetic => "StrictHermetic",
    'DevicePassthrough payload => { DevicePassthrough = { devices = payload.devices } },
  }
in

let hardware_to_json_value = fun cap =>
  cap
  |> match {
    'CpuOnly => "CpuOnly",
    'Gpu payload => { Gpu = { vendor = gpu_vendor_to_string_fn payload.vendor } },
    'Tpm2 => "Tpm2",
  }
in

let vault_secret_to_json_value = fun secret =>
  {
    secret_id = secret.secret_id,
    unit = secret.unit,
    mount_mode = mount_mode_to_string_fn secret.mount_mode,
  }
in

let AllowedHostContract = AllowedHost in
let AllowedHostsContract = AllowedHosts in
let DevicePathContract = DevicePath in
let DevicePathsContract = DevicePaths in
let SecretIdContract = SecretId in
let UnitNameContract = UnitName in
let GpuVendorContract = GpuVendor in
let VaultMountModeContract = VaultMountMode in
let NetworkCapContract = NetworkCap in
let SandboxCapContract = SandboxCap in
let HardwareCapContract = HardwareCap in
let VaultSecretCapContract = VaultSecretCap in
let VaultSecretsContract = VaultSecrets in
let CapabilityProfileContract = CapabilityProfile in
let HermeticBuildProfileContract = HermeticBuildProfile in
let FodBuildProfileContract = FodBuildProfile in

{
  # Atomic validators & enums
  AllowedHost = AllowedHostContract,
  AllowedHosts = AllowedHostsContract,
  DevicePath = DevicePathContract,
  DevicePaths = DevicePathsContract,
  SecretId = SecretIdContract,
  UnitName = UnitNameContract,
  GpuVendor = GpuVendorContract,
  VaultMountMode = VaultMountModeContract,

  # Capability ADTs & profile contracts
  NetworkCap = NetworkCapContract,
  SandboxCap = SandboxCapContract,
  HardwareCap = HardwareCapContract,
  VaultSecretCap = VaultSecretCapContract,
  VaultSecrets = VaultSecretsContract,
  CapabilityProfile = CapabilityProfileContract,
  HermeticBuildProfile = HermeticBuildProfileContract,
  FodBuildProfile = FodBuildProfileContract,

  # Default maximally hermetic profile
  default_profile
    | doc "Default strictly hermetic build capability profile (`'None`, `'StrictHermetic`, `'CpuOnly`, `[]`)."
    = ({} | CapabilityProfileContract),

  # Static-typed predicates & enum converters
  network_is_none = network_is_none_fn,
  network_allows_fod = network_allows_fod_fn,
  sandbox_is_strict = sandbox_is_strict_fn,
  hardware_is_cpu_only = hardware_is_cpu_only_fn,
  gpu_vendor_to_string = gpu_vendor_to_string_fn,
  mount_mode_to_string = mount_mode_to_string_fn,

  # Build-mode fail-closed validator
  validate_for_build
    | doc "Validate a `CapabilityProfile` for a build (`is_fod = false` enforces `HermeticBuildProfile`; `is_fod = true` enforces `FodBuildProfile`)."
    = fun is_fod profile =>
      if (is_fod | Bool) then
        profile | FodBuildProfileContract
      else
        profile | HermeticBuildProfileContract,

  # Externally-tagged JSON export adapter for `nickel export --format json`
  to_json_record
    | doc "Lower a validated `CapabilityProfile` into an externally-tagged JSON-serializable record matching `crunch_glue::CapabilityProfile`."
    = fun profile =>
      let checked = profile | CapabilityProfileContract in
      {
        network = network_to_json_value checked.network,
        sandbox = sandbox_to_json_value checked.sandbox,
        hardware = hardware_to_json_value checked.hardware,
        vault_secrets = std.array.map vault_secret_to_json_value checked.vault_secrets,
      },
}
