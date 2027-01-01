#!/usr/bin/env nu
# Pure-Nushell shift-left stack quality merge gate for Mantle.
#
# Runs fast, runnable OnixResearch quality checks with zero Python and zero POSIX shell:
#   1. rustfmt --edition 2024 --check (changed .rs files, or ALL crates/*-core/src/**/*.rs recursively when --changed-only=false or diff is empty)
#   2. Zero-Python / zero-POSIX enforcement across ALL files under scripts/ (with explicit legacy baseline)
#   3. Fail-closed #![forbid(unsafe_code)] & zero-unsafe invariant check on ALL crates/*-core/src/
#   4. vein structural similarity scorecard + semantic drift fail-closed gate (--json + --fail-on-weaker-drift)
#   5. valence provenance / diff-impact check (fails on ANY exit_code != 0; warns or fails on missing store)
#   6. lattice lint --json on workflow .ncl files under workflows/
#   7. ChaosControl workload / receipt JSON integrity check
#
# Zero Python, zero Bash/POSIX coreutils.

const SCHEMA = "mantle.stack-gate.v1"

# Explicit frozen baseline of pre-existing legacy Python/POSIX scripts under scripts/.
# Any script under scripts/ with a forbidden extension or shebang NOT in this baseline
# (or any newly added forbidden script) fails the gate immediately.
const LEGACY_SCRIPT_BASELINE = [
  "scripts/audit-i6-coverage.py"
  "scripts/benchmark-incremental-evaluation.py"
  "scripts/benchmark-resource-policy.py"
  "scripts/capture-git-repositories.py"
  "scripts/check-bootstrap-blocker-inventory.sh"
  "scripts/check-bootstrap-parity-snapshot.sh"
  "scripts/check-constant-assertions.py"
  "scripts/check-first-party-clippy.sh"
  "scripts/check-first-party-quality.sh"
  "scripts/check-first-party-tigerstyle.sh"
  "scripts/check-i386-tinycc27-handoff-summary.sh"
  "scripts/check-mantle-transcript-quality.sh"
  "scripts/check-no-std-core-api-shape.sh"
  "scripts/check-no-std-core-deps.sh"
  "scripts/check-no-std-core-ownership.sh"
  "scripts/check-no-std-core-purity.sh"
  "scripts/check-no-std-core-scope.sh"
  "scripts/check-no-std-core.sh"
  "scripts/check-operator-command-contract.sh"
  "scripts/check-release-determinism-quality.sh"
  "scripts/check-release-nix-witness-quality.sh"
  "scripts/check-resource-evidence.py"
  "scripts/compile-cache-proof-boundary.sh"
  "scripts/import-snix-build-fork.py"
  "scripts/import-trellis-fenced-attempt.py"
  "scripts/lock-vendor-replay/replay.py"
  "scripts/lock-vendor-replay/run.sh"
  "scripts/mantlepkgs-matrix.py"
  "scripts/native_row_qualification_matrix.py"
  "scripts/native_row_qualification_profile.py"
  "scripts/no_std_core_checks.py"
  "scripts/prepare-esp-idf-inputs.py"
  "scripts/prepare-verification-bridge.py"
  "scripts/probe-darwin-isolation.py"
  "scripts/probe-darwin-process-boundaries.py"
  "scripts/probe-darwin-profile-runtime.py"
  "scripts/prove-android-apk.py"
  "scripts/prove-android-native.py"
  "scripts/prove-cargo-acquisition.py"
  "scripts/prove-cargo-build-bundle.py"
  "scripts/prove-cargo-free-rust-plan.sh"
  "scripts/prove-cargo-unit-acceptance.py"
  "scripts/prove-cc-cache-build-shell.py"
  "scripts/prove-cc-cache-slots.py"
  "scripts/prove-cmake.py"
  "scripts/prove-esp-idf.py"
  "scripts/prove-fpga.py"
  "scripts/prove-gpu-hip.py"
  "scripts/prove-model-conversion.py"
  "scripts/prove-pnpm-workspace.py"
  "scripts/prove-python-uv.py"
  "scripts/prove-real-release-determinism.sh"
  "scripts/prove-self-hosting.sh"
  "scripts/prove-unified-test.py"
  "scripts/prove-verification-bridge.py"
  "scripts/prove-zephyr-firmware.py"
  "scripts/qualify-native-rows.py"
  "scripts/quality-gate-common.sh"
  "scripts/rebuild-release-artifacts.sh"
  "scripts/rebuild-witness-request.sh"
  "scripts/remote_architecture_checks.py"
  "scripts/rust-unit-plan-build-script-replay/check.sh"
  "scripts/rust-unit-plan-build-script-replay/prepare.sh"
  "scripts/rust-unit-plan-build-script-replay/replay.sh"
  "scripts/rust-unit-plan-replay/build-tools.sh"
  "scripts/rust-unit-plan-replay/cu-build.sh"
  "scripts/rust-unit-plan-replay/cu-gen-ncl.sh"
  "scripts/rust-unit-plan-replay/cu-parity.sh"
  "scripts/rust-unit-plan-replay/cu-replay.sh"
  "scripts/rust-unit-plan-replay/cu-root.sh"
  "scripts/rust-unit-plan-replay/cu-summary.sh"
  "scripts/rust-unit-plan-replay/cu-t41-prep.sh"
  "scripts/snapshot-android-apk-source.py"
  "scripts/stagex-prepare-source-recipe.py"
  "scripts/test-check-no-std-core-runner.sh"
  "scripts/test_native_row_qualification_matrix.py"
  "scripts/test_native_row_qualification_profile.py"
  "scripts/vendor-assemble.py"
  "scripts/vendor-deps.py"
  "scripts/vendor-dynamic-assemble.py"
  "scripts/vendor-lock-oracle.py"
  "scripts/vendor-producer-build.py"
  "scripts/vendor-source-bundle.py"
  "scripts/verify-android-apk-proof.py"
  "scripts/watch-goal-retraction-smoke.py"
]

