# Typed Lattice 11-node outer autonomous factory-loop DAG for OnixResearch/mantle:
#   Node 0 : Kiln Actionable Work Intake (`GET /v1/work?repo=OnixResearch/mantle&actionable_only=true&compact=true`)
#            & Cairn Classification (architectural breakthroughs -> ARENA, perf/local -> HILLCLIMB, none -> IDLE)
#   Node 1 : Condition (`FACTORY_ROUTE=ARENA` vs `HILLCLIMB` vs `IDLE`)
#   Node 2 : Subworkflow (`mantle-arena`) for architectural Cairn breakthroughs
#   Node 3 : Subworkflow (`mantle-hillclimb`) for single-hypothesis Pareto hillclimb
#   Node 4 : Idle Queue Receipt (`FACTORY_EXEC_OUTCOME=IDLE`)
#   Node 5 : Merge(first) across active route outcome (`arena_out`, `hillclimb_out`, `idle_out`)
#   Node 6 : Evaluate Execution Outcome & Bind Verified Candidate Receipt (`FACTORY_OUTCOME=VERIFIED|FAILED|IDLE`)
#   Node 7 : Condition (`FACTORY_OUTCOME=VERIFIED` vs `FAILED` vs `IDLE`)
#   Node 8 : Enqueue Verified Winner into Kiln Merge Train (`/v1/merge-train/enqueue`)
#   Node 9 : Emit `kiln.failure-trace.v1` & Mneme Negative-Memory Hook (fail-closed exit 1)
#   Node 10: Emit Clean Factory Idle Verdict (`FACTORY_VERDICT=IDLE`)
#
# Validate with:
#   nickel typecheck workflows/mantle-factory-loop.ncl
#   lattice import workflows/mantle-factory-loop.ncl
#   lattice authority inspect mantle-factory-loop
#
# Run with:
#   lattice run --allow-local-effects mantle-factory-loop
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
let make_subworkflow = fun id name => {
  node_id = id, kind = "subworkflow", runtime_kind = "subworkflow", runtime_key = "default",
  effect_policy = "", cache_policy = "", retry_policy = "", artifact_policy = "",
  command = "", cwd = [], env = [], secret_env = [],
  http_method = "", url = "", headers = [], body = [],
  file_operation = "", file_path = "", file_content = [], overwrite = false, allowed_roots = [],
  image_path = "", image_allowed_roots = [], image_max_bytes = 0,
  agent_target = "", agent_prompt = "", agent_prompt_file = [], agent_output_mode = "",
  agent_model_hint = [], agent_tool_policy = "", agent_context_refs = [], agent_cwd = [], agent_session = [],
  condition_branches = [], merge_policy = "", merge_required_inputs = [],
  subworkflow_name = name,
  subworkflow_input_mappings = [{ parent_input = "input", child_input = "stdin" }],
  subworkflow_output_mappings = [{ child_output = "stdout", parent_output = "result" }],
  approval = [],
  timeout_secs = 0, pipe_stdin = false,
} in
let make_merge_first = fun id => {
  node_id = id, kind = "merge", runtime_kind = "merge", runtime_key = "default",
  effect_policy = "", cache_policy = "", retry_policy = "", artifact_policy = "",
  command = "", cwd = [], env = [], secret_env = [],
  http_method = "", url = "", headers = [], body = [],
  file_operation = "", file_path = "", file_content = [], overwrite = false, allowed_roots = [],
  image_path = "", image_allowed_roots = [], image_max_bytes = 0,
  agent_target = "", agent_prompt = "", agent_prompt_file = [], agent_output_mode = "",
  agent_model_hint = [], agent_tool_policy = "", agent_context_refs = [], agent_cwd = [], agent_session = [],
  condition_branches = [], merge_policy = "first", merge_required_inputs = [],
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
let intake_cmd = "nu --stdin \"workflows/scripts/factory-intake.nu\"" in
let idle_branch_cmd = "nu --stdin \"workflows/scripts/factory-idle.nu\"" in
let eval_cmd = "nu --stdin \"workflows/scripts/factory-eval.nu\"" in
let merge_train_cmd = "nu --stdin \"workflows/scripts/factory-merge-train.nu\"" in
let failure_trace_cmd = "nu --stdin \"workflows/scripts/factory-failure-trace.nu\"" in
let idle_terminal_cmd = "nu --stdin \"workflows/scripts/factory-idle.nu\" --terminal" in
(
  {
    meta = {
      name = "mantle-factory-loop",
      description = "Typed Lattice 11-node outer autonomous loop for OnixResearch/mantle: consumes actionable work from Kiln (GET /v1/work?repo=OnixResearch/mantle&actionable_only=true&compact=true), classifies architectural vs perf Cairn changes to route native subworkflows mantle-arena vs mantle-hillclimb (or clean IDLE), evaluates candidate outcome receipts, emits bounded kiln.failure-trace.v1 + Mneme negative memory on failures, and enqueues verified winners into Kiln's merge train.",
      created = "2026-12-09T18:55:00+00:00",
      modified = "2026-12-09T18:55:00+00:00",
    },
    nodes = [
      { id = 0, label = "Kiln Actionable Work Intake & Cairn Classification", x = 0, y = 0, input_ports = [{ id = 0, label = "stdin", type_tag = "string" }], output_ports = [{ id = 1, label = "stdout", type_tag = "string" }, { id = 2, label = "stderr", type_tag = "string" }, { id = 3, label = "exit", type_tag = "exitcode" }] },
      { id = 1, label = "Route Work Item (ARENA vs HILLCLIMB vs IDLE)", x = 340, y = 0, input_ports = [{ id = 4, label = "value", type_tag = "any" }], output_ports = [{ id = 5, label = "arena", type_tag = "any" }, { id = 6, label = "hillclimb", type_tag = "any" }, { id = 7, label = "idle", type_tag = "any" }] },
      { id = 2, label = "Subworkflow: mantle-arena (Architectural Breakthrough)", x = 700, y = -180, input_ports = [{ id = 8, label = "input", type_tag = "any" }], output_ports = [{ id = 9, label = "result", type_tag = "any" }] },
      { id = 3, label = "Subworkflow: mantle-hillclimb (Pareto Hillclimb)", x = 700, y = 0, input_ports = [{ id = 10, label = "input", type_tag = "any" }], output_ports = [{ id = 11, label = "result", type_tag = "any" }] },
      { id = 4, label = "Idle Queue Receipt (No Actionable Work)", x = 700, y = 180, input_ports = [{ id = 12, label = "stdin", type_tag = "string" }], output_ports = [{ id = 13, label = "stdout", type_tag = "string" }, { id = 14, label = "stderr", type_tag = "string" }, { id = 15, label = "exit", type_tag = "exitcode" }] },
      { id = 5, label = "Merge Active Route Outcome (First)", x = 1060, y = 0, input_ports = [{ id = 16, label = "arena_out", type_tag = "any" }, { id = 17, label = "hillclimb_out", type_tag = "any" }, { id = 18, label = "idle_out", type_tag = "any" }], output_ports = [{ id = 19, label = "merged", type_tag = "any" }] },
      { id = 6, label = "Evaluate Route Outcome & Bind Receipt", x = 1400, y = 0, input_ports = [{ id = 20, label = "stdin", type_tag = "string" }], output_ports = [{ id = 21, label = "stdout", type_tag = "string" }, { id = 22, label = "stderr", type_tag = "string" }, { id = 23, label = "exit", type_tag = "exitcode" }] },
      { id = 7, label = "Route Outcome (VERIFIED vs FAILED vs IDLE)", x = 1740, y = 0, input_ports = [{ id = 24, label = "value", type_tag = "any" }], output_ports = [{ id = 25, label = "verified", type_tag = "any" }, { id = 26, label = "failed", type_tag = "any" }, { id = 27, label = "idle", type_tag = "any" }] },
      { id = 8, label = "Enqueue Verified Winner into Kiln Merge Train", x = 2100, y = -180, input_ports = [{ id = 28, label = "stdin", type_tag = "string" }], output_ports = [{ id = 29, label = "stdout", type_tag = "string" }, { id = 30, label = "stderr", type_tag = "string" }, { id = 31, label = "exit", type_tag = "exitcode" }] },
      { id = 9, label = "Emit kiln.failure-trace.v1 & Mneme Negative Memory", x = 2100, y = 0, input_ports = [{ id = 32, label = "stdin", type_tag = "string" }], output_ports = [{ id = 33, label = "stdout", type_tag = "string" }, { id = 34, label = "stderr", type_tag = "string" }, { id = 35, label = "exit", type_tag = "exitcode" }] },
      { id = 10, label = "Emit Clean Factory Idle Verdict", x = 2100, y = 180, input_ports = [{ id = 36, label = "stdin", type_tag = "string" }], output_ports = [{ id = 37, label = "stdout", type_tag = "string" }, { id = 38, label = "stderr", type_tag = "string" }, { id = 39, label = "exit", type_tag = "exitcode" }] },
    ],
    edges = [
      { source = 1, target = 4 },
      { source = 5, target = 8 },
      { source = 6, target = 10 },
      { source = 7, target = 12 },
      { source = 9, target = 16 },
      { source = 11, target = 17 },
      { source = 13, target = 18 },
      { source = 19, target = 20 },
      { source = 21, target = 24 },
      { source = 25, target = 28 },
      { source = 26, target = 32 },
      { source = 27, target = 36 },
    ],
    configs = [
      make_shell 0 intake_cmd 180 true,
      make_condition 1 [
        { label = "arena", predicate = "contains:FACTORY_ROUTE=ARENA" },
        { label = "hillclimb", predicate = "contains:FACTORY_ROUTE=HILLCLIMB" },
        { label = "idle", predicate = "contains:FACTORY_ROUTE=IDLE" },
      ],
      make_subworkflow 2 "mantle-arena",
      make_subworkflow 3 "mantle-hillclimb",
      make_shell 4 idle_branch_cmd 30 true,
      make_merge_first 5,
      make_shell 6 eval_cmd 60 true,
      make_condition 7 [
        { label = "verified", predicate = "contains:FACTORY_OUTCOME=VERIFIED" },
        { label = "failed", predicate = "contains:FACTORY_OUTCOME=FAILED" },
        { label = "idle", predicate = "contains:FACTORY_OUTCOME=IDLE" },
      ],
      make_shell 8 merge_train_cmd 180 true,
      make_shell 9 failure_trace_cmd 120 true,
      make_shell 10 idle_terminal_cmd 30 true,
    ],
    triggers = [],
  }
) | Workflow
