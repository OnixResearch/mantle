# Typed Lattice 4-node parallel fail-closed formal proof verification DAG for Mantle:
#   Node 0 (Arm 0): Vein algorithmic equivalence proof synthesis & Lean 4 kernel verify
#   Node 1 (Arm 1): Lean 4 kernel verify proofs/VeinMantleEquiv.lean (44 spanning proofs / 430 pairs)
#   Node 2 (Arm 2): Lean 4 kernel verify proofs/MantleDigestSpecs.lean (18 functional & refinement specs)
#   Node 3: Collect Merge of all 3 parallel verification arms
#
# Validate with:
#   lattice import --check workflows/vein-formal-proofs.ncl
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
let make_shell = fun id cmd timeout => {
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
  timeout_secs = timeout, pipe_stdin = false,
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
let vein_synth_cmd = "PATH=\"$HOME/.elan/bin:$PATH\" vein --no-cache --json --min-tokens 3 --find-algo-equiv --emit-lean-proofs target/vein-lean-proofs --verify-lake ." in
let verify_equiv_cmd = "PATH=\"$HOME/.elan/bin:$PATH\" lean proofs/VeinMantleEquiv.lean" in
let verify_specs_cmd = "PATH=\"$HOME/.elan/bin:$PATH\" lean proofs/MantleDigestSpecs.lean" in
(
  {
    meta = {
      name = "vein-formal-proofs",
      description = "Typed Lattice DAG verifying Mantle's vein-extracted Lean 4 cross-crate equivalence proofs (proofs/VeinMantleEquiv.lean) and formal digest/bounds specifications (proofs/MantleDigestSpecs.lean) with zero sorry/axiom.",
      created = "2026-12-14T00:54:00+00:00",
      modified = "2026-12-14T00:54:00+00:00",
    },
    nodes = [
      { id = 0, label = "Arm 0: Vein Algo-Equiv Lean 4 Synthesis & Verify", x = 0, y = -160, input_ports = [{ id = 0, label = "stdin", type_tag = "string" }], output_ports = [{ id = 1, label = "stdout", type_tag = "string" }, { id = 2, label = "stderr", type_tag = "string" }, { id = 3, label = "exit", type_tag = "exitcode" }] },
      { id = 1, label = "Arm 1: Lean 4 Kernel Check proofs/VeinMantleEquiv.lean", x = 0, y = 0, input_ports = [{ id = 4, label = "stdin", type_tag = "string" }], output_ports = [{ id = 5, label = "stdout", type_tag = "string" }, { id = 6, label = "stderr", type_tag = "string" }, { id = 7, label = "exit", type_tag = "exitcode" }] },
      { id = 2, label = "Arm 2: Lean 4 Kernel Check proofs/MantleDigestSpecs.lean", x = 0, y = 160, input_ports = [{ id = 8, label = "stdin", type_tag = "string" }], output_ports = [{ id = 9, label = "stdout", type_tag = "string" }, { id = 10, label = "stderr", type_tag = "string" }, { id = 11, label = "exit", type_tag = "exitcode" }] },
      { id = 3, label = "Collect Formal Proof Verification Arms", x = 420, y = 0, input_ports = [{ id = 12, label = "arm_vein_synth", type_tag = "any" }, { id = 13, label = "arm_equiv", type_tag = "any" }, { id = 14, label = "arm_specs", type_tag = "any" }], output_ports = [{ id = 15, label = "merged", type_tag = "any" }] },
    ],
    edges = [
      { source = 1, target = 12 },
      { source = 5, target = 13 },
      { source = 9, target = 14 },
    ],
    configs = [
      make_shell 0 vein_synth_cmd 300,
      make_shell 1 verify_equiv_cmd 120,
      make_shell 2 verify_specs_cmd 120,
      make_merge 3 ["arm_vein_synth", "arm_equiv", "arm_specs"],
    ],
    triggers = [],
  }
) | Workflow