def parse-bool [val: any, flag_name: string] {
  let desc = ($val | describe)
  if $desc == "bool" {
    return $val
  }
  let s = ($val | into string | str trim | str lowercase)
  if $s in ["true", "1", "yes", "on"] {
    return true
  }
  if $s in ["false", "0", "no", "off"] {
    return false
  }
  error make { msg: $"invalid boolean value for ($flag_name): '($val)' (expected true or false)" }
}

def elapsed-ms [started: datetime]: nothing -> float {
  ((((date now) - $started) / 1ms) | math round --precision 2)
}

def make-check [
  name: string
  status: string
  started: datetime
  summary: string
  details?: record
]: nothing -> record {
  {
    name: $name
    status: $status
    elapsed_ms: (elapsed-ms $started)
    summary: $summary
    details: (if $details == null { {} } else { $details })
  }
}

def find-tool [name: string]: nothing -> string {
  let on_path = (which $name | get -o 0.path | default "")
  if ($on_path | is-not-empty) and ($on_path | path exists) {
    return $on_path
  }
  let home = ($env.HOME? | default "")
  if ($home | is-not-empty) {
    let local_bin = ($home | path join ".local/bin" $name)
    if ($local_bin | path exists) {
      return $local_bin
    }
  }
  ""
}

def git-has-ref [repo: string, ref_name: string]: nothing -> bool {
  let res = (try { ^git -C $repo rev-parse --verify --quiet $ref_name | complete } catch { { exit_code: 1, stdout: "", stderr: "" } })
  $res.exit_code == 0
}

def collect-changed-files [repo: string]: nothing -> record {
  let has_origin_main = (git-has-ref $repo "origin/main")
  mut diff_files = []
  mut added_scripts = []

  if $has_origin_main {
    let d_res = (try { ^git -C $repo diff --name-only origin/main...HEAD | complete } catch { { exit_code: 1, stdout: "", stderr: "" } })
    if $d_res.exit_code == 0 {
      $diff_files = ($d_res.stdout | lines | each { |l| $l | str trim } | where { |l| $l | is-not-empty })
    }
    let a_res = (try { ^git -C $repo diff --diff-filter=A --name-only origin/main...HEAD -- scripts | complete } catch { { exit_code: 1, stdout: "", stderr: "" } })
    if $a_res.exit_code == 0 {
      $added_scripts = ($a_res.stdout | lines | each { |l| $l | str trim } | where { |l| $l | is-not-empty })
    }
  }

  # Also capture working-tree modified/added/untracked files so uncommitted changes are gated.
  let st_res = (try { ^git -C $repo status --porcelain -uall | complete } catch { { exit_code: 1, stdout: "", stderr: "" } })
  mut wt_files = []
  mut wt_added_scripts = []
  if $st_res.exit_code == 0 {
    for line in ($st_res.stdout | lines) {
      if ($line | str length) < 4 {
        continue
      }
      let code = ($line | str substring 0..2)
      let raw_path = ($line | str substring 3.. | str trim)
      let clean_path = if ($raw_path | str contains " -> ") {
        ($raw_path | split row " -> " | last | str trim)
      } else {
        $raw_path
      }
      if ($clean_path | is-empty) {
        continue
      }
      $wt_files = ($wt_files | append $clean_path)
      if ($clean_path | str starts-with "scripts/") and (($code | str contains "?") or ($code | str contains "A")) {
        $wt_added_scripts = ($wt_added_scripts | append $clean_path)
      }
    }
  }

  {
    has_origin_main: $has_origin_main
    origin_main_diff_files: ($diff_files | uniq | sort)
    changed_files: ($diff_files | append $wt_files | uniq | sort)
    added_scripts: ($added_scripts | append $wt_added_scripts | uniq | sort)
  }
}

