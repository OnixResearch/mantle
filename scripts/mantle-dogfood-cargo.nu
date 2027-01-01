#!/usr/bin/env nu
# Pure Nushell wrapper for Cargo builds with automatic Mantle compile-cache
# dogfooding (`mantle-rustc-wrapper` gated on `socket_path` from
# `MANTLE_RUST_CACHE_POLICY` JSON, plus per-UID `mantle-gocache-prog`)
# and private random-nonce ephemeral target directory hygiene.
#
# Usage:
#   nu scripts/mantle-dogfood-cargo.nu --status --json
#   nu scripts/mantle-dogfood-cargo.nu --dry-run -- check
#   nu scripts/mantle-dogfood-cargo.nu --ephemeral-target -- test -p crunch-rust-cache-core
#   nu scripts/mantle-dogfood-cargo.nu nextest run --status
#   nu scripts/mantle-dogfood-cargo.nu -- build --release

def is-executable [p: string]: nothing -> bool {
  try {
    if not ($p | path exists) {
      return false
    }
    let resolved = ($p | path expand)
    if (($resolved | path type) != "file") {
      return false
    }
    let mode = (ls -D -l $resolved | get 0.mode)
    ($mode | str contains "x")
  } catch {
    false
  }
}

def is-readable-file [p: string]: nothing -> bool {
  try {
    if not ($p | path exists) {
      return false
    }
    let resolved = ($p | path expand)
    if (($resolved | path type) != "file") {
      return false
    }
    open --raw $resolved | ignore
    true
  } catch {
    false
  }
}

def is-socket [p: string]: nothing -> bool {
  try {
    ($p | path type) == "socket"
  } catch {
    false
  }
}

def discover-bin [name: string, env_override?: string]: nothing -> any {
  let home = ($env.HOME? | default "")
  mut candidates = []
  if ($env_override != null) and ($env_override | is-not-empty) {
    $candidates = ($candidates | append $env_override)
  }
  if ($home | is-not-empty) {
    $candidates = ($candidates | append ($home | path join ".local" "bin" $name))
  }
  $candidates = ($candidates | append $"/run/current-system/sw/bin/($name)")

  let from_path = (try {
    let found = (which $name | where type == "external")
    if ($found | is-not-empty) {
      $found | get 0.path
    } else {
      null
    }
  } catch {
    null
  })
  if ($from_path != null) and ($from_path | is-not-empty) {
    $candidates = ($candidates | append $from_path)
  }

  for cand in ($candidates | uniq) {
    if (is-executable $cand) {
      return $cand
    }
  }
  null
}

def discover-policy []: nothing -> any {
  if ("MANTLE_RUST_CACHE_POLICY" in $env) {
    let env_policy = ($env.MANTLE_RUST_CACHE_POLICY | default "")
    if ($env_policy | is-empty) {
      return null
    }
    return (if (is-readable-file $env_policy) { $env_policy } else { null })
  }
  for cand in ["/etc/mantle/rust-cache-policy.json", "/etc/kiln/mantle-rust-cache-policy.json"] {
    if (is-readable-file $cand) {
      return $cand
    }
  }
  null
}

# Read `socket_path` directly from the active `MANTLE_RUST_CACHE_POLICY` JSON so
# readiness matches `mantle-rustc-wrapper` 100% (never reading dead env vars).
def discover-policy-socket [policy_file: any]: nothing -> any {
  if $policy_file == null {
    return null
  }
  try {
    let doc = (open --raw $policy_file | from json)
    let sock = ($doc.socket_path? | default "")
    if ($sock | is-not-empty) and (is-socket $sock) {
      $sock
    } else {
      null
    }
  } catch {
    null
  }
}

# Resolve per-UID `MANTLE_GOCACHE_DIR` (`DiskGoCacheBackend` requires a private
# 0700 directory owned by the calling UID and fails closed on shared 0775 dirs).
def resolve-gocache-dir []: nothing -> any {
  if ("MANTLE_GOCACHE_DIR" in $env) {
    let env_dir = ($env.MANTLE_GOCACHE_DIR | default "")
    return (if ($env_dir | is-not-empty) { $env_dir } else { null })
  }
  let xdg = ($env.XDG_CACHE_HOME? | default "")
  if ($xdg | is-not-empty) {
    return ($xdg | path join "mantle" "gocache")
  }
  let home = ($env.HOME? | default "")
  if ($home | is-not-empty) {
    return ($home | path join ".cache" "mantle" "gocache")
  }
  null
}

