# crunch stdlib: contracts and validators.
#
# Validators for store paths, derivation names, symbolic strings, and typed
# build inputs. Enum types for categorical fields.

let store_path_regex = "^(/[A-Za-z0-9._+-]+)+/[a-z0-9]{32}-.+$" in

let is_valid_store_path = fun value =>
  std.is_string value && std.string.is_match store_path_regex value
in

let is_valid_plan_output_record = fun value =>
  std.is_record value
  && std.array.length (std.record.fields value) == 5
  && std.record.has_field "name" value
  && std.record.has_field "producer" value
  && std.record.has_field "plan_output" value
  && std.record.has_field "root" value
  && std.record.has_field "unit_output" value
  && std.is_string value.name
  && std.string.length value.name <= 64
  && std.string.is_match "^[a-z][a-z0-9_.-]*$" value.name
  && std.is_string value.root
  && std.string.length value.root <= 128
  && std.string.is_match "^[a-z][a-z0-9_.-]*$" value.root
  && std.is_string value.plan_output
  && std.string.length value.plan_output <= 64
  && std.string.is_match "^[a-z][a-z0-9_+-]*$" value.plan_output
  && std.is_string value.unit_output
  && std.string.length value.unit_output <= 64
  && std.string.is_match "^[a-z][a-z0-9_+-]*$" value.unit_output
  && std.is_record value.producer
  && std.record.has_field "name" value.producer
  && std.record.has_field "builder" value.producer
  && std.record.has_field "outputs" value.producer
  && std.record.has_field "dynamic_plan_outputs" value.producer
  && std.is_array value.producer.outputs
  && std.is_array value.producer.dynamic_plan_outputs
  && std.array.elem value.plan_output value.producer.outputs
  && std.array.elem value.plan_output value.producer.dynamic_plan_outputs
in

let is_valid_derivation_file_record = fun value =>
  std.is_record value
  && std.record.has_field "derivation_file" value
  && std.is_string value.derivation_file
  && (!std.record.has_field "output" value || std.is_string value.output)
  && std.array.all
    (fun field => field == "derivation_file" || field == "output")
    (std.record.fields value)
in

let is_valid_output_selection_record = fun value =>
  std.is_record value
  && std.record.has_field "drv" value
  && std.record.has_field "output" value
  && std.is_record value.drv
  && std.is_string value.output
in

let is_valid_derivation_record = fun value =>
  std.is_record value
  && std.record.has_field "name" value
  && std.record.has_field "builder" value
in