def check-rustfmt [repo: string, changed_only: bool, git_ctx: record]: nothing -> record {
  let t0 = (date now)
  let rustfmt_bin = (find-tool "rustfmt")
  if ($rustfmt_bin | is-empty) {
    return (make-check "rustfmt" "fail" $t0 "rustfmt binary not found on PATH" { tool: "rustfmt" })
  }

  # When --changed-only=false, or origin/main is absent, or there are no changed files (e.g. on main),
  # scan ALL crates/*-core/src/**/*.rs recursively (never a shallow glob and never silent 0-file pass on main).
  let full_core_scan = (not $changed_only) or (not $git_ctx.has_origin_main) or ($git_ctx.changed_files | is-empty)
  let targets = if $full_core_scan {
    let pattern = ($repo | path join "crates/*-core/src/**/*.rs")
    try { glob $pattern | sort } catch { [] }
  } else {
    $git_ctx.changed_files
    | where { |p| $p | str ends-with ".rs" }
    | each { |p| $repo | path join $p }
    | where { |p| $p | path exists }
  }

  let scope = if $full_core_scan { "all_core_crates_recursive" } else { "changed_rs_files" }

  if ($targets | is-empty) {
    if $full_core_scan {
      return (make-check "rustfmt" "fail" $t0 "0 .rs files matched crates/*-core/src/**/*.rs (unexpected empty scan)" {
        changed_only: $changed_only
        scope: $scope
        files_checked: 0
      })
    }
    return (make-check "rustfmt" "pass" $t0 $"0 changed .rs files across ($git_ctx.changed_files | length) changed path\(s\) \(skipped\)" {
      changed_only: $changed_only
      scope: $scope
      changed_paths_total: ($git_ctx.changed_files | length)
      files_checked: 0
    })
  }

  let res = (^$rustfmt_bin --edition 2024 --check ...$targets | complete)
  if $res.exit_code == 0 {
    return (make-check "rustfmt" "pass" $t0 $"($targets | length) .rs file\(s\) formatted cleanly \(edition 2024, scope=($scope)\)" {
      changed_only: $changed_only
      scope: $scope
      files_checked: ($targets | length)
    })
  }

  let diff_lines = ($res.stdout | lines | where { |l| $l | str starts-with "Diff in " } | first 10)
  make-check "rustfmt" "fail" $t0 $"rustfmt --edition 2024 --check failed across ($targets | length) file\(s\) \(scope=($scope)\)" {
    changed_only: $changed_only
    scope: $scope
    files_checked: ($targets | length)
    diff_headers: $diff_lines
    stderr: ($res.stderr | str trim)
  }
}

def inspect-script-violation [abs: string, rel: string]: nothing -> any {
  let ext = ($rel | path parse | get -o extension | default "" | str lowercase)
  if $ext in ["py", "sh", "bash", "zsh", "ksh"] {
    return {
      path: $rel
      reason: $"forbidden script extension .($ext); use Nushell \(.nu\) or Rust"
    }
  }
  let first_line = (try { open --raw $abs | lines | get -o 0 | default "" | str trim } catch { "" })
  if ($first_line | str starts-with "#!") {
    if ($first_line =~ '(?i)(python[0-9.]*|/bin/(ba|da|z|k)?sh\b|env\s+(ba|da|z|k)?sh\b)') {
      return {
        path: $rel
        reason: $"forbidden shebang '($first_line)'; use '#!/usr/bin/env nu'"
      }
    }
  }
  null
}

