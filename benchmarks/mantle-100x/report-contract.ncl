# Fail-closed Nickel report contract for mantle.100x-benchmark-report.v1.
# Rejects missing metrics, negative timings, invalid digests, non-local warm builds,
# NAR SHA-256 drift, dishonest lab-probe claims, or any ratchet regression.
let Contract = import "contract.ncl" in
let Ratchet = Contract.Ratchet in
let Exact = fun expected => std.contract.from_predicate (fun value => value == expected) in
let Integer = fun low high => std.contract.from_predicate (fun x =>
  std.is_number x && x >= low && x <= high && std.number.floor x == x) in
let PositiveNumber = std.contract.from_predicate (fun x => std.is_number x && x > 0) in
let NonNegativeNumber = std.contract.from_predicate (fun x => std.is_number x && x >= 0) in
let UnitRatio = std.contract.from_predicate (fun x => std.is_number x && x >= 0 && x <= 1) in
let Hex64 = std.contract.from_predicate (fun x =>
  std.is_string x && std.string.is_match "^[0-9a-f]{64}$" x) in
let NonEmpty = std.contract.from_predicate (fun xs => std.array.length xs >= 1) in
let NonEmptyString = std.contract.from_predicate (fun s =>
  std.is_string s && std.string.length s >= 1) in

let FixtureBuildFields = {
  id | NonEmptyString,
  path | NonEmptyString,
  expected_outputs | Integer 1 64,
  eval_ms | PositiveNumber,
  cold_build_ms | PositiveNumber,
  warm_build_ms | PositiveNumber,
  warm_speedup_ratio | PositiveNumber,
  cold_built_total | Integer 1 64,
  cold_cached_total | Exact 0,
  cold_failed_total | Exact 0,
  warm_built_total | Exact 0,
  warm_cached_total | Integer 1 64,
  warm_failed_total | Exact 0,
  warm_local_hit | Exact true,
  warm_disposition | Exact "reused",
  warm_source_class | Exact "local",
  cold_nar_sha256 | Hex64,
  warm_nar_sha256 | Hex64,
  nar_sha256_identical | Exact true,
} in
let FixtureBuildInvariant = std.contract.from_predicate (fun f =>
  f.cold_built_total == f.expected_outputs
  && f.warm_cached_total == f.expected_outputs
  && f.cold_nar_sha256 == f.warm_nar_sha256) in
let FixtureBuildReport = std.contract.Sequence [FixtureBuildFields, FixtureBuildInvariant] in

let DoctorFields = {
  execution_class | Exact "live_host_probe",
  status | Exact "accepted",
  ok | Exact true,
  checks_passed | Integer 1 64,
  checks_total | Integer 1 64,
  elapsed_ms | PositiveNumber,
} in
let DoctorInvariant = std.contract.from_predicate (fun d => d.checks_passed == d.checks_total) in
let DoctorReport = std.contract.Sequence [DoctorFields, DoctorInvariant] in

let DifferentialFields = {
  execution_class | Contract.ExecutionClass,
  status | Contract.OutcomeStatus,
  fixtures_checked | Integer 1 64,
  steps_checked | Integer 1 10000,
  parity_passed | Integer 1 10000,
  parity_total | Integer 1 10000,
  parity_pass_rate | UnitRatio,
  corpus_digest_blake3 | Hex64,
  elapsed_ms | PositiveNumber,
} in
let DifferentialInvariant = std.contract.from_predicate (fun d =>
  (d.execution_class == "bounded_contract_harness" || d.execution_class == "live_host_probe")
  && d.status == "accepted"
  && d.parity_passed <= d.parity_total
  && d.parity_passed == d.parity_total) in
let DifferentialReport = std.contract.Sequence [DifferentialFields, DifferentialInvariant] in

