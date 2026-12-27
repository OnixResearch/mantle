# Typed Lattice 10-node fail-closed DAG for Mantle vs. Nixpkgs & Top-100 Nix GitHub Repos.
#
# Timed arms run SERIALLY (0 -> 1 -> 2 -> 3 -> 4) so Nix and Mantle benchmarks never compete for
# CPU/IO. Each arm reads the previous node's JSON on stdin and fails closed unless its corpus,
# pins and Mantle-binary BLAKE3 binding matches its own recomputation.
#
# Every command is the `mantle-corpus-eval` runner, which refuses to run unless it executes from a
# content-addressed Mantle-store entry (`<store>/<blake3[..32]>-mantle-corpus-eval/bin/...`) and
# only drives a Mantle binary that is likewise verified. Mantle invocations run behind a counting
# Nix shim on PATH plus a /proc descendant watch, so `mantle_nix_invocations` is measured.
#
#   Node 0: Preflight & Pinned Corpus BLAKE3 Binding (manifests, pins, runner source)
#   Serial Arms:
#     Node 1 (Arm 0 — Tier 0+1): Top-100 Repos Real DevShell Migration & Activation Duel
#     Node 2 (Arm 1 — Tier 2):   Nixpkgs Strict Search & Catalog Eval Duel (cold + warm)
#     Node 3 (Arm 2 — Tier 3):   Package Fetch/Run Parity, Relocation, ABI & Composefs
#     Node 4 (Arm 3 — Tier 4):   Iroh QUIC Per-Tier Transfer & Payload Measurements
#   Node 5: Merge(collect) all 4 corpus trial arms
#   Node 6: Monotonic Corpus Ratchet & Failure Taxonomy Verdict (emits CORPUS_ROUTE=PASS|REGRESS)
#   Node 7: Condition router (pass -> Node 8, regress -> Node 9)
#     Node 8 (pass):    Seal Corpus Scoreboard & Emit CORPUS_VERDICT=PASS
#     Node 9 (regress): Emit Typed Compatibility Gap Backlog & Fail Closed CORPUS_VERDICT=FAIL
#
# Validate with:
#   nickel typecheck workflows/mantle-corpus-eval.ncl
#   lattice check workflows/mantle-corpus-eval.ncl
#   lattice lint --strict workflows/mantle-corpus-eval.ncl
#   lattice simulate workflows/mantle-corpus-eval.ncl
#   lattice authority audit workflows/mantle-corpus-eval.ncl
#
# Run with:
#   lattice run --allow-local-effects mantle-corpus-eval
let Port = { id | Number, label | String, type_tag | String } in
let Node = { id | Number, label | String, x | Number, y | Number, input_ports | Array Port, output_ports | Array Port } in
let Edge = { source | Number, target | Number } in
let EnvVar = { key | String, value | String } in
let SecretEnvVar = { name | String, provider | String, key | String, field | Array String, value | optional | Dyn } in
let ConditionBranch = { label | String, predicate | String } in
let SubworkflowInputMapping = { parent_input | String, child_input | String } in
let SubworkflowOutputMapping = { child_output | String, parent_output | String } in
let ApprovalAuthority = { profile | String, local_actors | Array String, accepted_abilities | Array String, prohibit_self_approval | Bool, delegated_policy_reference | Dyn } in
let ApprovalExpiry = { decision_ttl_millis | Number, resume_ttl_millis | Number, approval_must_be_fresh_at_resume | Bool, clock_source | String } in
let ApprovalReason = { required | Bool, identity_bound | Bool, max_bytes | Number } in
let ApprovalResumeValue = { name | String, type_tag | String } in
let ApprovalResume = { values | Array ApprovalResumeValue, credential_bindings | Array String } in
let ApprovalTerminal = { on_rejection | String, on_expiry | String } in
let ApprovalNodeConfig = { gate_id | String, safe_summary | String, selected_input_ports | Array String, required_artifacts | Array String, authority | ApprovalAuthority, expiry | ApprovalExpiry, reason | ApprovalReason, resume | ApprovalResume, terminal | ApprovalTerminal, required_non_claims | Array String } in
let NodeConfig = { node_id | Number, kind | String, runtime_kind | String, runtime_key | String, effect_policy | String, cache_policy | String, retry_policy | String, artifact_policy | String, command | String, cwd | Array String, env | Array EnvVar, secret_env | Array SecretEnvVar, http_method | String, url | String, headers | Array EnvVar, body | Array String, file_operation | String, file_path | String, file_content | Array String, overwrite | Bool, allowed_roots | Array String, image_path | String, image_allowed_roots | Array String, image_max_bytes | Number, agent_target | String, agent_prompt | String, agent_prompt_file | Array String, agent_output_mode | String, agent_model_hint | Array String, agent_tool_policy | String, agent_context_refs | Array String, agent_cwd | Array String, agent_session | Array String, condition_branches | Array ConditionBranch | default = [], merge_policy | String | default = "", merge_required_inputs | Array String | default = [], subworkflow_name | String | default = "", subworkflow_input_mappings | Array SubworkflowInputMapping | default = [], subworkflow_output_mappings | Array SubworkflowOutputMapping | default = [], approval | Array ApprovalNodeConfig | default = [], timeout_secs | Number, pipe_stdin | Bool } in
let TriggerInputBinding = { input_label | String, source_kind | String, source_name | String, type_tag | String, required | Bool } in
let Trigger = { id | String, workflow_name | String, enabled | Bool, kind | String, webhook_method | String, webhook_path | String, webhook_content_types | Array String, auth_kind | String, auth_provider | String, auth_key | String, auth_field | Array String, auth_header | String, schedule_interval_secs | Number, schedule_next_run_epoch_ms | Number, schedule_missed_run_policy | String, input_bindings | Array TriggerInputBinding, overlap_policy | String, idempotency_policy | String, idempotency_json_pointer | String } in
let Meta = { name | String, description | String, created | String, modified | String } in
let Workflow = { meta | Meta, nodes | Array Node, edges | Array Edge, configs | Array NodeConfig, triggers | Array Trigger } in
let make_shell = fun id cmd timeout pipe => {
  node_id = id, kind = "shell", runtime_kind = "shell", runtime_key = "default",
  effect_policy = "", cache_policy = "", retry_policy = "", artifact_policy = "",
  command = cmd, cwd = [], env = [], secret_env = [],
  http_method = "", url = "", headers = [], body = [],
  file_operation = "", file_path = "", file_content = [], overwrite = false, allowed_roots = [],
  image_path = "", image_allowed_roots = [], image_max_bytes = 0,
  agent_target = "", agent_prompt = "", agent_prompt_file = [], agent_output_mode = "",
  agent_model_hint = [], agent_tool_policy = "", agent_context_refs = [], agent_cwd = [], agent_session = [],
  condition_branches = [], merge_policy = "", merge_required_inputs = [],
  subworkflow_name = "", subworkflow_input_mappings = [], subworkflow_output_mappings = [], approval = [],
  timeout_secs = timeout, pipe_stdin = pipe,
} in
let make_merge = fun id req_inputs => {
  node_id = id, kind = "merge", runtime_kind = "merge", runtime_key = "default",
  effect_policy = "", cache_policy = "", retry_policy = "", artifact_policy = "",
  command = "", cwd = [], env = [], secret_env = [],
  http_method = "", url = "", headers = [], body = [],
  file_operation = "", file_path = "", file_content = [], overwrite = false, allowed_roots = [],
  image_path = "", image_allowed_roots = [], image_max_bytes = 0,
  agent_target = "", agent_prompt = "", agent_prompt_file = [], agent_output_mode = "",
  agent_model_hint = [], agent_tool_policy = "", agent_context_refs = [], agent_cwd = [], agent_session = [],
  condition_branches = [], merge_policy = "collect", merge_required_inputs = req_inputs,
  subworkflow_name = "", subworkflow_input_mappings = [], subworkflow_output_mappings = [], approval = [],
  timeout_secs = 0, pipe_stdin = false,
} in
let make_condition = fun id branches => {
  node_id = id, kind = "condition", runtime_kind = "condition", runtime_key = "default",
  effect_policy = "", cache_policy = "", retry_policy = "", artifact_policy = "",
  command = "", cwd = [], env = [], secret_env = [],
  http_method = "", url = "", headers = [], body = [],
  file_operation = "", file_path = "", file_content = [], overwrite = false, allowed_roots = [],
  image_path = "", image_allowed_roots = [], image_max_bytes = 0,
  agent_target = "", agent_prompt = "", agent_prompt_file = [], agent_output_mode = "",
  agent_model_hint = [], agent_tool_policy = "", agent_context_refs = [], agent_cwd = [], agent_session = [],
  condition_branches = branches,
  merge_policy = "", merge_required_inputs = [],
  subworkflow_name = "", subworkflow_input_mappings = [], subworkflow_output_mappings = [], approval = [],
  timeout_secs = 0, pipe_stdin = false,
} in
let preflight_cmd = "mantle-corpus-eval preflight" in
let arm_top100_cmd = "mantle-corpus-eval arm-top100" in
let arm_nixpkgs_cmd = "mantle-corpus-eval arm-nixpkgs" in
let arm_build_cmd = "mantle-corpus-eval arm-build" in
let arm_iroh_cmd = "mantle-corpus-eval arm-iroh" in
let verdict_cmd = "mantle-corpus-eval verdict" in
let publish_cmd = "mantle-corpus-eval publish" in
let triage_cmd = "mantle-corpus-eval triage" in
(
  {
    meta = {
      name = "mantle-corpus-eval",
      description = "Typed Lattice 10-node fail-closed evaluation DAG with serially chained timed arms, trialing Mantle against NixOS/nixpkgs slices and the Top-100 popular Nix GitHub repositories (Tiers 0-4, zero Python/POSIX/Nushell, BLAKE3-bound corpus and binaries, measured Nix invocations, like-for-like gated ratios).",
      created = "2026-12-26T21:20:00+00:00",
      modified = "2026-12-27T05:00:00+00:00",
    },
    nodes = [
      { id = 0, label = "Preflight & Pinned Corpus BLAKE3 Binding", x = 0, y = 0, input_ports = [{ id = 0, label = "stdin", type_tag = "string" }], output_ports = [{ id = 1, label = "stdout", type_tag = "string" }, { id = 2, label = "stderr", type_tag = "string" }, { id = 3, label = "exit", type_tag = "exitcode" }] },
      { id = 1, label = "Arm 0 (Tier 0+1): Top-100 Repos Real DevShell Migration & Activation Duel", x = 400, y = 0, input_ports = [{ id = 4, label = "stdin", type_tag = "string" }], output_ports = [{ id = 5, label = "stdout", type_tag = "string" }, { id = 6, label = "stderr", type_tag = "string" }, { id = 7, label = "exit", type_tag = "exitcode" }] },
      { id = 2, label = "Arm 1 (Tier 2): Nixpkgs Strict Search & Catalog Eval Duel", x = 800, y = 0, input_ports = [{ id = 8, label = "stdin", type_tag = "string" }], output_ports = [{ id = 9, label = "stdout", type_tag = "string" }, { id = 10, label = "stderr", type_tag = "string" }, { id = 11, label = "exit", type_tag = "exitcode" }] },
      { id = 3, label = "Arm 2 (Tier 3): Package Fetch/Run Parity, Relocation, ABI & Composefs", x = 1200, y = 0, input_ports = [{ id = 12, label = "stdin", type_tag = "string" }], output_ports = [{ id = 13, label = "stdout", type_tag = "string" }, { id = 14, label = "stderr", type_tag = "string" }, { id = 15, label = "exit", type_tag = "exitcode" }] },
      { id = 4, label = "Arm 3 (Tier 4): Iroh QUIC Per-Tier Transfer & Payload Measurements", x = 1600, y = 0, input_ports = [{ id = 16, label = "stdin", type_tag = "string" }], output_ports = [{ id = 17, label = "stdout", type_tag = "string" }, { id = 18, label = "stderr", type_tag = "string" }, { id = 19, label = "exit", type_tag = "exitcode" }] },
      { id = 5, label = "Collect Serial Corpus Trial Arms", x = 2000, y = 0, input_ports = [{ id = 20, label = "arm_top100", type_tag = "any" }, { id = 21, label = "arm_nixpkgs", type_tag = "any" }, { id = 22, label = "arm_build", type_tag = "any" }, { id = 23, label = "arm_iroh", type_tag = "any" }], output_ports = [{ id = 24, label = "merged", type_tag = "any" }] },
      { id = 6, label = "Monotonic Corpus Ratchet & Failure Taxonomy Verdict", x = 2380, y = 0, input_ports = [{ id = 25, label = "stdin", type_tag = "string" }], output_ports = [{ id = 26, label = "stdout", type_tag = "string" }, { id = 27, label = "stderr", type_tag = "string" }, { id = 28, label = "exit", type_tag = "exitcode" }] },
      { id = 7, label = "Route Corpus Verdict (PASS vs REGRESS)", x = 2740, y = 0, input_ports = [{ id = 29, label = "input", type_tag = "string" }], output_ports = [{ id = 30, label = "pass", type_tag = "string" }, { id = 31, label = "regress", type_tag = "string" }] },
      { id = 8, label = "Seal Corpus Scoreboard (CORPUS_VERDICT=PASS)", x = 3100, y = -110, input_ports = [{ id = 32, label = "stdin", type_tag = "string" }], output_ports = [{ id = 33, label = "stdout", type_tag = "string" }, { id = 34, label = "stderr", type_tag = "string" }, { id = 35, label = "exit", type_tag = "exitcode" }] },
      { id = 9, label = "Emit Compatibility Gap Backlog & Fail Closed (CORPUS_VERDICT=FAIL)", x = 3100, y = 110, input_ports = [{ id = 36, label = "stdin", type_tag = "string" }], output_ports = [{ id = 37, label = "stdout", type_tag = "string" }, { id = 38, label = "stderr", type_tag = "string" }, { id = 39, label = "exit", type_tag = "exitcode" }] },
    ],
    edges = [
      { source = 1, target = 4 },
      { source = 5, target = 8 },
      { source = 9, target = 12 },
      { source = 13, target = 16 },
      { source = 5, target = 20 },
      { source = 9, target = 21 },
      { source = 13, target = 22 },
      { source = 17, target = 23 },
      { source = 24, target = 25 },
      { source = 26, target = 29 },
      { source = 30, target = 32 },
      { source = 31, target = 36 },
    ],
    configs = [
      make_shell 0 preflight_cmd 120 true,
      make_shell 1 arm_top100_cmd 2400 true,
      make_shell 2 arm_nixpkgs_cmd 1200 true,
      make_shell 3 arm_build_cmd 1800 true,
      make_shell 4 arm_iroh_cmd 900 true,
      make_merge 5 ["arm_top100", "arm_nixpkgs", "arm_build", "arm_iroh"],
      make_shell 6 verdict_cmd 120 true,
      make_condition 7 [
        { label = "pass", predicate = "contains:CORPUS_ROUTE=PASS" },
        { label = "regress", predicate = "contains:CORPUS_ROUTE=REGRESS" },
      ],
      make_shell 8 publish_cmd 60 true,
      make_shell 9 triage_cmd 60 true,
    ],
    triggers = [],
  }
) | Workflow