def check-zero-python-posix [repo: string, changed_only: bool, git_ctx: record]: nothing -> record {
  let t0 = (date now)
  let added = $git_ctx.added_scripts
  let scripts_dir = ($repo | path join "scripts")
  let all_scripts = (
    try { glob ($scripts_dir | path join "**/*") } catch { [] }
    | where { |p| (try { ($p | path type) == "file" } catch { false }) }
    | sort
  )

  if ($all_scripts | is-empty) {
    return (make-check "zero_python_posix_scripts" "fail" $t0 "0 files found under scripts/ (refusing silent 0-file pass)" {
      total_scripts_scanned: 0
      added_scripts_checked: ($added | length)
      legacy_baselined_present: 0
      violations: []
    })
  }

  mut violations = []
  mut legacy_present = 0

  # Always scan EVERY file under scripts/ so --changed-only=false or an empty diff on main
  # can never silently pass 0 files checked, and any unbaselined Python/POSIX script fails closed.
  for abs in $all_scripts {
    let rel = ($abs | path relative-to $repo)
    let violation = (inspect-script-violation $abs $rel)
    if $violation != null {
      let is_newly_added = ($rel in $added)
      let is_baselined = ($rel in $LEGACY_SCRIPT_BASELINE)
      if $is_newly_added or (not $is_baselined) {
        $violations = ($violations | append ($violation | merge {
          newly_added: $is_newly_added
          baselined: $is_baselined
        }))
      } else {
        $legacy_present = $legacy_present + 1
      }
    }
  }

  let details = {
    changed_only: $changed_only
    total_scripts_scanned: ($all_scripts | length)
    added_scripts_checked: ($added | length)
    legacy_baseline_cap: ($LEGACY_SCRIPT_BASELINE | length)
    legacy_baselined_present: $legacy_present
    legacy_ratcheted_out: (($LEGACY_SCRIPT_BASELINE | length) - $legacy_present)
    violations: $violations
  }

  if ($violations | is-empty) {
    return (make-check "zero_python_posix_scripts" "pass" $t0 $"($all_scripts | length) file\(s\) scanned under scripts/; 0 unbaselined/new Python/POSIX violations \(($legacy_present) baselined legacy, ($added | length) added\)" $details)
  }

  make-check "zero_python_posix_scripts" "fail" $t0 $"($violations | length) unbaselined/new Python/POSIX script violation\(s\) across ($all_scripts | length) file\(s\) under scripts/" $details
}

def strip-rust-comments-preserve-lines [raw: string]: nothing -> list<string> {
  # Strip /* ... */ block comments and // line comments while preserving 1-to-1 line numbering.
  mut out = []
  mut in_block = false
  for line in ($raw | lines) {
    mut cur = $line
    if $in_block {
      let close_idx = ($cur | str index-of "*/")
      if $close_idx < 0 {
        $out = ($out | append "")
        continue
      }
      $cur = ($cur | str substring ($close_idx + 2)..)
      $in_block = false
    }
    # Remove any complete /* ... */ segments on this line.
    $cur = ($cur | str replace -a -r '/\*.*?\*/' ' ')
    # Check if a block comment opens and does not close on this line.
    let open_idx = ($cur | str index-of "/*")
    let line_comment_idx = ($cur | str index-of "//")
    if ($open_idx >= 0) and (($line_comment_idx < 0) or ($open_idx < $line_comment_idx)) {
      $cur = ($cur | str substring 0..$open_idx)
      $in_block = true
    } else if $line_comment_idx >= 0 {
      $cur = ($cur | str substring 0..$line_comment_idx)
    }
    $out = ($out | append $cur)
  }
  $out
}

