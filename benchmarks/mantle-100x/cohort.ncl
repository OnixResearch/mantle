# Canonical deterministic benchmark cohort for Mantle 100x verification & hillclimbing.
# Pinned to checked-in offline Mantle fixtures and the mantle-rust-differential corpus.
# Thresholds are bound directly to contract.ncl Ratchet bounds so regressions fail closed.
let Contract = import "contract.ncl" in
{
  schema = "mantle.100x-benchmark.v1",
  seed = 1001001,
  fixtures = [
    {
      id = "hello",
      path = "examples/hello.ncl",
      expected_outputs = 1,
    },
    {
      id = "multi-step",
      path = "examples/multi-step.ncl",
      expected_outputs = 1,
    },
    {
      id = "multiple-roots",
      path = "examples/multiple-roots.ncl",
      expected_outputs = 2,
    },
  ],
  differential_corpus = {
    crate_name = "mantle-rust-differential",
    fixtures = [
      "chain",
      "wide",
      "proc-macro",
      "generated",
    ],
    min_steps_per_fixture = 23,
  },
  lab_probes = {
    cas_http_health_url = "http://100.110.43.11:7780/v1/cas/health",
    cas_http_expected_service = "mantle-cas-http",
    vein_enabled = true,
    compiler_lab_binary = "compiler-lab",
  },
  thresholds = {
    eval_max_ms = Contract.Ratchet.eval_max_ms,
    cold_build_max_ms = Contract.Ratchet.cold_build_max_ms,
    warm_build_max_ms = Contract.Ratchet.warm_build_max_ms,
    min_warm_speedup_ratio = Contract.Ratchet.min_warm_speedup_ratio,
    min_differential_parity_pass_rate = Contract.Ratchet.min_differential_parity_pass_rate,
    max_vein_seam_matches = Contract.Ratchet.max_vein_seam_matches,
  },
} | Contract.Cohort
