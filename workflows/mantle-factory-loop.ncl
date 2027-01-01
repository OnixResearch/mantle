# Typed Lattice 19-node self-auditing outer autonomous factory-loop DAG for OnixResearch/mantle:
#   Node 0 : Kiln Actionable Work Intake (`GET /v1/work?repo=OnixResearch/mantle&actionable_only=true&compact=true`)
#            & Cairn Classification (architectural breakthroughs -> ARENA, perf/local -> HILLCLIMB, none -> IDLE)
#   Node 1 : Condition (`FACTORY_ROUTE=ARENA` vs `HILLCLIMB` vs `IDLE`)
#   Node 2 : Subworkflow (`mantle-arena`) for architectural Cairn breakthroughs
#   Node 3 : Subworkflow (`mantle-hillclimb`) for single-hypothesis Pareto hillclimb (`MANTLE_OTEL_SUMMARY=1`)
#   Node 11: OTel Bottleneck Capture & Receipt Check (`MANTLE_OTEL_TRACE_OUT` + `MANTLE_OTEL_SUMMARY=1`)
#            measuring per-component IO/CPU/wall bottlenecks on every hillclimb run
#   Node 4 : Idle Queue Receipt (`FACTORY_EXEC_OUTCOME=IDLE`)
#   Node 5 : Merge(first) across active route outcome (`arena_out`, `hillclimb_out`, `idle_out`)
#   Node 6 : Evaluate Execution Outcome & Bind Verified Candidate Receipt (`FACTORY_OUTCOME=VERIFIED|FAILED|IDLE`)
#   Node 7 : Condition (`FACTORY_OUTCOME=VERIFIED` vs `FAILED` vs `IDLE`)
#   Node 12: Pre-Merge Shift-Left Stack Gate (`nu scripts/mantle-stack-gate.nu --json --strict`)
#   Node 13: Dual-Model Adversarial Red-Team Auditor A (`claude-opus-5-5-high`, read-only)
#   Node 14: Dual-Model Adversarial Red-Team Auditor B (`gpt-6.2-astra`, read-only)
#   Node 15: Merge(collect) `stack_gate` + `audit_claude` + `audit_gpt`
#   Node 16: Fail-Closed Pre-Merge & 0-CRITICAL/0-HIGH Audit Verdict Gate (`PRE_MERGE_AUDIT_VERDICT=PASS|FAIL`)
#   Node 17: Condition (`PRE_MERGE_AUDIT_VERDICT=PASS` vs `FAIL`)
#   Node 18: Merge(first) failure routes (`eval_failed`, `audit_failed`) into fail-closed trace emitter
#   Node 8 : Enqueue Verified & Audited Winner into Kiln Merge Train (`/v1/merge-train/enqueue`)
#   Node 9 : Emit `kiln.failure-trace.v1` & Mneme Negative-Memory Hook (fail-closed exit 1)
#   Node 10: Emit Clean Factory Idle Verdict (`FACTORY_VERDICT=IDLE`)
#
# Validate with:
#   nickel typecheck workflows/mantle-factory-loop.ncl
#   lattice lint --json workflows/mantle-factory-loop.ncl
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
let mantle_dir = "/home/brittonr/git/OnixResearch/mantle" in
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
let make_shell_env = fun id cmd env_vars timeout pipe => {
  node_id = id, kind = "shell", runtime_kind = "shell", runtime_key = "default",
  effect_policy = "", cache_policy = "", retry_policy = "", artifact_policy = "",
  command = cmd, cwd = [], env = env_vars, secret_env = [],
  http_method = "", url = "", headers = [], body = [],
  file_operation = "", file_path = "", file_content = [], overwrite = false, allowed_roots = [],
  image_path = "", image_allowed_roots = [], image_max_bytes = 0,
  agent_target = "", agent_prompt = "", agent_prompt_file = [], agent_output_mode = "",
  agent_model_hint = [], agent_tool_policy = "", agent_context_refs = [], agent_cwd = [], agent_session = [],
  condition_branches = [], merge_policy = "", merge_required_inputs = [],
  subworkflow_name = "", subworkflow_input_mappings = [], subworkflow_output_mappings = [], approval = [],
  timeout_secs = timeout, pipe_stdin = pipe,
} in
let make_subworkflow = fun id name env_vars => {
  node_id = id, kind = "subworkflow", runtime_kind = "subworkflow", runtime_key = "default",
  effect_policy = "", cache_policy = "", retry_policy = "", artifact_policy = "",
  command = "", cwd = [], env = env_vars, secret_env = [],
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
let make_auditor = fun id dir prompt model_hint context_refs session => {
  node_id = id, kind = "agent", runtime_kind = "agent", runtime_key = "pi",
  effect_policy = "", cache_policy = "", retry_policy = "", artifact_policy = "",
  command = "", cwd = [], env = [], secret_env = [],
  http_method = "", url = "", headers = [], body = [],
  file_operation = "", file_path = "", file_content = [], overwrite = false, allowed_roots = [],
  image_path = "", image_allowed_roots = [], image_max_bytes = 0,
  agent_target = "pi", agent_prompt = prompt, agent_prompt_file = [], agent_output_mode = "text",
  agent_model_hint = model_hint, agent_tool_policy = "read-only", agent_context_refs = context_refs, agent_cwd = [dir], agent_session = session,
  condition_branches = [], merge_policy = "", merge_required_inputs = [],
  subworkflow_name = "", subworkflow_input_mappings = [], subworkflow_output_mappings = [], approval = [],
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
let make_merge_collect = fun id req_inputs => {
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
let intake_cmd = "nu --stdin \"workflows/scripts/factory-intake.nu\"" in
let idle_branch_cmd = "nu --stdin \"workflows/scripts/factory-idle.nu\"" in
let eval_cmd = "nu --stdin \"workflows/scripts/factory-eval.nu\"" in
let merge_train_cmd = "nu --stdin \"workflows/scripts/factory-merge-train.nu\"" in
let failure_trace_cmd = "nu --stdin \"workflows/scripts/factory-failure-trace.nu\"" in
let idle_terminal_cmd = "nu --stdin \"workflows/scripts/factory-idle.nu\" --terminal" in
let otel_capture_cmd = "nu --stdin -c 'let stdin_text = ($in | default \"\"); let dirs = ($stdin_text | parse -r \"FACTORY_RUN_DIR=(?P<dir>[^\\\\s\\\"\\\\\\\\]+)\" | get dir | uniq); let run_dir = if ($dirs | length) == 1 { $dirs | first } else { let base = ($env.MANTLE_FACTORY_RUN_BASE? | default ((pwd) | path join \"target\" \"mantle-factory-loop\")); let cands = (try { glob ($base | path join \"*\" \"run-meta.json\") | sort } catch { [] }); if ($cands | is-empty) { let fb = ($base | path join \"otel-fallback\"); mkdir $fb; $fb } else { $cands | last | path dirname } }; mkdir $run_dir; let trace_out = ($run_dir | path join \"mantle-otel-trace.json\"); let mantle_bin = (which mantle | get -o 0.path | default \"\"); let probe = if ($mantle_bin | is-not-empty) { with-env { MANTLE_OTEL_TRACE_OUT: $trace_out, MANTLE_OTEL_SUMMARY: \"1\" } { ^$mantle_bin --json doctor | complete } } else { { exit_code: -1, stdout: \"\", stderr: \"mantle binary not on PATH\" } }; let parsed = if ($trace_out | path exists) { try { open --raw $trace_out | from json } catch { null } } else { null }; let valid = ($parsed != null) and (($parsed | describe) =~ \"^record\"); let status = if $valid { \"CAPTURED\" } else { \"MISSING_OR_INVALID\" }; { schema: \"mantle.factory-loop.otel-receipt.v1\", trace_out: $trace_out, otel_summary_enabled: true, components_measured: [\"io\", \"cpu\", \"wall\"], probe_exit_code: $probe.exit_code, trace_valid: $valid, span_count: (if $valid { ($parsed | get -o total_spans | default 0) } else { 0 }), bottlenecks: (if $valid { ($parsed | get -o bottlenecks | default []) } else { [] }), status: $status } | to json | save --force ($run_dir | path join \"otel-bottleneck-receipt.json\"); if not ($stdin_text | str trim | is-empty) { print $stdin_text }; print $\"FACTORY_RUN_DIR=($run_dir)\"; print $\"MANTLE_OTEL_TRACE_OUT=($trace_out)\"; print \"MANTLE_OTEL_SUMMARY=1\"; print $\"OTEL_BOTTLENECK_RECEIPT=($status)\"'" in
let stack_gate_cmd = "nu --stdin -c 'let stdin_text = ($in | default \"\"); let dirs = ($stdin_text | parse -r \"FACTORY_RUN_DIR=(?P<dir>[^\\\\s\\\"\\\\\\\\]+)\" | get dir | uniq); if ($dirs | length) != 1 { error make { msg: \"fail-closed: pre-merge stack gate expected exactly 1 FACTORY_RUN_DIR on stdin\" } }; let run_dir = ($dirs | first); let res = (^nu scripts/mantle-stack-gate.nu --json --strict | complete); let parsed = (try { $res.stdout | from json } catch { null }); let valid = ($parsed != null) and (($parsed | describe) =~ \"^record\"); let verdict = if $valid { ($parsed | get -o verdict | default \"FAIL\") } else { \"FAIL\" }; let passed = if $valid { ($parsed | get -o passed | default false) } else { false }; let gate_pass = ($res.exit_code == 0) and $passed and ($verdict == \"PASS\"); let status = if $gate_pass { \"PASS\" } else { \"FAIL\" }; { schema: \"mantle.factory-loop.stack-gate.v1\", exit_code: $res.exit_code, verdict: $verdict, passed: $passed, status: $status, report: $parsed, stderr: ($res.stderr | str trim) } | to json | save --force ($run_dir | path join \"pre-merge-stack-gate.json\"); print $\"FACTORY_RUN_DIR=($run_dir)\"; print $\"STACK_GATE_STATUS=($status)\"; print $\"STACK_GATE_VERDICT=($verdict)\"; print $\"STACK_GATE_EXIT=($res.exit_code)\"'" in
let audit_verdict_cmd = "nu --stdin -c 'let stdin_text = ($in | default \"\"); let dirs = ($stdin_text | parse -r \"FACTORY_RUN_DIR=(?P<dir>[^\\\\s\\\"\\\\\\\\]+)\" | get dir | uniq); if ($dirs | length) != 1 { error make { msg: \"fail-closed: audit verdict gate expected exactly 1 FACTORY_RUN_DIR on stdin\" } }; let run_dir = ($dirs | first); let gate_pass = ($stdin_text | str contains \"STACK_GATE_STATUS=PASS\") and (not ($stdin_text | str contains \"STACK_GATE_STATUS=FAIL\")); let crits = ($stdin_text | parse -r \"AUDIT_CRITICAL=(?P<n>[0-9]+)\" | get n | each {|v| $v | into int }); let highs = ($stdin_text | parse -r \"AUDIT_HIGH=(?P<n>[0-9]+)\" | get n | each {|v| $v | into int }); let pass_votes = ($stdin_text | parse -r \"AUDIT_VERDICT=(?P<v>PASS|FAIL)\" | get v | where {|v| $v == \"PASS\" } | length); let fail_votes = ($stdin_text | parse -r \"AUDIT_VERDICT=(?P<v>PASS|FAIL)\" | get v | where {|v| $v == \"FAIL\" } | length); let crit_total = if ($crits | is-empty) { -1 } else { $crits | math sum }; let high_total = if ($highs | is-empty) { -1 } else { $highs | math sum }; let dual_complete = (($crits | length) >= 2) and (($highs | length) >= 2) and ($pass_votes >= 2) and ($fail_votes == 0); let verdict = if ($gate_pass and $dual_complete and ($crit_total == 0) and ($high_total == 0)) { \"PASS\" } else { \"FAIL\" }; { schema: \"mantle.factory-loop.pre-merge-audit.v1\", stack_gate_pass: $gate_pass, dual_model_complete: $dual_complete, pass_votes: $pass_votes, fail_votes: $fail_votes, critical_total: $crit_total, high_total: $high_total, verdict: $verdict } | to json | save --force ($run_dir | path join \"pre-merge-audit-verdict.json\"); print $\"FACTORY_RUN_DIR=($run_dir)\"; print $\"AUDIT_CRITICAL_TOTAL=($crit_total)\"; print $\"AUDIT_HIGH_TOTAL=($high_total)\"; print $\"PRE_MERGE_AUDIT_VERDICT=($verdict)\"'" in
let redteam_audit_prompt = "You are an independent, read-only adversarial red-team auditor gating merge for OnixResearch/mantle. Inspect the current candidate git diff (`git diff origin/main...HEAD`) and the pre-merge shift-left stack gate receipt (`pre-merge-stack-gate.json` in FACTORY_RUN_DIR). Hunt aggressively for: (1) soundness, memory safety, unsafe_code, or fail-open security regressions; (2) determinism, lockfile, or store integrity regressions; (3) silent error swallowing, swallowed exit codes, or policy bypasses; (4) performance regressions or unbounded resource growth. Classify every concrete defect strictly by severity (CRITICAL, HIGH, MEDIUM, LOW). You MUST end your response with exact machine-parseable lines:\nAUDIT_CRITICAL=<non-negative integer>\nAUDIT_HIGH=<non-negative integer>\nAUDIT_VERDICT=PASS (ONLY if AUDIT_CRITICAL=0 and AUDIT_HIGH=0 and STACK_GATE_STATUS=PASS) or AUDIT_VERDICT=FAIL." in
(
  {
    meta = {
      name = "mantle-factory-loop",
      description = "Typed Lattice 19-node self-auditing outer autonomous loop for OnixResearch/mantle: consumes actionable work from Kiln, routes mantle-arena vs mantle-hillclimb (with automatic OTel bottleneck capture via MANTLE_OTEL_TRACE_OUT + MANTLE_OTEL_SUMMARY=1), evaluates candidate receipts, runs pre-merge shift-left gate (nu scripts/mantle-stack-gate.nu --json --strict) + parallel dual-model adversarial red-team audit (claude-opus-5-5-high + gpt-6.2-astra) gating Kiln merge-train enqueue on 0 CRITICAL / 0 HIGH findings, and emits kiln.failure-trace.v1 + Mneme negative memory on any failure or audit rejection.",
      created = "2026-12-09T18:55:00+00:00",
      modified = "2027-01-01T16:55:00+00:00",
    },
    nodes = [
      { id = 0, label = "Kiln Actionable Work Intake & Cairn Classification", x = 0, y = 0, input_ports = [{ id = 0, label = "stdin", type_tag = "string" }], output_ports = [{ id = 1, label = "stdout", type_tag = "string" }, { id = 2, label = "stderr", type_tag = "string" }, { id = 3, label = "exit", type_tag = "exitcode" }] },
      { id = 1, label = "Route Work Item (ARENA vs HILLCLIMB vs IDLE)", x = 340, y = 0, input_ports = [{ id = 4, label = "value", type_tag = "any" }], output_ports = [{ id = 5, label = "arena", type_tag = "any" }, { id = 6, label = "hillclimb", type_tag = "any" }, { id = 7, label = "idle", type_tag = "any" }] },
      { id = 2, label = "Subworkflow: mantle-arena (Architectural Breakthrough)", x = 700, y = -200, input_ports = [{ id = 8, label = "input", type_tag = "any" }], output_ports = [{ id = 9, label = "result", type_tag = "any" }] },
      { id = 3, label = "Subworkflow: mantle-hillclimb (Pareto Hillclimb)", x = 700, y = 0, input_ports = [{ id = 10, label = "input", type_tag = "any" }], output_ports = [{ id = 11, label = "result", type_tag = "any" }] },
      { id = 11, label = "OTel Bottleneck Capture & Receipt Check (IO/CPU/Wall)", x = 1040, y = 0, input_ports = [{ id = 40, label = "stdin", type_tag = "string" }], output_ports = [{ id = 41, label = "stdout", type_tag = "string" }, { id = 42, label = "stderr", type_tag = "string" }, { id = 43, label = "exit", type_tag = "exitcode" }] },
      { id = 4, label = "Idle Queue Receipt (No Actionable Work)", x = 700, y = 200, input_ports = [{ id = 12, label = "stdin", type_tag = "string" }], output_ports = [{ id = 13, label = "stdout", type_tag = "string" }, { id = 14, label = "stderr", type_tag = "string" }, { id = 15, label = "exit", type_tag = "exitcode" }] },
      { id = 5, label = "Merge Active Route Outcome (First)", x = 1380, y = 0, input_ports = [{ id = 16, label = "arena_out", type_tag = "any" }, { id = 17, label = "hillclimb_out", type_tag = "any" }, { id = 18, label = "idle_out", type_tag = "any" }], output_ports = [{ id = 19, label = "merged", type_tag = "any" }] },
      { id = 6, label = "Evaluate Route Outcome & Bind Receipt", x = 1720, y = 0, input_ports = [{ id = 20, label = "stdin", type_tag = "string" }], output_ports = [{ id = 21, label = "stdout", type_tag = "string" }, { id = 22, label = "stderr", type_tag = "string" }, { id = 23, label = "exit", type_tag = "exitcode" }] },
      { id = 7, label = "Route Outcome (VERIFIED vs FAILED vs IDLE)", x = 2060, y = 0, input_ports = [{ id = 24, label = "value", type_tag = "any" }], output_ports = [{ id = 25, label = "verified", type_tag = "any" }, { id = 26, label = "failed", type_tag = "any" }, { id = 27, label = "idle", type_tag = "any" }] },
      { id = 12, label = "Pre-Merge Shift-Left Stack Gate (mantle-stack-gate --strict)", x = 2420, y = -220, input_ports = [{ id = 44, label = "stdin", type_tag = "string" }], output_ports = [{ id = 45, label = "stdout", type_tag = "string" }, { id = 46, label = "stderr", type_tag = "string" }, { id = 47, label = "exit", type_tag = "exitcode" }] },
      { id = 13, label = "Adversarial Red-Team Audit A (claude-opus-5-5-high)", x = 2780, y = -340, input_ports = [{ id = 48, label = "prompt", type_tag = "string" }, { id = 49, label = "image", type_tag = "image" }, { id = 50, label = "json", type_tag = "json" }], output_ports = [{ id = 51, label = "text", type_tag = "string" }, { id = 52, label = "json", type_tag = "json" }, { id = 53, label = "image", type_tag = "image" }, { id = 54, label = "artifact", type_tag = "bytes" }, { id = 55, label = "metadata", type_tag = "json" }] },
      { id = 14, label = "Adversarial Red-Team Audit B (gpt-6.2-astra)", x = 2780, y = -120, input_ports = [{ id = 56, label = "prompt", type_tag = "string" }, { id = 57, label = "image", type_tag = "image" }, { id = 58, label = "json", type_tag = "json" }], output_ports = [{ id = 59, label = "text", type_tag = "string" }, { id = 60, label = "json", type_tag = "json" }, { id = 61, label = "image", type_tag = "image" }, { id = 62, label = "artifact", type_tag = "bytes" }, { id = 63, label = "metadata", type_tag = "json" }] },
      { id = 15, label = "Collect Shift-Left Gate & Dual-Model Audit Reports", x = 3140, y = -220, input_ports = [{ id = 64, label = "stack_gate", type_tag = "any" }, { id = 65, label = "audit_claude", type_tag = "any" }, { id = 66, label = "audit_gpt", type_tag = "any" }], output_ports = [{ id = 67, label = "merged", type_tag = "any" }] },
      { id = 16, label = "Fail-Closed 0-CRITICAL / 0-HIGH Audit Verdict Gate", x = 3480, y = -220, input_ports = [{ id = 68, label = "stdin", type_tag = "string" }], output_ports = [{ id = 69, label = "stdout", type_tag = "string" }, { id = 70, label = "stderr", type_tag = "string" }, { id = 71, label = "exit", type_tag = "exitcode" }] },
      { id = 17, label = "Route Pre-Merge Audit Verdict (PASS vs FAIL)", x = 3820, y = -220, input_ports = [{ id = 72, label = "value", type_tag = "any" }], output_ports = [{ id = 73, label = "pass", type_tag = "any" }, { id = 74, label = "fail", type_tag = "any" }] },
      { id = 18, label = "Merge Failure & Audit Rejection Routes (First)", x = 4160, y = 40, input_ports = [{ id = 75, label = "eval_failed", type_tag = "any" }, { id = 76, label = "audit_failed", type_tag = "any" }], output_ports = [{ id = 77, label = "merged", type_tag = "any" }] },
      { id = 8, label = "Enqueue Verified & Audited Winner into Kiln Merge Train", x = 4180, y = -260, input_ports = [{ id = 28, label = "stdin", type_tag = "string" }], output_ports = [{ id = 29, label = "stdout", type_tag = "string" }, { id = 30, label = "stderr", type_tag = "string" }, { id = 31, label = "exit", type_tag = "exitcode" }] },
      { id = 9, label = "Emit kiln.failure-trace.v1 & Mneme Negative Memory", x = 4520, y = 40, input_ports = [{ id = 32, label = "stdin", type_tag = "string" }], output_ports = [{ id = 33, label = "stdout", type_tag = "string" }, { id = 34, label = "stderr", type_tag = "string" }, { id = 35, label = "exit", type_tag = "exitcode" }] },
      { id = 10, label = "Emit Clean Factory Idle Verdict", x = 2420, y = 220, input_ports = [{ id = 36, label = "stdin", type_tag = "string" }], output_ports = [{ id = 37, label = "stdout", type_tag = "string" }, { id = 38, label = "stderr", type_tag = "string" }, { id = 39, label = "exit", type_tag = "exitcode" }] },
    ],
    edges = [
      { source = 1, target = 4 },
      { source = 5, target = 8 },
      { source = 6, target = 10 },
      { source = 7, target = 12 },
      { source = 9, target = 16 },
      { source = 11, target = 40 },
      { source = 41, target = 17 },
      { source = 13, target = 18 },
      { source = 19, target = 20 },
      { source = 21, target = 24 },
      { source = 25, target = 44 },
      { source = 45, target = 48 },
      { source = 45, target = 56 },
      { source = 45, target = 64 },
      { source = 51, target = 65 },
      { source = 59, target = 66 },
      { source = 67, target = 68 },
      { source = 69, target = 72 },
      { source = 73, target = 28 },
      { source = 26, target = 75 },
      { source = 74, target = 76 },
      { source = 77, target = 32 },
      { source = 27, target = 36 },
    ],
    configs = [
      make_shell 0 intake_cmd 180 true,
      make_condition 1 [
        { label = "arena", predicate = "contains:FACTORY_ROUTE=ARENA" },
        { label = "hillclimb", predicate = "contains:FACTORY_ROUTE=HILLCLIMB" },
        { label = "idle", predicate = "contains:FACTORY_ROUTE=IDLE" },
      ],
      make_subworkflow 2 "mantle-arena" [{ key = "MANTLE_OTEL_SUMMARY", value = "1" }],
      make_subworkflow 3 "mantle-hillclimb" [{ key = "MANTLE_OTEL_SUMMARY", value = "1" }],
      make_shell_env 11 otel_capture_cmd [{ key = "MANTLE_OTEL_SUMMARY", value = "1" }] 180 true,
      make_shell 4 idle_branch_cmd 30 true,
      make_merge_first 5,
      make_shell 6 eval_cmd 60 true,
      make_condition 7 [
        { label = "verified", predicate = "contains:FACTORY_OUTCOME=VERIFIED" },
        { label = "failed", predicate = "contains:FACTORY_OUTCOME=FAILED" },
        { label = "idle", predicate = "contains:FACTORY_OUTCOME=IDLE" },
      ],
      make_shell 12 stack_gate_cmd 300 true,
      make_auditor 13 mantle_dir redteam_audit_prompt ["claude-opus-5-5-high"] ["audit_role=redteam_primary"] ["mantle-factory-audit-claude"],
      make_auditor 14 mantle_dir redteam_audit_prompt ["gpt-6.2-astra"] ["audit_role=redteam_secondary"] ["mantle-factory-audit-gpt"],
      make_merge_collect 15 ["stack_gate", "audit_claude", "audit_gpt"],
      make_shell 16 audit_verdict_cmd 60 true,
      make_condition 17 [
        { label = "pass", predicate = "contains:PRE_MERGE_AUDIT_VERDICT=PASS" },
        { label = "fail", predicate = "contains:PRE_MERGE_AUDIT_VERDICT=FAIL" },
      ],
      make_merge_first 18,
      make_shell 8 merge_train_cmd 180 true,
      make_shell 9 failure_trace_cmd 120 true,
      make_shell 10 idle_terminal_cmd 30 true,
    ],
    triggers = [],
  }
) | Workflow