def check-forbid-unsafe-core [repo: string, changed_only: bool, git_ctx: record]: nothing -> record {
  let t0 = (date now)
  let lib_pattern = ($repo | path join "crates/*-core/src/lib.rs")
  let core_libs = (try { glob $lib_pattern | sort } catch { [] })

  if ($core_libs | is-empty) {
    return (make-check "forbid_unsafe_core" "fail" $t0 "0 crates/*-core/src/lib.rs files found (refusing silent 0-crate pass)" {
      total_core_crates: 0
      compliant_core_crates: 0
      missing_forbid: []
      actual_unsafe_hits: []
    })
  }

  mut missing_forbid = []
  mut changed_missing = []
  let changed_set = $git_ctx.changed_files

  for lib_path in $core_libs {
    let rel = ($lib_path | path relative-to $repo)
    let raw = (try { open --raw $lib_path } catch { "" })
    if not ($raw | str contains "#![forbid(unsafe_code)]") {
      $missing_forbid = ($missing_forbid | append $rel)
      if ($rel in $changed_set) {
        $changed_missing = ($changed_missing | append $rel)
      }
    }
  }

  # Scan all crates/*-core/src/**/*.rs for single-line and multiline unsafe constructs:
  #   - unsafe { ... } (including multiline `unsafe\n{`)
  #   - static mut
  #   - #[unsafe(...)] (Rust 2024 unsafe attributes)
  #   - unsafe fn / unsafe trait / unsafe impl / unsafe extern
  let src_pattern = ($repo | path join "crates/*-core/src/**/*.rs")
  let core_sources = (try { glob $src_pattern | sort } catch { [] })
  let unsafe_re = '(?ms)(?:^|[^A-Za-z0-9_])(?:unsafe\s*\{|static\s+mut\b|#\[unsafe\(|unsafe\s+(?:fn|trait|impl|extern)\b)'
  mut unsafe_hits = []
  for src_path in $core_sources {
    let rel = ($src_path | path relative-to $repo)
    let raw = (try { open --raw $src_path } catch { "" })
    if (not ($raw | str contains "unsafe")) and (not ($raw =~ '(?ms)\bstatic\s+mut\b')) {
      continue
    }
    let clean_lines = (strip-rust-comments-preserve-lines $raw)
    let clean_text = ($clean_lines | str join "\n")
    if not ($clean_text =~ $unsafe_re) {
      continue
    }

    mut file_hits = 0
    let n_lines = ($clean_lines | length)
    for row in ($clean_lines | enumerate) {
      let trimmed = ($row.item | str trim)
      if ($trimmed | is-empty) {
        continue
      }
      if ($trimmed =~ $unsafe_re) {
        $unsafe_hits = ($unsafe_hits | append {
          path: $rel
          line: ($row.index + 1)
          text: $trimmed
        })
        $file_hits = $file_hits + 1
        continue
      }
      # Catch multiline constructs such as `unsafe\n{`, `static\nmut`, or `unsafe\nfn`.
      let next_idx = $row.index + 1
      if $next_idx < $n_lines {
        let next_trimmed = ($clean_lines | get $next_idx | str trim)
        let pair = $"($trimmed)\n($next_trimmed)"
        if ($next_trimmed | is-not-empty) and (not ($next_trimmed =~ $unsafe_re)) and ($pair =~ $unsafe_re) {
          $unsafe_hits = ($unsafe_hits | append {
            path: $rel
            line: ($row.index + 1)
            text: $"($trimmed) ($next_trimmed)"
          })
          $file_hits = $file_hits + 1
        }
      }
    }
    # Fail closed even for >2-line split constructs (e.g. `unsafe\n\n{`).
    if $file_hits == 0 {
      $unsafe_hits = ($unsafe_hits | append {
        path: $rel
        line: 0
        text: "<multiline unsafe construct matched across >2 lines>"
      })
    }
  }

  let total = ($core_libs | length)
  let compliant = ($total - ($missing_forbid | length))
  let details = {
    total_core_crates: $total
    compliant_core_crates: $compliant
    core_source_files_scanned: ($core_sources | length)
    missing_forbid: $missing_forbid
    changed_missing_forbid: $changed_missing
    actual_unsafe_hits: $unsafe_hits
    changed_only: $changed_only
  }

  if ($unsafe_hits | is-not-empty) {
    return (make-check "forbid_unsafe_core" "fail" $t0 $"found ($unsafe_hits | length) actual unsafe item\(s\) inside crates/*-core/src/" $details)
  }

  # Always FAIL CLOSED when ANY crates/*-core/src/lib.rs is missing #![forbid(unsafe_code)].
  if ($missing_forbid | is-not-empty) {
    return (make-check "forbid_unsafe_core" "fail" $t0 $"($missing_forbid | length)/($total) crates/*-core/src/lib.rs missing #![forbid\(unsafe_code\)]" $details)
  }

  make-check "forbid_unsafe_core" "pass" $t0 $"($compliant)/($total) crates/*-core/src/lib.rs declare #![forbid\(unsafe_code\)]; 0 unsafe items across ($core_sources | length) files" $details
}