{
  StorePath
    | doc "Validates an absolute store path string: <store-prefix>/<32 chars>-<name>"
    = std.contract.from_validator (fun value =>
      if is_valid_store_path value
      then 'Ok
      else 'Error { message = "expected an absolute <store-prefix>/<hash>-<name> path, got: %{std.serialize 'Json value}" }
    ),

  Name
    | doc "Validates a derivation name (alphanumeric, plus . _ ? = -)"
    = std.contract.from_validator (fun value =>
      if std.is_string value
        && std.string.length value > 0
        && std.string.is_match "^[a-zA-Z0-9+._?=-][a-zA-Z0-9+._?=-]*$" value
      then 'Ok
      else 'Error { message = "invalid derivation name: %{std.serialize 'Json value}" }
    ),

  System
    | doc "Target platform enum."
    = [|
      'i386-linux,
      'x86_64-linux,
      'aarch64-linux,
      'x86_64-darwin,
      'aarch64-darwin,
    |],

  HashAlgo
    | doc "Hash algorithm for fixed-output derivations."
    = [| 'md5, 'sha1, 'sha256, 'sha512, 'blake3 |],

  HashMode
    | doc "Hashing mode: flat (single file) or recursive (NAR serialization)."
    = [| 'flat, 'recursive |],

  Sandbox
    | doc "Sandbox backend for build execution."
    = [| 'native, 'oci, 'wasm |],

  SymbolicOrString
    | doc m%%"
      Accepts either a plain `String` or a Nickel 1.18 symbolic string
      (`tag-s%"..."%`), which evaluates to `{ tag = 'SymbolicString, prefix, fragments }`.
    "%%
    = std.contract.from_validator (fun value =>
      if std.is_string value then
        'Ok
      else if std.is_record value
        && std.array.length (std.record.fields value) == 3
        && std.record.has_field "tag" value
        && std.record.has_field "prefix" value
        && std.record.has_field "fragments" value
        && value.tag == 'SymbolicString
        && (std.is_enum value.prefix || std.is_string value.prefix)
        && std.is_array value.fragments
      then
        'Ok
      else
        'Error { message = "expected a String or a Nickel SymbolicString ({ tag = 'SymbolicString, prefix, fragments })" }
    ),

  Shape
    | doc m%"
      Legacy shape-check combinator retained for stdlib modules that have not
      yet been migrated to native Nickel 1.18 closed record contracts.
    "%
    = fun default_names required_type =>
      std.contract.from_validator (fun value =>
        if !std.is_record value then
          'Error { message = "expected a record, got: %{std.serialize 'Json value}" }
        else
          let stripped = std.array.fold_left (fun rest name =>
            if std.record.has_field name rest then std.record.remove name rest else rest
          ) value default_names in
          let plain = std.record.map (fun _ field => field) stripped in
          let checked = plain | required_type in
          if checked == plain
          then 'Ok
          else 'Error { message = "record does not match its declared shape" }
      ),

  Input
    | doc m%"
      A build input. Supports both Nickel 1.18 typed enum-variant ADTs:
      - `'StorePath StorePath`
      - `'Drv { ... }` (derivation record)
      - `'DrvFile { derivation_file, output? }`
      - `'Output { drv, output }`
      - `'PlanOutput { name, producer, plan_output, root, unit_output }`
      and legacy untagged forms: a StorePath string, a Derivation record,
      `{ derivation_file }`, `{ drv, output }`, or
      `{ name, producer, plan_output, root, unit_output }`.
      Use `{{mantle-plan-output:<name>}}` or a symbolic string in consumer
      builder/args/env values; the producer must declare plan_output in
      dynamic_plan_outputs.
    "%
    = std.contract.from_validator (fun value =>
      if std.is_enum value then
        value |> match {
          'StorePath path =>
            if is_valid_store_path path then
              'Ok
            else
              'Error { message = "'StorePath input must be a valid absolute store path" },
          'Drv drv =>
            if is_valid_derivation_record drv then
              'Ok
            else
              'Error { message = "'Drv input must be a derivation record with 'name' and 'builder'" },
          'DrvFile ref =>
            if is_valid_derivation_file_record ref then
              'Ok
            else
              'Error { message = "'DrvFile input must contain string 'derivation_file' and optional string 'output'" },
          'Output sel =>
            if is_valid_output_selection_record sel then
              'Ok
            else
              'Error { message = "'Output input requires record 'drv' and string 'output'" },
          'PlanOutput ref =>
            if is_valid_plan_output_record ref then
              'Ok
            else
              'Error { message = "'PlanOutput input requires exactly name, producer, plan_output, root, unit_output; valid names and a declared producer dynamic-plan output" },
          _ =>
            'Error { message = "input enum variant must be 'StorePath, 'Drv, 'DrvFile, 'Output, or 'PlanOutput" },
        }
      else if std.is_string value then
        if is_valid_store_path value
        then 'Ok
        else 'Error { message = "input string must be a valid absolute store path, got: %{value}" }
      else if std.is_record value then
        if std.record.has_field "producer" value
          || std.record.has_field "plan_output" value
          || std.record.has_field "root" value
          || std.record.has_field "unit_output" value then
          if is_valid_plan_output_record value
          then 'Ok
          else 'Error { message = "plan-output input requires exactly name, producer, plan_output, root, unit_output; valid names and a declared producer dynamic-plan output" }
        else if std.record.has_field "derivation_file" value then
          if is_valid_derivation_file_record value then
            'Ok
          else
            'Error { message = "derivation-file input must contain a string 'derivation_file' and optional string 'output'" }
        else if std.record.has_field "drv" value && std.record.has_field "output" value then
          # Output selection: { drv = <Derivation>, output = "dev" }
          if is_valid_output_selection_record value then
            'Ok
          else
            'Error { message = "output selection: 'drv' must be a record, 'output' must be a string" }
        else
          'Ok  # Bare derivation record
      else
        'Error { message = "input must be a typed Input variant, Derivation record, derivation-file record, output selection, plan-output reference, or StorePath string" }
    ),
}