def resolve-ephemeral-base []: nothing -> string {
  let xdg_runtime = ($env.XDG_RUNTIME_DIR? | default "")
  if ($xdg_runtime | is-not-empty) {
    let ok = (try {
      let resolved = ($xdg_runtime | path expand)
      ($resolved | path exists) and (($resolved | path type) == "dir") and ((ls -D -l $resolved | get 0.mode) == "rwx------")
    } catch {
      false
    })
    if $ok {
      return ($xdg_runtime | path expand)
    }
  }
  "/tmp"
}

def preview-ephemeral-dir []: nothing -> string {
  let base = (resolve-ephemeral-base)
  let nonce = (random chars --length 12)
  ($base | path join $"mantle-dogfood-($nonce)")
}

def create-ephemeral-dir []: nothing -> string {
  let base = (resolve-ephemeral-base)
  let dir = (mktemp -d --tmpdir-path $base "mantle-dogfood-XXXXXXXXXXXX")
  let mode = (ls -D -l $dir | get 0.mode)
  if $mode != "rwx------" {
    try { rm -rf $dir } catch {}
    error make { msg: $"ephemeral target dir ($dir) has unsafe permissions ($mode), expected rwx------" }
  }
  $dir
}

def detect-wiring [ephemeral_target: bool, ephemeral_dir: any]: nothing -> record {
  let rustc_wrapper_disabled = (("RUSTC_WRAPPER" in $env) and (($env.RUSTC_WRAPPER | default "") | is-empty))
  let rustc_wrapper = if $rustc_wrapper_disabled {
    null
  } else {
    discover-bin "mantle-rustc-wrapper" ($env.MANTLE_RUSTC_WRAPPER_BIN? | default "")
  }

  let gocache_explicit = ("GOCACHEPROG" in $env)
  let gocache_disabled = ($gocache_explicit and (($env.GOCACHEPROG | default "") | is-empty))
  let gocache_prog = if $gocache_disabled {
    null
  } else if $gocache_explicit {
    let explicit_val = ($env.GOCACHEPROG | default "")
    if (is-executable $explicit_val) { $explicit_val } else { null }
  } else {
    discover-bin "mantle-gocache-prog" ""
  }

  let cc_driver = (discover-bin "mantle-cc-driver" ($env.MANTLE_CC_DRIVER_BIN? | default ""))
  let policy_file = (discover-policy)
  let daemon_socket = (discover-policy-socket $policy_file)

  mut missing = []
  if $rustc_wrapper == null {
    $missing = ($missing | append (if $rustc_wrapper_disabled { "rustc-wrapper-disabled" } else { "mantle-rustc-wrapper" }))
  }
  if $policy_file == null {
    $missing = ($missing | append "policy-file")
  }
  if $daemon_socket == null {
    $missing = ($missing | append "daemon-socket")
  }

  let dogfood_active = ($missing | is-empty)

  mut env_exports = {}
  if $dogfood_active {
    $env_exports = ($env_exports | merge {
      RUSTC_WRAPPER: $rustc_wrapper
      MANTLE_RUST_CACHE_POLICY: $policy_file
      CARGO_INCREMENTAL: "0"
    })
    if (not $gocache_disabled) and ($gocache_prog != null) {
      $env_exports = ($env_exports | merge { GOCACHEPROG: $gocache_prog })
      let gocache_dir = (resolve-gocache-dir)
      if $gocache_dir != null {
        $env_exports = ($env_exports | merge { MANTLE_GOCACHE_DIR: $gocache_dir })
      }
    }
  }

  if $ephemeral_target and ($ephemeral_dir != null) {
    $env_exports = ($env_exports | merge {
      CARGO_TARGET_DIR: $ephemeral_dir
      CARGO_INCREMENTAL: "0"
      TMPDIR: "/tmp"
    })
  }

  {
    schema: "mantle.dogfood-cargo.v1"
    dogfood_active: $dogfood_active
    mode: (if $dogfood_active { "dogfood" } else { "fail-open" })
    detected: {
      rustc_wrapper: $rustc_wrapper
      gocache_prog: $gocache_prog
      cc_driver: $cc_driver
      daemon_socket: $daemon_socket
      policy_file: $policy_file
    }
    missing: $missing
    ephemeral_target: $ephemeral_target
    ephemeral_target_dir: $ephemeral_dir
    env_exports: $env_exports
  }
}