def check-vein [repo: string, changed_only: bool, strict: bool, git_ctx: record]: nothing -> record {
  let t0 = (date now)
  let vein_bin = (find-tool "vein")
  if ($vein_bin | is-empty) {
    let st = if $strict { "fail" } else { "warn" }
    return (make-check "vein_scan" $st $t0 "vein binary not found on PATH" { tool: "vein", installed: false })
  }

  mut scorecard_args = ["--scorecard" "--json"]
  let use_diff_base = ($changed_only and $git_ctx.has_origin_main)
  if $use_diff_base {
    $scorecard_args = ($scorecard_args | append ["--diff-base" "origin/main"])
  }
  $scorecard_args = ($scorecard_args | append [$repo])

  let res = (^$vein_bin ...$scorecard_args | complete)
  let parsed = (try { $res.stdout | from json } catch { null })
  let valid_json = ($parsed != null) and (($parsed | describe) =~ '^record')

  if ($res.exit_code != 0) or (not $valid_json) {
    return (make-check "vein_scan" "fail" $t0 $"vein --scorecard --json failed \(exit=($res.exit_code), valid_json=($valid_json)\)" {
      tool: $vein_bin
      args: $scorecard_args
      exit_code: $res.exit_code
      valid_json: $valid_json
      stderr: ($res.stderr | str trim)
    })
  }

  let matches = ($parsed | get -o total_matches | default (-1))
  let clusters = ($parsed | get -o total_clusters | default (-1))
  let type_clusters = ($parsed | get -o total_type_clusters | default (-1))
  let line_packing_violations = ($parsed | get -o line_packing_violations | default 0)

  # Fail closed on any structural duplication or line-packing violation (do NOT trust exit code 0 alone).
  if ($matches < 0) or ($matches > 0) or ($line_packing_violations > 0) {
    return (make-check "vein_scan" "fail" $t0 $"vein scorecard failed closed \(matches=($matches), clusters=($clusters), type_clusters=($type_clusters), line_packing_violations=($line_packing_violations)\)" {
      tool: $vein_bin
      diff_base: (if $use_diff_base { "origin/main" } else { null })
      matches: $matches
      clusters: $clusters
      type_clusters: $type_clusters
      line_packing_violations: $line_packing_violations
      next_target: ($parsed | get -o next_target | default null)
    })
  }

  # Also run fail-closed semantic drift detection on origin/main diff when origin/main is available.
  mut drift_details: any = null
  if $git_ctx.has_origin_main {
    let drift_args = ["--find-semantic-drift" "--fail-on-weaker-drift" "--diff-base" "origin/main" "--json" $repo]
    let drift_res = (^$vein_bin ...$drift_args | complete)
    let drift_json = (try { $drift_res.stdout | from json } catch { null })
    let drift_valid = ($drift_json != null) and (($drift_json | describe) =~ '^record')
    let weaker_hi = if $drift_valid { ($drift_json | get -o high_confidence_weaker_count | default 0) } else { -1 }
    let weaker_all = if $drift_valid { ($drift_json | get -o strictly_weaker_count | default 0) } else { -1 }
    $drift_details = {
      exit_code: $drift_res.exit_code
      valid_json: $drift_valid
      high_confidence_weaker_count: $weaker_hi
      strictly_weaker_count: $weaker_all
      finding_count: (if $drift_valid { ($drift_json | get -o finding_count | default 0) } else { -1 })
    }
    if ($drift_res.exit_code != 0) or (not $drift_valid) or ($weaker_hi > 0) or ($weaker_all > 0) {
      return (make-check "vein_scan" "fail" $t0 $"vein --find-semantic-drift --fail-on-weaker-drift failed \(exit=($drift_res.exit_code), high_conf_weaker=($weaker_hi), strictly_weaker=($weaker_all)\)" {
        tool: $vein_bin
        diff_base: "origin/main"
        matches: $matches
        clusters: $clusters
        type_clusters: $type_clusters
        semantic_drift: $drift_details
        stderr: ($drift_res.stderr | str trim)
      })
    }
  }

  make-check "vein_scan" "pass" $t0 $"vein scorecard & semantic drift clean \(matches=($matches), clusters=($clusters), type_clusters=($type_clusters)\)" {
    tool: $vein_bin
    diff_base: (if $use_diff_base { "origin/main" } else { null })
    matches: $matches
    clusters: $clusters
    type_clusters: $type_clusters
    line_packing_violations: $line_packing_violations
    semantic_drift: $drift_details
  }
}

def find-valence-store [repo: string]: nothing -> string {
  let env_store = ($env.VALENCE_STORE? | default "" | str trim)
  if ($env_store | is-not-empty) and ($env_store | path exists) {
    return ($env_store | path expand)
  }
  let home = ($env.HOME? | default "")
  let candidates = [
    ($repo | path join ".valence/proof-cache")
    ($repo | path join ".valence/store")
    (if ($home | is-not-empty) { $home | path join ".cache/valence/proof-cache" } else { "" })
    (if ($home | is-not-empty) { $home | path join ".local/share/valence/proof-cache" } else { "" })
  ]
  for cand in $candidates {
    if ($cand | is-not-empty) and ($cand | path exists) {
      return $cand
    }
  }
  ""
}

