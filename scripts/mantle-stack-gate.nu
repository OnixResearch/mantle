#!/usr/bin/env nu
# Pure-Nushell shift-left stack quality merge gate for Mantle.
#
# Runs fast, runnable OnixResearch quality checks with zero Python and zero POSIX shell:
#   1. rustfmt --edition 2024 --check (changed .rs files or crates/crunch-*-core/src/*.rs)
#   2. Zero-Python / zero-POSIX enforcement on newly added files under scripts/
#   3. #![forbid(unsafe_code)] & zero-unsafe invariant check on crates/*-core/src/lib.rs
#   4. vein structural similarity / subtractive scorecard check
#   5. valence provenance / diff-impact readiness check
#   6. lattice lint --json on workflow .ncl files under workflows/
#   7. ChaosControl workload / receipt JSON integrity check
#
# Zero Python, zero Bash/POSIX coreutils.

const SCHEMA = "mantle.stack-gate.v1"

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

  let targets = if $changed_only and $git_ctx.has_origin_main {
    $git_ctx.changed_files
    | where { |p| $p | str ends-with ".rs" }
    | each { |p| $repo | path join $p }
    | where { |p| $p | path exists }
  } else {
    let pattern = ($repo | path join "crates/crunch-*-core/src/*.rs")
    try { glob $pattern | sort } catch { [] }
  }

  if ($targets | is-empty) {
    let scope_msg = if $changed_only { "0 changed .rs files (skipped)" } else { "0 matching .rs files" }
    return (make-check "rustfmt" "pass" $t0 $scope_msg {
      changed_only: $changed_only
      files_checked: 0
    })
  }

  let res = (^$rustfmt_bin --edition 2024 --check ...$targets | complete)
  if $res.exit_code == 0 {
    return (make-check "rustfmt" "pass" $t0 $"($targets | length) .rs file\(s\) formatted cleanly \(edition 2024\)" {
      changed_only: $changed_only
      files_checked: ($targets | length)
    })
  }

  let diff_lines = ($res.stdout | lines | where { |l| $l | str starts-with "Diff in " } | first 10)
  make-check "rustfmt" "fail" $t0 $"rustfmt --edition 2024 --check failed across ($targets | length) file\(s\)" {
    changed_only: $changed_only
    files_checked: ($targets | length)
    diff_headers: $diff_lines
    stderr: ($res.stderr | str trim)
  }
}

def check-zero-python-posix [repo: string, git_ctx: record]: nothing -> record {
  let t0 = (date now)
  let added = $git_ctx.added_scripts
  mut violations = []

  for rel in $added {
    let abs = ($repo | path join $rel)
    if not ($abs | path exists) {
      continue
    }
    let ext = ($rel | path parse | get -o extension | default "" | str lowercase)
    if $ext in ["py", "sh", "bash", "zsh", "ksh"] {
      $violations = ($violations | append {
        path: $rel
        reason: $"forbidden script extension .($ext); use Nushell \(.nu\) or Rust"
      })
      continue
    }
    let first_line = (try { open --raw $abs | lines | get -o 0 | default "" | str trim } catch { "" })
    if ($first_line | str starts-with "#!") {
      if ($first_line =~ '(?i)(python[0-9.]*|/bin/(ba|da|z|k)?sh\b|env\s+(ba|da|z|k)?sh\b)') {
        $violations = ($violations | append {
          path: $rel
          reason: $"forbidden shebang '($first_line)'; use '#!/usr/bin/env nu'"
        })
      }
    }
  }

  if ($violations | is-empty) {
    return (make-check "zero_python_posix_scripts" "pass" $t0 $"($added | length) newly added script\(s\) under scripts/; 0 Python/POSIX violations" {
      added_scripts_checked: ($added | length)
      violations: []
    })
  }

  make-check "zero_python_posix_scripts" "fail" $t0 $"($violations | length) newly added Python/POSIX script violation\(s\) under scripts/" {
    added_scripts_checked: ($added | length)
    violations: $violations
  }
}

