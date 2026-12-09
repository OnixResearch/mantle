# Typed Nickel contract for deterministic Mantle 100x benchmarks.
# Enforces fail-closed ratchet ceilings/floors and honest execution-class reporting
# (adapted from OnixResearch/inference-lab provenance discipline).
let Exact = fun expected => std.contract.from_predicate (fun value => value == expected) in
let Integer = fun low high => std.contract.from_predicate (fun x =>
  std.is_number x && x >= low && x <= high && std.number.floor x == x) in
let PositiveNumber = std.contract.from_predicate (fun x => std.is_number x && x > 0) in
let AtLeast = fun floor => std.contract.from_predicate (fun x => std.is_number x && x >= floor) in
let AtMost = fun ceiling => std.contract.from_predicate (fun x => std.is_number x && x > 0 && x <= ceiling) in
let NonNegativeAtMost = fun ceiling => std.contract.from_predicate (fun x =>
  std.is_number x && x >= 0 && x <= ceiling && std.number.floor x == x) in
let NonEmpty = std.contract.from_predicate (fun xs => std.array.length xs >= 1) in
let NonEmptyString = std.contract.from_predicate (fun s =>
  std.is_string s && std.string.length s >= 1) in
let execution_class_contract = std.contract.from_predicate (fun x =>
  x == "bounded_contract_harness"
  || x == "live_host_probe"
  || x == "unavailable_lab_tool"
  || x == "blocked_on_artifacts") in
let outcome_status_contract = std.contract.from_predicate (fun x =>
  x == "accepted"
  || x == "invalid"
  || x == "unsupported"
  || x == "unavailable_lab_tool"
  || x == "blocked_on_artifacts"
  || x == "internal_failure") in

# Ratchet bounds calibrated from live host baseline measurements on checked-in Mantle fixtures.
# Latency and seam ceilings only ever move DOWN; speedup and parity floors only ever move UP.
let ratchet = {
  eval_max_ms = 500,
  cold_build_max_ms = 2500,
  warm_build_max_ms = 1200,
  min_warm_speedup_ratio = 1.25,
  min_differential_parity_pass_rate = 1.0,
  max_vein_seam_matches = 45,
} in

{
  ExecutionClass = execution_class_contract,
  OutcomeStatus = outcome_status_contract,
  Ratchet = ratchet,
  Cohort = {
    schema | Exact "mantle.100x-benchmark.v1",
    seed | Integer 1 4294967295,
    fixtures | Array {
      id | NonEmptyString,
      path | NonEmptyString,
      expected_outputs | Integer 1 64,
    } | NonEmpty,
    differential_corpus | {
      crate_name | Exact "mantle-rust-differential",
      fixtures | Array NonEmptyString | NonEmpty,
      min_steps_per_fixture | Integer 1 128,
    },
    lab_probes | {
      cas_http_health_url | NonEmptyString,
      cas_http_expected_service | Exact "mantle-cas-http",
      vein_enabled | Bool,
      compiler_lab_binary | NonEmptyString,
    },
    thresholds | {
      eval_max_ms | AtMost ratchet.eval_max_ms,
      cold_build_max_ms | AtMost ratchet.cold_build_max_ms,
      warm_build_max_ms | AtMost ratchet.warm_build_max_ms,
      min_warm_speedup_ratio | AtLeast ratchet.min_warm_speedup_ratio,
      min_differential_parity_pass_rate | AtLeast ratchet.min_differential_parity_pass_rate,
      max_vein_seam_matches | NonNegativeAtMost ratchet.max_vein_seam_matches,
    },
  },
}