def check-valence [repo: string, strict: bool, require_store: bool, git_ctx: record]: nothing -> record {
  let t0 = (date now)
  let valence_bin = (find-tool "valence")
  if ($valence_bin | is-empty) {
    let st = if $strict { "fail" } else { "warn" }
    return (make-check "valence_provenance" $st $t0 "valence binary not found on PATH" { tool: "valence", installed: false })
  }

  let ver_res = (^$valence_bin version | complete)
  if $ver_res.exit_code != 0 {
    return (make-check "valence_provenance" "fail" $t0 $"valence version failed \(exit ($ver_res.exit_code)\)" {
      tool: $valence_bin
      stderr: ($ver_res.stderr | str trim)
    })
  }
  let version = ($ver_res.stdout | str trim)
  let store_path = (find-valence-store $repo)
  let changed_paths = (
    $git_ctx.changed_files
    | each { |p| $repo | path join $p }
    | where { |p| $p | path exists }
  )

  # Never silently pass when no local proof-cache store exists: warn by default, fail under --require-valence-store.
  if ($store_path | is-empty) {
    let st = if $require_store { "fail" } else { "warn" }
    let suffix = if $require_store { "required by --require-valence-store" } else { "diff-impact not verified" }
    return (make-check "valence_provenance" $st $t0 $"($version) has no local proof-cache store configured \(($suffix)\)" {
      tool: $valence_bin
      version: $version
      store: null
      require_valence_store: $require_store
      changed_paths: ($changed_paths | length)
    })
  }

  if ($changed_paths | is-empty) {
    return (make-check "valence_provenance" "pass" $t0 $"($version) store ready at ($store_path) \(0 changed paths in diff\)" {
      tool: $valence_bin
      version: $version
      store: $store_path
      changed_paths: 0
    })
  }

  mut args = ["diff-impact" "--store" $store_path "--json"]
  for p in $changed_paths {
    $args = ($args | append ["--path" $p])
  }
  let imp_res = (^$valence_bin ...$args | complete)
  # Fail closed on ANY non-zero exit code (exit 1 = validation failure/not found, exit 2 = usage/IO error).
  if $imp_res.exit_code != 0 {
    return (make-check "valence_provenance" "fail" $t0 $"valence diff-impact failed \(exit ($imp_res.exit_code)\)" {
      tool: $valence_bin
      version: $version
      store: $store_path
      exit_code: $imp_res.exit_code
      changed_paths: ($changed_paths | length)
      stdout: ($imp_res.stdout | str trim)
      stderr: ($imp_res.stderr | str trim)
    })
  }

  let parsed = (try { $imp_res.stdout | from json } catch { null })
  if $parsed == null {
    return (make-check "valence_provenance" "fail" $t0 "valence diff-impact exited 0 but emitted invalid JSON" {
      tool: $valence_bin
      version: $version
      store: $store_path
      changed_paths: ($changed_paths | length)
      stdout: ($imp_res.stdout | str trim)
    })
  }

  make-check "valence_provenance" "pass" $t0 $"($version) diff-impact verified against ($store_path) \(($changed_paths | length) changed path\(s\)\)" {
    tool: $valence_bin
    version: $version
    store: $store_path
    changed_paths: ($changed_paths | length)
    diff_impact: $parsed
  }
}

def check-lattice-workflows [repo: string, strict: bool]: nothing -> record {
  let t0 = (date now)
  let lattice_bin = (find-tool "lattice")
  if ($lattice_bin | is-empty) {
    let st = if $strict { "fail" } else { "warn" }
    return (make-check "lattice_workflow_lint" $st $t0 "lattice binary not found on PATH" { tool: "lattice", installed: false })
  }

  let wf_pattern = ($repo | path join "workflows/*.ncl")
  let workflows = (try { glob $wf_pattern | sort } catch { [] })
  if ($workflows | is-empty) {
    return (make-check "lattice_workflow_lint" "pass" $t0 "0 workflow .ncl files found under workflows/" {
      tool: $lattice_bin
      workflows_checked: 0
    })
  }

  mut results = []
  mut failed = []
  mut total_warnings = 0

  for wf in $workflows {
    let rel = ($wf | path relative-to $repo)
    let res = (^$lattice_bin lint --json $wf | complete)
    let parsed = (try { $res.stdout | from json } catch { null })
    let passed = if $parsed != null {
      ($res.exit_code == 0) and (($parsed | get -o passed | default false) == true) and (($parsed | get -o fatal_count | default 1) == 0)
    } else {
      false
    }
    let warn_count = if $parsed != null { ($parsed | get -o warning_count | default 0) } else { 0 }
    let fatal_count = if $parsed != null { ($parsed | get -o fatal_count | default 1) } else { 1 }
    $total_warnings = $total_warnings + $warn_count

    let row = {
      path: $rel
      passed: $passed
      fatal_count: $fatal_count
      warning_count: $warn_count
    }
    $results = ($results | append $row)
    if not $passed {
      $failed = ($failed | append ($row | merge { stderr: ($res.stderr | str trim) }))
    }
  }

  if ($failed | is-not-empty) {
    return (make-check "lattice_workflow_lint" "fail" $t0 $"($failed | length)/($workflows | length) Lattice workflow\(s\) failed lint" {
      tool: $lattice_bin
      workflows_checked: ($workflows | length)
      total_warnings: $total_warnings
      failed: $failed
    })
  }

  make-check "lattice_workflow_lint" "pass" $t0 $"($workflows | length)/($workflows | length) Lattice workflow\(s\) passed lint \(0 fatal, ($total_warnings) advisory warning\(s\)\)" {
    tool: $lattice_bin
    workflows_checked: ($workflows | length)
    total_warnings: $total_warnings
    workflows: $results
  }
}