def check-forbid-unsafe-core [repo: string, changed_only: bool, git_ctx: record]: nothing -> record {
  let t0 = (date now)
  let lib_pattern = ($repo | path join "crates/*-core/src/lib.rs")
  let core_libs = (try { glob $lib_pattern | sort } catch { [] })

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

  # Scan all crates/*-core/src/**/*.rs for actual unsafe blocks/items (ignoring comment lines).
  let src_pattern = ($repo | path join "crates/*-core/src/**/*.rs")
  let core_sources = (try { glob $src_pattern | sort } catch { [] })
  mut unsafe_hits = []
  for src_path in $core_sources {
    let rel = ($src_path | path relative-to $repo)
    let raw = (try { open --raw $src_path } catch { "" })
    if not ($raw | str contains "unsafe") {
      continue
    }
    for row in ($raw | lines | enumerate) {
      let trimmed = ($row.item | str trim)
      if ($trimmed | str starts-with "//") or ($trimmed | str starts-with "/*") or ($trimmed | str starts-with "*") {
        continue
      }
      if ($trimmed =~ '\bunsafe\s*(\{|fn\b|impl\b|trait\b|extern\b)') {
        $unsafe_hits = ($unsafe_hits | append {
          path: $rel
          line: ($row.index + 1)
          text: $trimmed
        })
      }
    }
  }

  let total = ($core_libs | length)
  let compliant = ($total - ($missing_forbid | length))
  let details = {
    total_core_crates: $total
    compliant_core_crates: $compliant
    missing_forbid: $missing_forbid
    changed_missing_forbid: $changed_missing
    actual_unsafe_hits: $unsafe_hits
    changed_only: $changed_only
  }

  if ($unsafe_hits | is-not-empty) {
    return (make-check "forbid_unsafe_core" "fail" $t0 $"found ($unsafe_hits | length) actual unsafe item\(s\) inside crates/*-core/src/" $details)
  }

  if ($missing_forbid | is-empty) {
    return (make-check "forbid_unsafe_core" "pass" $t0 $"($compliant)/($total) crates/*-core/src/lib.rs declare #![forbid\(unsafe_code\)]; 0 unsafe items" $details)
  }

  if $changed_only and $git_ctx.has_origin_main {
    if ($changed_missing | is-not-empty) {
      return (make-check "forbid_unsafe_core" "fail" $t0 $"($changed_missing | length) changed core crate\(s\) missing #![forbid\(unsafe_code\)]" $details)
    }
    return (make-check "forbid_unsafe_core" "warn" $t0 $"($compliant)/($total) core crates declare #![forbid\(unsafe_code\)] \(0 actual unsafe; ($missing_forbid | length) pre-existing crate missing attribute outside diff\)" $details)
  }

  make-check "forbid_unsafe_core" "fail" $t0 $"($missing_forbid | length)/($total) crates/*-core/src/lib.rs missing #![forbid\(unsafe_code\)]" $details
}

def check-vein [repo: string, changed_only: bool, strict: bool, git_ctx: record]: nothing -> record {
  let t0 = (date now)
  let vein_bin = (find-tool "vein")
  if ($vein_bin | is-empty) {
    let st = if $strict { "fail" } else { "warn" }
    return (make-check "vein_scan" $st $t0 "vein binary not found on PATH" { tool: "vein", installed: false })
  }

  mut args = ["--scorecard"]
  if $changed_only and $git_ctx.has_origin_main {
    $args = ($args | append ["--diff-base" "origin/main"])
  }
  $args = ($args | append [$repo])

  let res = (^$vein_bin ...$args | complete)
  let combined = $"($res.stdout)\n($res.stderr)"
  let m_matches = ($combined | parse -r 'matches=(?<matches>[0-9]+)\s+clusters=(?<clusters>[0-9]+)\s+type_clusters=(?<type_clusters>[0-9]+)')
  let matches = if ($m_matches | is-not-empty) { ($m_matches.0.matches | into int) } else { null }
  let clusters = if ($m_matches | is-not-empty) { ($m_matches.0.clusters | into int) } else { null }
  let type_clusters = if ($m_matches | is-not-empty) { ($m_matches.0.type_clusters | into int) } else { null }

  if $res.exit_code != 0 {
    return (make-check "vein_scan" "fail" $t0 $"vein --scorecard exited with code ($res.exit_code)" {
      tool: $vein_bin
      args: $args
      exit_code: $res.exit_code
      stderr: ($res.stderr | str trim)
    })
  }

  make-check "vein_scan" "pass" $t0 $"vein scorecard clean \(matches=($matches | default '?'), clusters=($clusters | default '?'), type_clusters=($type_clusters | default '?')\)" {
    tool: $vein_bin
    diff_base: (if $changed_only and $git_ctx.has_origin_main { "origin/main" } else { null })
    matches: $matches
    clusters: $clusters
    type_clusters: $type_clusters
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

def check-valence [repo: string, strict: bool, git_ctx: record]: nothing -> record {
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

  if ($store_path | is-not-empty) and ($changed_paths | is-not-empty) {
    mut args = ["diff-impact" "--store" $store_path "--json"]
    for p in $changed_paths {
      $args = ($args | append ["--path" $p])
    }
    let imp_res = (^$valence_bin ...$args | complete)
    if $imp_res.exit_code == 2 {
      return (make-check "valence_provenance" "fail" $t0 $"valence diff-impact failed \(exit 2\)" {
        tool: $valence_bin
        version: $version
        store: $store_path
        stderr: ($imp_res.stderr | str trim)
      })
    }
    let parsed = (try { $imp_res.stdout | from json } catch { null })
    return (make-check "valence_provenance" "pass" $t0 $"($version) diff-impact verified against ($store_path) \(($changed_paths | length) changed path\(s\)\)" {
      tool: $valence_bin
      version: $version
      store: $store_path
      changed_paths: ($changed_paths | length)
      diff_impact: $parsed
    })
  }

  make-check "valence_provenance" "pass" $t0 $"($version) ready \(no local proof-cache store configured; diff-impact skipped\)" {
    tool: $valence_bin
    version: $version
    store: (if ($store_path | is-not-empty) { $store_path } else { null })
    changed_paths: ($changed_paths | length)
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
  --changed-only: any = true  # Scope rustfmt/unsafe checks to git diff origin/main...HEAD (default: true)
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
    (check-zero-python-posix $root $git_ctx)
    (check-forbid-unsafe-core $root $is_changed_only $git_ctx)
    (check-vein $root $is_changed_only $strict $git_ctx)
    (check-valence $root $strict $git_ctx)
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
    print $"=== Mantle Shift-Left Stack Gate \(changed_only=($is_changed_only), strict=($strict)\) ==="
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