let CasHttpFields = {
  url | NonEmptyString,
  execution_class | Contract.ExecutionClass,
  status | Contract.OutcomeStatus,
  reachable | Bool,
  http_status | Integer 0 599,
  service | String,
  latency_ms | NonNegativeNumber,
  non_claim | NonEmptyString,
} in
let CasHttpInvariant = std.contract.from_predicate (fun c =>
  if c.execution_class == "live_host_probe" then
    c.status == "accepted"
    && c.reachable == true
    && c.http_status == 200
    && c.service == "mantle-cas-http"
    && c.latency_ms > 0
  else
    c.execution_class == "unavailable_lab_tool"
    && c.status == "unavailable_lab_tool"
    && c.reachable == false) in
let CasHttpReport = std.contract.Sequence [CasHttpFields, CasHttpInvariant] in

let VeinFields = {
  execution_class | Contract.ExecutionClass,
  status | Contract.OutcomeStatus,
  files_indexed | Integer 0 1000000,
  units_indexed | Integer 0 10000000,
  seam_matches | Integer 0 100000,
  elapsed_ms | NonNegativeNumber,
} in
let VeinInvariant = std.contract.from_predicate (fun v =>
  if v.execution_class == "live_host_probe" then
    v.status == "accepted"
    && v.files_indexed >= 1
    && v.units_indexed >= 1
    && v.elapsed_ms > 0
  else
    v.execution_class == "unavailable_lab_tool"
    && v.status == "unavailable_lab_tool"
    && v.files_indexed == 0
    && v.units_indexed == 0) in
let VeinReport = std.contract.Sequence [VeinFields, VeinInvariant] in

let CompilerLabFields = {
  binary | NonEmptyString,
  execution_class | Contract.ExecutionClass,
  status | Contract.OutcomeStatus,
  available | Bool,
  reason | NonEmptyString,
  elapsed_ms | NonNegativeNumber,
} in
let CompilerLabInvariant = std.contract.from_predicate (fun c =>
  if c.available then
    c.execution_class == "live_host_probe" && c.status == "accepted"
  else
    c.execution_class == "unavailable_lab_tool" && c.status == "unavailable_lab_tool") in
let CompilerLabReport = std.contract.Sequence [CompilerLabFields, CompilerLabInvariant] in

let ReportShape = {
  schema | Exact "mantle.100x-benchmark-report.v1",
  cohort_schema | Exact "mantle.100x-benchmark.v1",
  seed | Integer 1 4294967295,
  execution_class | Exact "live_host_probe",
  trusted_tools | {
    algorithm | Exact "blake3",
    trusted_tools_digest | Hex64,
    contract_ncl_blake3 | Hex64,
    cohort_ncl_blake3 | Hex64,
    report_contract_ncl_blake3 | Hex64,
    run_nu_blake3 | Hex64,
  },
  report_digest | Hex64,
  doctor | DoctorReport,
  builds | {
    execution_class | Exact "live_host_probe",
    fixtures | Array FixtureBuildReport | NonEmpty,
    max_eval_ms | PositiveNumber,
    total_cold_build_ms | PositiveNumber,
    total_warm_build_ms | PositiveNumber,
    warm_speedup_ratio | PositiveNumber,
    all_local_hits | Exact true,
    all_nar_sha256_identical | Exact true,
  },
  differential | DifferentialReport,
  cas_http | CasHttpReport,
  vein | VeinReport,
  compiler_lab | CompilerLabReport,
  verdict | Exact "PASS",
} in

let RatchetGates = std.contract.from_predicate (fun r =>
  r.builds.max_eval_ms <= Ratchet.eval_max_ms
  && r.builds.total_cold_build_ms <= Ratchet.cold_build_max_ms
  && r.builds.total_warm_build_ms <= Ratchet.warm_build_max_ms
  && r.builds.warm_speedup_ratio >= Ratchet.min_warm_speedup_ratio
  && r.differential.parity_pass_rate >= Ratchet.min_differential_parity_pass_rate
  && (r.vein.execution_class != "live_host_probe" || r.vein.seam_matches <= Ratchet.max_vein_seam_matches)) in

{
  Report = std.contract.Sequence [ReportShape, RatchetGates],
}