def check-chaoscontrol-receipts [repo: string]: nothing -> record {
  let t0 = (date now)
  let pattern = ($repo | path join "**/*chaoscontrol*.json")
  let candidates = (
    try { glob $pattern } catch { [] }
    | where { |p| (not ($p | str contains "/target/")) and (not ($p | str contains "/.git/")) }
    | sort
  )

  if ($candidates | is-empty) {
    return (make-check "chaoscontrol_receipts" "pass" $t0 "0 chaoscontrol JSON workload/receipt files present (no malformed receipts)" {
      files_checked: 0
      valid: []
      invalid: []
    })
  }

  mut valid = []
  mut invalid = []
  for file_path in $candidates {
    let rel = ($file_path | path relative-to $repo)
    let parsed = (try { open --raw $file_path | from json } catch { null })
    if ($parsed == null) or (($parsed | describe) !~ '^record') {
      $invalid = ($invalid | append { path: $rel, reason: "invalid JSON or top-level value is not a JSON object" })
    } else {
      $valid = ($valid | append { path: $rel, schema: ($parsed | get -o schema | default null) })
    }
  }

  if ($invalid | is-not-empty) {
    return (make-check "chaoscontrol_receipts" "fail" $t0 $"($invalid | length)/($candidates | length) chaoscontrol JSON file\(s\) invalid" {
      files_checked: ($candidates | length)
      valid: $valid
      invalid: $invalid
    })
  }

  make-check "chaoscontrol_receipts" "pass" $t0 $"($valid | length)/($candidates | length) chaoscontrol JSON file\(s\) valid" {
    files_checked: ($candidates | length)
    valid: $valid
    invalid: []
  }
}

def main [
  --repo: string = "."        # Path to Mantle repository root
  --json                      # Emit machine-readable JSON (schema: mantle.stack-gate.v1)
  --strict                    # Fail if any optional shift-left tool (vein, valence, lattice) is missing
  --require-valence-store     # Fail (instead of warn) if no local Valence proof-cache store exists
  --changed-only: any = true  # Scope rustfmt/vein checks to git diff origin/main...HEAD (default: true)
]: nothing -> nothing {
  let t_total = (date now)
  let root = ($repo | path expand)
  if not ($root | path exists) {
    error make { msg: $"--repo path does not exist: ($root)" }
  }
  let is_changed_only = (parse-bool $changed_only "--changed-only")
  let git_ctx = (collect-changed-files $root)

  let checks = [
    (check-rustfmt $root $is_changed_only $git_ctx)
    (check-zero-python-posix $root $is_changed_only $git_ctx)
    (check-forbid-unsafe-core $root $is_changed_only $git_ctx)
    (check-vein $root $is_changed_only $strict $git_ctx)
    (check-valence $root $strict $require_valence_store $git_ctx)
    (check-lattice-workflows $root $strict)
    (check-chaoscontrol-receipts $root)
  ]

  let fail_count = ($checks | where status == "fail" | length)
  let warn_count = ($checks | where status == "warn" | length)
  let pass_count = ($checks | where status == "pass" | length)
  let passed = ($fail_count == 0)
  let verdict = if $passed { "PASS" } else { "FAIL" }

  let report = {
    schema: $SCHEMA
    verdict: $verdict
    passed: $passed
    repo: $root
    changed_only: $is_changed_only
    strict: $strict
    require_valence_store: $require_valence_store
    elapsed_ms: (elapsed-ms $t_total)
    summary: {
      total: ($checks | length)
      pass: $pass_count
      warn: $warn_count
      fail: $fail_count
    }
    checks: $checks
  }

  if $json {
    print ($report | to json)
  } else {
    print $"=== Mantle Shift-Left Stack Gate \(changed_only=($is_changed_only), strict=($strict), require_valence_store=($require_valence_store)\) ==="
    for c in $checks {
      let badge = ($c.status | str uppercase | fill -a left -w 4)
      print $"  [($badge)] ($c.name | fill -a left -w 26) ($c.elapsed_ms) ms  ($c.summary)"
    }
    print $"VERDICT: ($verdict) \(pass=($pass_count), warn=($warn_count), fail=($fail_count), total=($report.elapsed_ms) ms\)"
  }

  if not $passed {
    exit 1
  }
}