# Parse wrapper flags strictly before the first non-wrapper token (cargo
# subcommand or `--`) so downstream cargo flags like `nextest run --status`
# or `build --help` are forwarded verbatim without hijacking.
def parse-wrapper-args [raw_args: list<string>]: nothing -> record {
  mut dry_run = false
  mut status = false
  mut json = false
  mut ephemeral_target = false
  mut show_help = false
  mut idx = 0
  let total = ($raw_args | length)

  while $idx < $total {
    let tok = ($raw_args | get $idx)
    if $tok == "--" {
      $idx = $idx + 1
      break
    } else if $tok == "--dry-run" {
      $dry_run = true
      $idx = $idx + 1
    } else if $tok == "--status" {
      $status = true
      $idx = $idx + 1
    } else if $tok == "--json" {
      $json = true
      $idx = $idx + 1
    } else if $tok == "--ephemeral-target" {
      $ephemeral_target = true
      $idx = $idx + 1
    } else if ($tok == "--help") or ($tok == "-h") {
      $show_help = true
      $idx = $idx + 1
    } else {
      break
    }
  }

  {
    dry_run: $dry_run
    status: $status
    json: $json
    ephemeral_target: $ephemeral_target
    show_help: $show_help
    cargo_args: ($raw_args | skip $idx)
  }
}

def print-usage []: nothing -> nothing {
  print "Usage: nu scripts/mantle-dogfood-cargo.nu [WRAPPER_FLAGS] [--] <CARGO_ARGS...>"
  print ""
  print "Wrapper flags (recognized ONLY before the first cargo argument or `--`):"
  print "  --status            Inspect detected Mantle compile-cache wiring without invoking cargo"
  print "  --dry-run           Print resolved wiring and cargo command without invoking cargo"
  print "  --json              Emit machine-readable JSON for --status or --dry-run"
  print "  --ephemeral-target  Isolate CARGO_TARGET_DIR in a private 0700 random-nonce dir and clean up on exit"
  print "  -h, --help          Show this help message"
}

# Run `cargo` with automatic Mantle compile-cache dogfooding and fail-open hygiene.
def --wrapped main [...raw_args: string] {
  let parsed = (parse-wrapper-args $raw_args)

  if $parsed.show_help {
    print-usage
    return
  }

  let dry_run = $parsed.dry_run
  let status = $parsed.status
  let json = $parsed.json
  let ephemeral_target = $parsed.ephemeral_target
  let clean_args = $parsed.cargo_args

  if $status or $dry_run {
    let preview_dir = if $ephemeral_target { (preview-ephemeral-dir) } else { null }
    let wiring = (detect-wiring $ephemeral_target $preview_dir)

    if $status {
      if $json {
        print ($wiring | to json)
      } else {
        let summary = $"mantle-dogfood-cargo: mode=($wiring.mode) rustc_wrapper=($wiring.detected.rustc_wrapper | default 'absent') gocache_prog=($wiring.detected.gocache_prog | default 'absent') cc_driver=($wiring.detected.cc_driver | default 'absent') socket=($wiring.detected.daemon_socket | default 'absent') policy=($wiring.detected.policy_file | default 'absent')"
        print $summary
      }
      return
    }

    let plan = ($wiring | merge {
      dry_run: true
      command: (["cargo"] | append $clean_args)
    })
    if $json {
      print ($plan | to json)
    } else {
      let cmd_str = ($plan.command | str join " ")
      if $wiring.dogfood_active {
        print $"mantle-dogfood-cargo [dry-run]: mode=dogfood cmd='($cmd_str)'"
      } else {
        let reasons = ($wiring.missing | str join ", ")
        print $"mantle-dogfood-cargo [dry-run]: mode=fail-open \(missing: ($reasons)\) cmd='($cmd_str)'"
      }
      for entry in ($wiring.env_exports | transpose key value) {
        print $"  ($entry.key)=($entry.value)"
      }
    }
    return
  }

  let ephemeral_dir = if $ephemeral_target { (create-ephemeral-dir) } else { null }
  let wiring = (detect-wiring $ephemeral_target $ephemeral_dir)

  if not $wiring.dogfood_active {
    let reasons = ($wiring.missing | str join ", ")
    print -e $"mantle-dogfood-cargo: fail-open \(missing: ($reasons)\) — running cargo without RUSTC_WRAPPER"
  }

  let exit_code = (try {
    with-env $wiring.env_exports {
      if $wiring.dogfood_active {
        ^cargo ...$clean_args
      } else {
        hide-env -i RUSTC_WRAPPER
        ^cargo ...$clean_args
      }
    }
    ($env.LAST_EXIT_CODE? | default 0)
  } catch {
    let code = ($env.LAST_EXIT_CODE? | default 1)
    if $code == 0 { 1 } else { $code }
  })

  if $ephemeral_target and ($ephemeral_dir != null) {
    try {
      if ($ephemeral_dir | path exists) {
        rm -rf $ephemeral_dir
      }
    } catch { |err|
      print -e $"mantle-dogfood-cargo: warning: failed to clean ephemeral target ($ephemeral_dir): ($err.msg)"
    }
  }

  if $exit_code != 0 {
    exit $exit_code
  }
}
