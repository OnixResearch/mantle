#!/usr/bin/env nu
# Pure Nushell wrapper for Cargo builds with automatic Mantle polyglot compile-cache
# dogfooding (`mantle-rustc-wrapper`, `mantle-gocache-prog`, `mantle-cc-driver`,
# async shared-CAS publish, `fewest-held` compile-slot fairness, and `chunk_affinity`)
# plus optional ephemeral `/tmp/mantle-dogfood-<pid>` target directory hygiene.
#
# Usage:
#   nu scripts/mantle-dogfood-cargo.nu --status --json
#   nu scripts/mantle-dogfood-cargo.nu --dry-run -- check
#   nu scripts/mantle-dogfood-cargo.nu --ephemeral-target -- test -p crunch-rust-cache-core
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

def is-writable-dir [p: string]: nothing -> bool {
  try {
    if not ($p | path exists) or (($p | path type) != "dir") {
      return false
    }
    let probe = ($p | path join $".mantle-gocache-probe-($nu.pid)")
    "" | save -f $probe
    rm -f $probe
    true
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

def discover-socket []: nothing -> any {
  let env_sock = ($env.KILN_MANTLE_RUST_CACHE_SOCKET? | default "")
  if ($env_sock | is-not-empty) {
    return (if (is-socket $env_sock) { $env_sock } else { null })
  }
  let default_sock = "/run/mantle-rust-cache/daemon.sock"
  if (is-socket $default_sock) {
    $default_sock
  } else {
    null
  }
}

def discover-policy []: nothing -> any {
  let env_policy = ($env.MANTLE_RUST_CACHE_POLICY? | default "")
  if ($env_policy | is-not-empty) {
    return (if (is-readable-file $env_policy) { $env_policy } else { null })
  }
  for cand in ["/etc/mantle/rust-cache-policy.json", "/etc/kiln/mantle-rust-cache-policy.json"] {
    if (is-readable-file $cand) {
      return $cand
    }
  }
  null
}

def resolve-gocache-dir []: nothing -> any {
  let env_dir = ($env.MANTLE_GOCACHE_DIR? | default "")
  if ($env_dir | is-not-empty) {
    return $env_dir
  }
  if (is-writable-dir "/var/cache/mantle-gocache") {
    return "/var/cache/mantle-gocache"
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

def detect-wiring [ephemeral_target: bool]: nothing -> record {
  let rustc_wrapper = (discover-bin "mantle-rustc-wrapper" ($env.MANTLE_RUSTC_WRAPPER_BIN? | default ""))
  let gocache_prog = (discover-bin "mantle-gocache-prog" ($env.GOCACHEPROG? | default ""))
  let cc_driver = (discover-bin "mantle-cc-driver" ($env.MANTLE_CC_DRIVER_BIN? | default ""))
  let daemon_socket = (discover-socket)
  let policy_file = (discover-policy)

  mut missing = []
  if $rustc_wrapper == null {
    $missing = ($missing | append "mantle-rustc-wrapper")
  }
  if $daemon_socket == null {
    $missing = ($missing | append "daemon-socket")
  }
  if $policy_file == null {
    $missing = ($missing | append "policy-file")
  }

  let dogfood_active = ($missing | is-empty)
  let fairness = ($env.MANTLE_COMPILE_SLOT_FAIRNESS? | default "fewest-held")
  let async_publish = ($env.MANTLE_RUST_CACHE_ASYNC_SHARED_PUBLISH? | default "1")
  let chunk_affinity = ($env.MANTLE_CHUNK_AFFINITY_ENABLED? | default "1")
  let ephemeral_dir = if $ephemeral_target { $"/tmp/mantle-dogfood-($nu.pid)" } else { null }

  mut env_exports = {}
  if $dogfood_active {
    $env_exports = ($env_exports | merge {
      RUSTC_WRAPPER: $rustc_wrapper
      MANTLE_RUST_CACHE_POLICY: $policy_file
      KILN_MANTLE_RUST_CACHE_SOCKET: $daemon_socket
      MANTLE_CC_CACHE_SOCKET: ($env.MANTLE_CC_CACHE_SOCKET? | default $daemon_socket)
      CARGO_INCREMENTAL: "0"
      MANTLE_RUST_CACHE_ASYNC_SHARED_PUBLISH: $async_publish
      MANTLE_COMPILE_SLOT_FAIRNESS: $fairness
      MANTLE_CHUNK_AFFINITY_ENABLED: $chunk_affinity
    })
    if $gocache_prog != null {
      $env_exports = ($env_exports | merge { GOCACHEPROG: $gocache_prog })
      let gocache_dir = (resolve-gocache-dir)
      if $gocache_dir != null {
        $env_exports = ($env_exports | merge { MANTLE_GOCACHE_DIR: $gocache_dir })
      }
    }
  } else {
    if $daemon_socket != null {
      $env_exports = ($env_exports | merge {
        MANTLE_CC_CACHE_SOCKET: ($env.MANTLE_CC_CACHE_SOCKET? | default $daemon_socket)
      })
    }
    if $gocache_prog != null {
      $env_exports = ($env_exports | merge { GOCACHEPROG: $gocache_prog })
      let gocache_dir = (resolve-gocache-dir)
      if $gocache_dir != null {
        $env_exports = ($env_exports | merge { MANTLE_GOCACHE_DIR: $gocache_dir })
      }
    }
  }

  if $ephemeral_dir != null {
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

# Run `cargo` with automatic Mantle compile-cache dogfooding and fail-open hygiene.
def --wrapped main [
  --dry-run            # Print resolved wiring and cargo command without invoking cargo
  --status             # Inspect detected Mantle compile-cache wiring without invoking cargo
  --json               # Emit machine-readable JSON for --status or --dry-run
  --ephemeral-target   # Isolate CARGO_TARGET_DIR under /tmp/mantle-dogfood-<pid> and clean up on exit
  ...cargo_args: string
] {
  let clean_args = if ($cargo_args | is-not-empty) and ($cargo_args.0 == "--") {
    $cargo_args | skip 1
  } else {
    $cargo_args
  }

  let wiring = (detect-wiring $ephemeral_target)

  if $status {
    if $json {
      print ($wiring | to json)
    } else {
      let summary = $"mantle-dogfood-cargo: mode=($wiring.mode) rustc_wrapper=($wiring.detected.rustc_wrapper | default 'absent') gocache_prog=($wiring.detected.gocache_prog | default 'absent') cc_driver=($wiring.detected.cc_driver | default 'absent') socket=($wiring.detected.daemon_socket | default 'absent') policy=($wiring.detected.policy_file | default 'absent')"
      print $summary
    }
    return
  }

  if $dry_run {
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

  if not $wiring.dogfood_active {
    let reasons = ($wiring.missing | str join ", ")
    print -e $"mantle-dogfood-cargo: fail-open \(missing: ($reasons)\) — running cargo without RUSTC_WRAPPER"
  }

  let ephemeral_dir = $wiring.ephemeral_target_dir
  if $ephemeral_target and ($ephemeral_dir != null) {
    mkdir $ephemeral_dir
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
