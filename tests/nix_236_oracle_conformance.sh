#!/usr/bin/env bash
# Real two-way live differential conformance suite between upstream Nix (2.36.0)
# and Mantle binary-cache / NAR / devShell compatibility surfaces.
#
# Self-contained, zero-network, cleans up all temporary stores & servers on exit.
# Emits structured JSON report (`mantle.nix-oracle-conformance.v1`) to stdout
# (and optionally to --output <path>). Exits 0 iff all 10 checks pass.

set -uo pipefail

DEFAULT_NIX="/nix/store/0lhlsaxig06x2xyid76idkczlx3hg85w-system-path/bin/nix"
if [ -x "$DEFAULT_NIX" ]; then
  NIX_BIN="${NIX_BIN:-$DEFAULT_NIX}"
else
  NIX_BIN="${NIX_BIN:-$(command -v nix)}"
fi
MANTLE_BIN="${MANTLE_BIN:-/home/brittonr/.local/bin/mantle}"
OUT_FILE=""

while [ $# -gt 0 ]; do
  case "$1" in
    --output)
      OUT_FILE="$2"
      shift 2
      ;;
    --nix)
      NIX_BIN="$2"
      shift 2
      ;;
    --mantle)
      MANTLE_BIN="$2"
      shift 2
      ;;
    *)
      echo "usage: $0 [--output <path>] [--nix <nix-bin>] [--mantle <mantle-bin>]" >&2
      exit 2
      ;;
  esac
done

for req in jq curl ss sed cmp diff sha256sum; do
  if ! command -v "$req" >/dev/null 2>&1; then
    echo "missing required tool: $req" >&2
    exit 2
  fi
done
if [ ! -x "$NIX_BIN" ]; then
  echo "missing executable nix binary: $NIX_BIN" >&2
  exit 2
fi
if [ ! -x "$MANTLE_BIN" ]; then
  echo "missing executable mantle binary: $MANTLE_BIN" >&2
  exit 2
fi

NIX_VERSION=$("$NIX_BIN" --version)
MANTLE_VERSION=$("$MANTLE_BIN" --version)

WORK_DIR=$(mktemp -d "${TMPDIR:-/tmp}/mantle-nix-oracle.XXXXXX")
BG_PIDS=()

# shellcheck disable=SC2329 # Invoked via EXIT trap
cleanup() {
  local pid
  for pid in "${BG_PIDS[@]:-}"; do
    if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
      kill "$pid" 2>/dev/null || true
      wait "$pid" 2>/dev/null || true
    fi
  done
  chmod -R u+w "$WORK_DIR" 2>/dev/null || true
  rm -rf "$WORK_DIR"
}
trap cleanup EXIT

pick_port() {
  local p
  for _ in $(seq 1 80); do
    p=$((20000 + (RANDOM * 997 + $$) % 30000))
    if ! ss -ltn "sport = :$p" 2>/dev/null | grep -q ":$p"; then
      echo "$p"
      return 0
    fi
  done
  return 1
}

wait_http_ready() {
  local url="$1"
  local pid="$2"
  local _i
  for _i in $(seq 1 80); do
    if ! kill -0 "$pid" 2>/dev/null; then
      return 1
    fi
    if curl -sf "$url" >/dev/null 2>&1; then
      return 0
    fi
    sleep 0.1
  done
  return 1
}

stop_server() {
  local pid="$1"
  if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  fi
}

CHECKS_DIR="$WORK_DIR/checks"
mkdir -p "$CHECKS_DIR"

record_check() {
  local id="$1"
  local passed="$2"
  local summary="$3"
  local detail_json="${4:-"{}"}"
  jq -n \
    --arg id "$id" \
    --argjson passed "$passed" \
    --arg summary "$summary" \
    --argjson details "$detail_json" \
    '{ ($id): { passed: $passed, summary: $summary, details: $details } }' \
    > "$CHECKS_DIR/$id.json"
}

nix_cmd() {
  "$NIX_BIN" --extra-experimental-features "nix-command read-only-local-store" "$@"
}

# ============================================================================
# Fixture Setup: Offline isolated local Nix store with 5 real store paths:
#   - regular file (oracle-regular)
#   - executable script (oracle-exec)
#   - symlink with reference (oracle-symlink -> oracle-regular)
#   - directory leaf (oracle-leaf)
#   - multi-level directory root with regular, exec, symlink, deriver, and
#     real runtime reference (oracle-root -> oracle-leaf)
#   - local pure devShell derivation (oracle-devshell)
# ============================================================================
SH_BIN=$(readlink -f "$(command -v sh)")
SH_STORE=$(printf '%s\n' "$SH_BIN" | sed -E 's|^(/nix/store/[^/]+).*|\1|')
CORE_STORE=$(readlink -f "$(command -v mkdir)" | sed -E 's|^(/nix/store/[^/]+).*|\1|')

NIX_SRC_ROOT="$WORK_DIR/nix-src"
nix_cmd copy --no-check-sigs \
  --from "local?read-only=true" \
  --to "local?root=$NIX_SRC_ROOT" \
  "$SH_STORE" "$CORE_STORE" >/dev/null 2>&1

cat > "$WORK_DIR/oracle.nix" <<EOF
let
  system = builtins.currentSystem;
  shStore = builtins.storePath ${SH_STORE};
  coreStore = builtins.storePath ${CORE_STORE};
  sh = "\${shStore}/bin/bash";
  corebin = "\${coreStore}/bin";
  regularFile = derivation {
    name = "oracle-regular";
    inherit system;
    builder = sh;
    PATH = corebin;
    args = [ "-c" "printf 'single-regular-file-payload\n' > \$out" ];
  };
  execFile = derivation {
    name = "oracle-exec";
    inherit system;
    builder = sh;
    PATH = corebin;
    args = [ "-c" "printf '#!/bin/sh\necho exec-ok\n' > \$out; chmod +x \$out" ];
  };
  symlinkPath = derivation {
    name = "oracle-symlink";
    inherit system;
    builder = sh;
    PATH = corebin;
    inherit regularFile;
    args = [ "-c" "ln -s \$regularFile \$out" ];
  };
  leaf = derivation {
    name = "oracle-leaf";
    inherit system;
    builder = sh;
    PATH = corebin;
    args = [ "-c" ''
      mkdir -p "\$out/lib"
      printf 'oracle-leaf-payload-v1\n' > "\$out/lib/data.txt"
    '' ];
  };
  root = derivation {
    name = "oracle-root";
    inherit system;
    builder = sh;
    PATH = corebin;
    inherit leaf;
    args = [ "-c" ''
      mkdir -p "\$out/bin" "\$out/share/docs"
      printf '#!/bin/sh\necho oracle-root-ok\n# ref: %s/lib/data.txt\n' "\$leaf" > "\$out/bin/oracle-tool"
      chmod +x "\$out/bin/oracle-tool"
      printf 'readme-content\n' > "\$out/share/docs/README.txt"
      ln -s ../../bin/oracle-tool "\$out/share/docs/tool-link"
    '' ];
  };
  fakeStdenv = derivation {
    name = "oracle-stdenv";
    inherit system;
    builder = sh;
    PATH = corebin;
    args = [ "-c" ''
      mkdir -p "\$out"
      cat > "\$out/setup" <<'SETUP'
set +u
export PATH="\$ORACLE_DEV_PATH:\$PATH"
SETUP
    '' ];
  };
  devShell = derivation {
    name = "oracle-devshell";
    inherit system;
    outputs = [ "out" ];
    builder = sh;
    args = [ "-e" (builtins.toFile "builder.sh" "source \$stdenv/setup") ];
    stdenv = fakeStdenv;
    PATH = corebin;
    ORACLE_DEV_PATH = corebin;
    ORACLE_DEV_VAR = "oracle_conformance_value_42";
    ORACLE_EXTRA = "pure_shell_verified";
    shellHook = "export ORACLE_HOOK_RAN=yes";
    buildInputs = [ coreStore ];
  };
in { inherit regularFile execFile symlinkPath leaf root devShell; }
EOF

build_fixture() {
  local attr="$1"
  nix_cmd build --impure --offline \
    --store "local?root=$NIX_SRC_ROOT" \
    --option substituters "" --option builders "" \
    --no-link --print-out-paths \
    -f "$WORK_DIR/oracle.nix" "$attr" 2>/dev/null
}

REG_PATH=$(build_fixture regularFile)
EXEC_PATH=$(build_fixture execFile)
SYM_PATH=$(build_fixture symlinkPath)
LEAF_PATH=$(build_fixture leaf)
ROOT_PATH=$(build_fixture root)
ROOT_BASE=$(basename "$ROOT_PATH")
LEAF_BASE=$(basename "$LEAF_PATH")

# ============================================================================
# CHECK 1 — Key Generation & Signing Interop (nix key generate-secret <-> Mantle)
# ============================================================================
run_check_1() {
  local err=""
  nix_cmd key generate-secret --key-name oracle-test-1 > "$WORK_DIR/key1.sec" 2>"$WORK_DIR/c1.err" || err="key1 generate-secret failed"
  chmod 0600 "$WORK_DIR/key1.sec"
  nix_cmd key convert-secret-to-public < "$WORK_DIR/key1.sec" > "$WORK_DIR/key1.pub" 2>>"$WORK_DIR/c1.err" || err="key1 convert-secret-to-public failed"

  nix_cmd key generate-secret --key-name oracle-wrong-2 > "$WORK_DIR/key2.sec" 2>>"$WORK_DIR/c1.err" || err="key2 generate-secret failed"
  chmod 0600 "$WORK_DIR/key2.sec"
  nix_cmd key convert-secret-to-public < "$WORK_DIR/key2.sec" > "$WORK_DIR/key2.pub" 2>>"$WORK_DIR/c1.err" || err="key2 convert-secret-to-public failed"

  nix_cmd key generate-secret --key-name oracle-store-sign-3 > "$WORK_DIR/key3.sec" 2>>"$WORK_DIR/c1.err" || err="key3 generate-secret failed"
  chmod 0600 "$WORK_DIR/key3.sec"
  nix_cmd key convert-secret-to-public < "$WORK_DIR/key3.sec" > "$WORK_DIR/key3.pub" 2>>"$WORK_DIR/c1.err" || err="key3 convert-secret-to-public failed"

  PUB1=$(cat "$WORK_DIR/key1.pub")
  PUB2=$(cat "$WORK_DIR/key2.pub")
  PUB3=$(cat "$WORK_DIR/key3.pub")

  # Seed Mantle primary store from signed Nix zstd cache (also used by Check 7)
  nix_cmd copy --from "local?root=$NIX_SRC_ROOT" --to "file://$WORK_DIR/nix-cache-zstd?compression=zstd" \
    "$REG_PATH" "$EXEC_PATH" "$SYM_PATH" "$LEAF_PATH" "$ROOT_PATH" >/dev/null 2>>"$WORK_DIR/c1.err" || err="nix copy zstd seed failed"
  nix_cmd store sign --store "file://$WORK_DIR/nix-cache-zstd" --key-file "$WORK_DIR/key1.sec" --recursive \
    "$REG_PATH" "$EXEC_PATH" "$SYM_PATH" "$LEAF_PATH" "$ROOT_PATH" >/dev/null 2>>"$WORK_DIR/c1.err" || err="nix store sign zstd seed failed"

  "$MANTLE_BIN" --nix-compat --state-dir "$WORK_DIR/mantle-main" --store "$WORK_DIR/mantle-main-out" \
    store pull --from "$WORK_DIR/nix-cache-zstd" --trusted-public-keys "$PUB1" --all >/dev/null 2>>"$WORK_DIR/c1.err" || err="mantle pull seed failed"

  # Verify `mantle store sign` accepts Nix-generated secret key3 and upstream Nix verifies the resulting signature
  "$MANTLE_BIN" --nix-compat --state-dir "$WORK_DIR/mantle-main" \
    store sign --signing-key "$WORK_DIR/key3.sec" "$ROOT_BASE" >/dev/null 2>>"$WORK_DIR/c1.err" || err="mantle store sign root failed"
  "$MANTLE_BIN" --nix-compat --state-dir "$WORK_DIR/mantle-main" \
    store sign --signing-key "$WORK_DIR/key3.sec" "$LEAF_BASE" >/dev/null 2>>"$WORK_DIR/c1.err" || err="mantle store sign leaf failed"

  local p_c1 srv_pid=""
  p_c1=$(pick_port)
  "$MANTLE_BIN" --nix-compat --state-dir "$WORK_DIR/mantle-main" \
    store serve-nix-cache --bind "127.0.0.1:$p_c1" --compression zstd >"$WORK_DIR/c1-srv.log" 2>&1 &
  srv_pid=$!; BG_PIDS+=("$srv_pid")
  if ! wait_http_ready "http://127.0.0.1:$p_c1/nix-cache-info" "$srv_pid"; then
    err="serve-nix-cache failed to start in check 1"
  fi

  if [ -z "$err" ]; then
    nix_cmd copy --from "http://127.0.0.1:$p_c1" --to "local?root=$WORK_DIR/nix-c1-verify" \
      --option require-sigs true --option trusted-public-keys "$PUB3" "$ROOT_PATH" >/dev/null 2>>"$WORK_DIR/c1.err" || err="nix copy failed to trust mantle store sign key3"
  fi
  if [ -z "$err" ]; then
    nix_cmd store verify --store "local?root=$WORK_DIR/nix-c1-verify" --recursive \
      --option trusted-public-keys "$PUB3" "$ROOT_PATH" >/dev/null 2>>"$WORK_DIR/c1.err" || err="nix store verify failed for key3"
  fi
  stop_server "$srv_pid"

  if [ -z "$err" ]; then
    record_check "check_1_key_interop" true \
      "Nix key generate-secret accepted by mantle store sign and verified strictly by nix copy + nix store verify" \
      "$(jq -n --arg pub1 "$PUB1" --arg pub3 "$PUB3" '{nix_key_1: $pub1, mantle_signed_key_3: $pub3}')"
  else
    record_check "check_1_key_interop" false "$err" \
      "$(jq -n --arg stderr "$(cat "$WORK_DIR/c1.err" 2>/dev/null || true)" '{stderr: $stderr}')"
  fi
}

# ============================================================================
# CHECK 2, 3, 4a — Live serve-nix-cache (zstd) with Nix-generated signing key
# ============================================================================
run_checks_2_3_4() {
  local port_zstd srv_zstd=""
  port_zstd=$(pick_port)
  "$MANTLE_BIN" --nix-compat --state-dir "$WORK_DIR/mantle-main" \
    store serve-nix-cache --bind "127.0.0.1:$port_zstd" --compression zstd --signing-key "$WORK_DIR/key1.sec" \
    >"$WORK_DIR/srv-zstd.log" 2>&1 &
  srv_zstd=$!; BG_PIDS+=("$srv_zstd")

  if ! wait_http_ready "http://127.0.0.1:$port_zstd/nix-cache-info" "$srv_zstd"; then
    local log_txt
    log_txt=$(cat "$WORK_DIR/srv-zstd.log" 2>/dev/null || true)
    record_check "check_2_http_path_info" false "serve-nix-cache (zstd) failed to start" "$(jq -n --arg log "$log_txt" '{log:$log}')"
    record_check "check_3_http_store_ls" false "serve-nix-cache (zstd) failed to start" "$(jq -n --arg log "$log_txt" '{log:$log}')"
    record_check "check_4_http_copy_and_verify" false "serve-nix-cache (zstd) failed to start" "$(jq -n --arg log "$log_txt" '{log:$log}')"
    return
  fi

  # --- CHECK 2: nix path-info --store http://... --sigs --json ---
  local c2_err=""
  local orig_pi http_pi
  orig_pi=$(nix_cmd path-info --store "local?root=$NIX_SRC_ROOT" --json --json-format 2 "$ROOT_PATH" 2>"$WORK_DIR/c2.err") || c2_err="orig path-info failed"
  http_pi=$(nix_cmd path-info --store "http://127.0.0.1:$port_zstd" --sigs --json --json-format 2 "$ROOT_PATH" 2>>"$WORK_DIR/c2.err") || c2_err="http path-info failed"

  if [ -z "$c2_err" ]; then
    local o_hash h_hash o_size h_size o_refs h_refs o_drv h_drv h_comp has_sig1
    o_hash=$(printf '%s' "$orig_pi" | jq -r ".info[\"$ROOT_BASE\"].narHash")
    h_hash=$(printf '%s' "$http_pi" | jq -r ".info[\"$ROOT_BASE\"].narHash")
    o_size=$(printf '%s' "$orig_pi" | jq -r ".info[\"$ROOT_BASE\"].narSize")
    h_size=$(printf '%s' "$http_pi" | jq -r ".info[\"$ROOT_BASE\"].narSize")
    o_refs=$(printf '%s' "$orig_pi" | jq -c ".info[\"$ROOT_BASE\"].references | sort")
    h_refs=$(printf '%s' "$http_pi" | jq -c ".info[\"$ROOT_BASE\"].references | sort")
    o_drv=$(printf '%s' "$orig_pi" | jq -r ".info[\"$ROOT_BASE\"].deriver")
    h_drv=$(printf '%s' "$http_pi" | jq -r ".info[\"$ROOT_BASE\"].deriver")
    h_comp=$(printf '%s' "$http_pi" | jq -r ".info[\"$ROOT_BASE\"].compression")
    has_sig1=$(printf '%s' "$http_pi" | jq -r ".info[\"$ROOT_BASE\"].signatures | map(startswith(\"oracle-test-1:\")) | any")

    if [ "$o_hash" != "$h_hash" ] || [ "$o_size" != "$h_size" ] || [ "$o_refs" != "$h_refs" ] || [ "$o_drv" != "$h_drv" ] || [ "$h_comp" != "zstd" ] || [ "$has_sig1" != "true" ]; then
      c2_err="path-info field mismatch between local Nix and Mantle HTTP cache"
    fi
    if [ -z "$c2_err" ]; then
      record_check "check_2_http_path_info" true \
        "nix path-info --store http:// parsed narHash, narSize, references, deriver, compression=zstd, and oracle-test-1 signature" \
        "$(jq -n --arg narHash "$h_hash" --argjson narSize "$h_size" --argjson references "$h_refs" --arg deriver "$h_drv" --arg compression "$h_comp" '{narHash:$narHash, narSize:$narSize, references:$references, deriver:$deriver, compression:$compression}')"
    else
      record_check "check_2_http_path_info" false "$c2_err" \
        "$(jq -n --argjson orig "$orig_pi" --argjson http "$http_pi" '{orig:$orig, http:$http}')"
    fi
  else
    record_check "check_2_http_path_info" false "$c2_err" "$(jq -n --arg err "$(cat "$WORK_DIR/c2.err")" '{stderr:$err}')"
  fi

  # --- CHECK 3: nix store ls --store http://... --long --recursive ---
  local c3_err=""
  local orig_ls http_ls
  orig_ls=$(nix_cmd store ls --store "local?root=$NIX_SRC_ROOT" --long --recursive "$ROOT_PATH" 2>"$WORK_DIR/c3.err") || c3_err="local store ls failed"
  http_ls=$(nix_cmd store ls --store "http://127.0.0.1:$port_zstd" --long --recursive "$ROOT_PATH" 2>>"$WORK_DIR/c3.err") || c3_err="http store ls failed"
  if [ -z "$c3_err" ] && [ "$orig_ls" != "$http_ls" ]; then
    c3_err="store ls output mismatch between Nix local store and Mantle /.ls endpoint"
  fi
  if [ -z "$c3_err" ]; then
    record_check "check_3_http_store_ls" true \
      "nix store ls --long --recursive against Mantle /<hash>.ls matches local Nix store byte-for-byte" \
      "$(jq -n --arg ls "$http_ls" '{listing: $ls}')"
  else
    record_check "check_3_http_store_ls" false "$c3_err" \
      "$(jq -n --arg orig "$orig_ls" --arg http "$http_ls" --arg stderr "$(cat "$WORK_DIR/c3.err")" '{orig:$orig, http:$http, stderr:$stderr}')"
  fi

  # --- CHECK 4a: nix copy --from http://... (zstd) + nix store verify ---
  local c4_err=""
  nix_cmd copy \
    --from "http://127.0.0.1:$port_zstd" \
    --to "local?root=$WORK_DIR/nix-dest-zstd" \
    --option require-sigs true \
    --option trusted-public-keys "$PUB1" \
    "$ROOT_PATH" >/dev/null 2>"$WORK_DIR/c4.err" || c4_err="nix copy (zstd) failed"
  if [ -z "$c4_err" ]; then
    nix_cmd store verify \
      --store "local?root=$WORK_DIR/nix-dest-zstd" \
      --recursive \
      --option trusted-public-keys "$PUB1" \
      "$ROOT_PATH" >/dev/null 2>>"$WORK_DIR/c4.err" || c4_err="nix store verify (zstd) failed"
  fi
  if [ -z "$c4_err" ]; then
    diff -r --no-dereference "$NIX_SRC_ROOT$ROOT_PATH" "$WORK_DIR/nix-dest-zstd$ROOT_PATH" >/dev/null 2>>"$WORK_DIR/c4.err" || c4_err="copied zstd root content mismatch"
    diff -r --no-dereference "$NIX_SRC_ROOT$LEAF_PATH" "$WORK_DIR/nix-dest-zstd$LEAF_PATH" >/dev/null 2>>"$WORK_DIR/c4.err" || c4_err="copied zstd leaf content mismatch"
  fi

  stop_server "$srv_zstd"

  # --- CHECK 4b: serve-nix-cache (--compression none) + nix copy + verify ---
  if [ -z "$c4_err" ]; then
    local port_none srv_none=""
    port_none=$(pick_port)
    "$MANTLE_BIN" --nix-compat --state-dir "$WORK_DIR/mantle-main" \
      store serve-nix-cache --bind "127.0.0.1:$port_none" --compression none --signing-key "$WORK_DIR/key1.sec" \
      >"$WORK_DIR/srv-none.log" 2>&1 &
    srv_none=$!; BG_PIDS+=("$srv_none")
    if ! wait_http_ready "http://127.0.0.1:$port_none/nix-cache-info" "$srv_none"; then
      c4_err="serve-nix-cache (none) failed to start"
    else
      nix_cmd copy \
        --from "http://127.0.0.1:$port_none" \
        --to "local?root=$WORK_DIR/nix-dest-none" \
        --option require-sigs true \
        --option trusted-public-keys "$PUB1" \
        "$ROOT_PATH" >/dev/null 2>>"$WORK_DIR/c4.err" || c4_err="nix copy (none) failed"
      if [ -z "$c4_err" ]; then
        nix_cmd store verify \
          --store "local?root=$WORK_DIR/nix-dest-none" \
          --recursive \
          --option trusted-public-keys "$PUB1" \
          "$ROOT_PATH" >/dev/null 2>>"$WORK_DIR/c4.err" || c4_err="nix store verify (none) failed"
      fi
      if [ -z "$c4_err" ]; then
        diff -r --no-dereference "$NIX_SRC_ROOT$ROOT_PATH" "$WORK_DIR/nix-dest-none$ROOT_PATH" >/dev/null 2>>"$WORK_DIR/c4.err" || c4_err="copied none root content mismatch"
      fi
    fi
    stop_server "$srv_none"
  fi

  if [ -z "$c4_err" ]; then
    record_check "check_4_http_copy_and_verify" true \
      "nix copy + strict nix store verify passed for both serve-nix-cache --compression zstd and --compression none with byte-identical closures" \
      '{"compressions_verified":["zstd","none"],"require_sigs":true,"byte_identical":true}'
  else
    record_check "check_4_http_copy_and_verify" false "$c4_err" \
      "$(jq -n --arg err "$(cat "$WORK_DIR/c4.err" 2>/dev/null || true)" '{stderr:$err}')"
  fi
}

# ============================================================================
# CHECK 5 — mantle store push --to http://... --compression zstd --emit-listings
#           -> nix copy --from http://... + nix store verify + nix store ls
# ============================================================================
run_check_5() {
  local c5_err=""
  local port_up srv_up=""
  port_up=$(pick_port)
  "$MANTLE_BIN" --nix-compat --state-dir "$WORK_DIR/mantle-upload-srv" \
    store serve-nix-cache --bind "127.0.0.1:$port_up" --compression zstd \
    --allow-upload --upload-bearer-token "oracle-upload-secret" \
    >"$WORK_DIR/srv-up.log" 2>&1 &
  srv_up=$!; BG_PIDS+=("$srv_up")

  if ! wait_http_ready "http://127.0.0.1:$port_up/nix-cache-info" "$srv_up"; then
    c5_err="upload serve-nix-cache failed to start"
  fi

  local unauth_code=""
  if [ -z "$c5_err" ]; then
    unauth_code=$(curl -s -o /dev/null -w "%{http_code}" -X PUT "http://127.0.0.1:$port_up/nar/unauth-probe.nar.zst" --data "x")
    if [ "$unauth_code" != "401" ]; then
      c5_err="expected HTTP 401 for unauthenticated PUT, got $unauth_code"
    fi
  fi

  if [ -z "$c5_err" ]; then
    "$MANTLE_BIN" --nix-compat --state-dir "$WORK_DIR/mantle-main" \
      store push \
      --to "http://127.0.0.1:$port_up" \
      --compression zstd \
      --signing-key "$WORK_DIR/key1.sec" \
      --bearer-token "oracle-upload-secret" \
      --emit-listings \
      --all >"$WORK_DIR/c5-push.out" 2>"$WORK_DIR/c5.err" || c5_err="mantle store push --to http:// failed"
  fi

  if [ -z "$c5_err" ]; then
    nix_cmd copy \
      --from "http://127.0.0.1:$port_up" \
      --to "local?root=$WORK_DIR/nix-dest-c5" \
      --option require-sigs true \
      --option trusted-public-keys "$PUB1" \
      "$ROOT_PATH" >/dev/null 2>>"$WORK_DIR/c5.err" || c5_err="nix copy from uploaded HTTP cache failed"
  fi
  if [ -z "$c5_err" ]; then
    nix_cmd store verify \
      --store "local?root=$WORK_DIR/nix-dest-c5" \
      --recursive \
      --option trusted-public-keys "$PUB1" \
      "$ROOT_PATH" >/dev/null 2>>"$WORK_DIR/c5.err" || c5_err="nix store verify on uploaded HTTP cache failed"
  fi
  if [ -z "$c5_err" ]; then
    local up_ls orig_ls
    orig_ls=$(nix_cmd store ls --store "local?root=$NIX_SRC_ROOT" --long --recursive "$ROOT_PATH")
    up_ls=$(nix_cmd store ls --store "http://127.0.0.1:$port_up" --long --recursive "$ROOT_PATH" 2>>"$WORK_DIR/c5.err") || c5_err="nix store ls on uploaded HTTP cache failed"
    if [ -z "$c5_err" ] && [ "$orig_ls" != "$up_ls" ]; then
      c5_err="uploaded .ls listing mismatch"
    fi
  fi

  stop_server "$srv_up"

  if [ -z "$c5_err" ]; then
    record_check "check_5_http_push_and_verify" true \
      "Authenticated mantle store push (zstd + --emit-listings) served to nix copy, nix store verify, and nix store ls; unauthenticated PUT rejected with 401" \
      "$(jq -n --arg unauth "$unauth_code" '{unauth_put_http_status: ($unauth | tonumber), compression:"zstd", listings_verified:true}')"
  else
    record_check "check_5_http_push_and_verify" false "$c5_err" \
      "$(jq -n --arg err "$(cat "$WORK_DIR/c5.err" 2>/dev/null || true)" '{stderr:$err}')"
  fi
}

# ============================================================================
# CHECK 6 — mantle store push --to <local-dir> (zstd AND xz) -> nix copy file://
# ============================================================================
run_check_6() {
  local c6_err=""
  local comp pi_json parsed_comp
  for comp in zstd xz; do
    local cache_dir="$WORK_DIR/mantle-push-$comp"
    "$MANTLE_BIN" --nix-compat --state-dir "$WORK_DIR/mantle-main" \
      store push --to "$cache_dir" --compression "$comp" \
      --signing-key "$WORK_DIR/key1.sec" --emit-listings --all >/dev/null 2>"$WORK_DIR/c6-$comp.err" \
      || { c6_err="mantle store push --compression $comp failed"; break; }

    pi_json=$(nix_cmd path-info --store "file://$cache_dir" --json --json-format 2 "$ROOT_PATH" 2>>"$WORK_DIR/c6-$comp.err") \
      || { c6_err="nix path-info on local $comp cache failed"; break; }
    parsed_comp=$(printf '%s' "$pi_json" | jq -r ".info[\"$ROOT_BASE\"].compression")
    if [ "$parsed_comp" != "$comp" ]; then
      c6_err="expected compression=$comp in nix path-info, got $parsed_comp"
      break
    fi

    nix_cmd copy \
      --from "file://$cache_dir" \
      --to "local?root=$WORK_DIR/nix-from-mantle-$comp" \
      --option require-sigs true \
      --option trusted-public-keys "$PUB1" \
      "$ROOT_PATH" >/dev/null 2>>"$WORK_DIR/c6-$comp.err" \
      || { c6_err="nix copy from local $comp cache failed"; break; }

    nix_cmd store verify \
      --store "local?root=$WORK_DIR/nix-from-mantle-$comp" \
      --recursive \
      --option trusted-public-keys "$PUB1" \
      "$ROOT_PATH" >/dev/null 2>>"$WORK_DIR/c6-$comp.err" \
      || { c6_err="nix store verify on local $comp cache failed"; break; }

    diff -r --no-dereference "$NIX_SRC_ROOT$ROOT_PATH" "$WORK_DIR/nix-from-mantle-$comp$ROOT_PATH" >/dev/null 2>>"$WORK_DIR/c6-$comp.err" \
      || { c6_err="byte diff mismatch for local $comp cache"; break; }
  done

  if [ -z "$c6_err" ]; then
    record_check "check_6_local_push_zstd_xz" true \
      "mantle store push --to <dir> in both zstd and xz read, copied, and strictly signature-verified by nix 2.36.0" \
      '{"compressions_verified":["zstd","xz"],"byte_identical":true}'
  else
    record_check "check_6_local_push_zstd_xz" false "$c6_err" \
      "$(jq -n --arg z "$(cat "$WORK_DIR/c6-zstd.err" 2>/dev/null || true)" --arg x "$(cat "$WORK_DIR/c6-xz.err" 2>/dev/null || true)" '{zstd_err:$z, xz_err:$x}')"
  fi
}

# ============================================================================
# CHECK 7 — Reverse Direction: Nix zstd & xz signed caches -> mantle store pull
# ============================================================================
run_check_7() {
  local c7_err=""
  nix_cmd copy --from "local?root=$NIX_SRC_ROOT" --to "file://$WORK_DIR/nix-cache-xz?compression=xz" \
    "$REG_PATH" "$EXEC_PATH" "$SYM_PATH" "$LEAF_PATH" "$ROOT_PATH" >/dev/null 2>"$WORK_DIR/c7.err" || c7_err="nix copy xz cache failed"
  nix_cmd store sign --store "file://$WORK_DIR/nix-cache-xz" --key-file "$WORK_DIR/key1.sec" --recursive \
    "$REG_PATH" "$EXEC_PATH" "$SYM_PATH" "$LEAF_PATH" "$ROOT_PATH" >/dev/null 2>>"$WORK_DIR/c7.err" || c7_err="nix store sign xz cache failed"

  local comp orig_root_sri orig_leaf_sri
  orig_root_sri=$(nix_cmd hash path --type sha256 --sri "$NIX_SRC_ROOT$ROOT_PATH")
  orig_leaf_sri=$(nix_cmd hash path --type sha256 --sri "$NIX_SRC_ROOT$LEAF_PATH")

  if [ -z "$c7_err" ]; then
    for comp in zstd xz; do
      "$MANTLE_BIN" --nix-compat \
        --state-dir "$WORK_DIR/mantle-rev-$comp" \
        --store "$WORK_DIR/mantle-rev-$comp-out" \
        store pull --from "$WORK_DIR/nix-cache-$comp" --trusted-public-keys "$PUB1" --all \
        >/dev/null 2>>"$WORK_DIR/c7.err" || { c7_err="mantle store pull ($comp) failed"; break; }

      diff -r --no-dereference "$NIX_SRC_ROOT$ROOT_PATH" "$WORK_DIR/mantle-rev-$comp-out/$ROOT_BASE" >/dev/null 2>>"$WORK_DIR/c7.err" \
        || { c7_err="materialized root diff mismatch ($comp)"; break; }
      diff -r --no-dereference "$NIX_SRC_ROOT$LEAF_PATH" "$WORK_DIR/mantle-rev-$comp-out/$LEAF_BASE" >/dev/null 2>>"$WORK_DIR/c7.err" \
        || { c7_err="materialized leaf diff mismatch ($comp)"; break; }

      local m_root_sri m_leaf_sri
      m_root_sri=$(nix_cmd hash path --type sha256 --sri "$WORK_DIR/mantle-rev-$comp-out/$ROOT_BASE")
      m_leaf_sri=$(nix_cmd hash path --type sha256 --sri "$WORK_DIR/mantle-rev-$comp-out/$LEAF_BASE")
      if [ "$orig_root_sri" != "$m_root_sri" ] || [ "$orig_leaf_sri" != "$m_leaf_sri" ]; then
        c7_err="materialized NAR SHA-256 mismatch ($comp)"
        break
      fi
    done
  fi

  if [ -z "$c7_err" ]; then
    record_check "check_7_reverse_nix_to_mantle" true \
      "Mantle strictly verified and pulled Nix-produced signed zstd and xz caches with byte-identical files and identical NAR SHA-256" \
      "$(jq -n --arg root_sri "$orig_root_sri" --arg leaf_sri "$orig_leaf_sri" '{compressions_verified:["zstd","xz"], root_nar_sri:$root_sri, leaf_nar_sri:$leaf_sri, byte_identical:true}')"
  else
    record_check "check_7_reverse_nix_to_mantle" false "$c7_err" \
      "$(jq -n --arg err "$(cat "$WORK_DIR/c7.err" 2>/dev/null || true)" '{stderr:$err}')"
  fi
}

# ============================================================================
# CHECK 8 — Negative Trust Proof (Wrong key rejected by BOTH Nix and Mantle)
# ============================================================================
run_check_8() {
  local c8_err=""
  local port_neg srv_neg=""
  port_neg=$(pick_port)
  "$MANTLE_BIN" --nix-compat --state-dir "$WORK_DIR/mantle-main" \
    store serve-nix-cache --bind "127.0.0.1:$port_neg" --compression zstd --signing-key "$WORK_DIR/key1.sec" \
    >"$WORK_DIR/srv-neg.log" 2>&1 &
  srv_neg=$!; BG_PIDS+=("$srv_neg")

  if ! wait_http_ready "http://127.0.0.1:$port_neg/nix-cache-info" "$srv_neg"; then
    c8_err="negative-trust server failed to start"
  fi

  local nix_rejected=false mantle_rejected=false
  if [ -z "$c8_err" ]; then
    if nix_cmd copy \
      --from "http://127.0.0.1:$port_neg" \
      --to "local?root=$WORK_DIR/nix-neg-dest" \
      --option require-sigs true \
      --option trusted-public-keys "$PUB2" \
      "$ROOT_PATH" >/dev/null 2>"$WORK_DIR/c8-nix.err"; then
      c8_err="SECURITY FAILURE: upstream nix accepted path signed by key1 when only key2 was trusted"
    else
      nix_rejected=true
    fi
  fi
  stop_server "$srv_neg"

  if [ -z "$c8_err" ]; then
    "$MANTLE_BIN" --nix-compat \
      --state-dir "$WORK_DIR/mantle-neg" \
      --store "$WORK_DIR/mantle-neg-out" \
      store pull --from "$WORK_DIR/nix-cache-zstd" --trusted-public-keys "$PUB2" --all \
      >"$WORK_DIR/c8-mantle.out" 2>"$WORK_DIR/c8-mantle.err" || true

    local listed
    listed=$("$MANTLE_BIN" --nix-compat --state-dir "$WORK_DIR/mantle-neg" store list 2>&1 || true)
    if grep -q "imported=0" "$WORK_DIR/c8-mantle.err" \
      && grep -q "skipped_untrusted=5" "$WORK_DIR/c8-mantle.err" \
      && printf '%s' "$listed" | grep -q "No paths in the composed store"; then
      mantle_rejected=true
    else
      c8_err="SECURITY FAILURE: mantle did not reject all 5 untrusted paths"
    fi
  fi

  if [ -z "$c8_err" ] && [ "$nix_rejected" = "true" ] && [ "$mantle_rejected" = "true" ]; then
    record_check "check_8_negative_trust" true \
      "Both upstream nix copy and mantle store pull rejected key1-signed cache when only key2 was trusted" \
      '{"nix_rejected_wrong_key":true,"mantle_rejected_wrong_key":true,"mantle_imported":0,"mantle_skipped_untrusted":5}'
  else
    record_check "check_8_negative_trust" false "$c8_err" \
      "$(jq -n --arg n "$(cat "$WORK_DIR/c8-nix.err" 2>/dev/null || true)" --arg m "$(cat "$WORK_DIR/c8-mantle.err" 2>/dev/null || true)" '{nix_err:$n, mantle_err:$m}')"
  fi
}

# ============================================================================
# CHECK 9 — nix hash path vs Mantle NarHash & .ls Parity across all 5 path types
# ============================================================================
run_check_9() {
  local c9_err=""
  local port_p9 srv_p9=""
  port_p9=$(pick_port)
  "$MANTLE_BIN" --nix-compat --state-dir "$WORK_DIR/mantle-main" \
    store serve-nix-cache --bind "127.0.0.1:$port_p9" --compression zstd --signing-key "$WORK_DIR/key1.sec" \
    >"$WORK_DIR/srv-p9.log" 2>&1 &
  srv_p9=$!; BG_PIDS+=("$srv_p9")

  if ! wait_http_ready "http://127.0.0.1:$port_p9/nix-cache-info" "$srv_p9"; then
    c9_err="check 9 server failed to start"
  fi

  local checked_json="[]"
  if [ -z "$c9_err" ]; then
    local p b h nix_b32 nix_sri m_b32 m_sri nix_ls m_ls
    for p in "$REG_PATH" "$EXEC_PATH" "$SYM_PATH" "$LEAF_PATH" "$ROOT_PATH"; do
      b=$(basename "$p")
      h=$(printf '%s' "$b" | cut -c1-32)
      nix_b32=$(nix_cmd hash path --type sha256 --base32 "$NIX_SRC_ROOT$p")
      nix_sri=$(nix_cmd hash path --type sha256 --sri "$NIX_SRC_ROOT$p")
      m_b32=$(curl -sf "http://127.0.0.1:$port_p9/$h.narinfo" | sed -n 's/^NarHash: sha256://p')
      m_sri=$(nix_cmd path-info --store "http://127.0.0.1:$port_p9" --json --json-format 2 "$p" | jq -r ".info[\"$b\"].narHash")
      nix_ls=$(nix_cmd store ls --store "local?root=$NIX_SRC_ROOT" --long --recursive "$p")
      m_ls=$(nix_cmd store ls --store "http://127.0.0.1:$port_p9" --long --recursive "$p")

      if [ "$nix_b32" != "$m_b32" ] || [ "$nix_sri" != "$m_sri" ] || [ "$nix_ls" != "$m_ls" ]; then
        c9_err="parity mismatch on $b (b32: $nix_b32 vs $m_b32, sri: $nix_sri vs $m_sri)"
        break
      fi
      checked_json=$(printf '%s' "$checked_json" | jq --arg p "$b" --arg b32 "$nix_b32" --arg sri "$nix_sri" '. + [{path:$p, nar_sha256_base32:$b32, nar_sha256_sri:$sri, ls_exact_match:true}]')
    done
  fi
  stop_server "$srv_p9"

  if [ -z "$c9_err" ]; then
    record_check "check_9_nar_hash_and_ls_parity" true \
      "100% exact equality for NarHash (SRI + Nix base32) and .ls output across regular, executable, symlink, leaf dir, and nested dir store paths" \
      "$(jq -n --argjson paths "$checked_json" '{paths_verified: ($paths | length), paths: $paths}')"
  else
    record_check "check_9_nar_hash_and_ls_parity" false "$c9_err" \
      "$(jq -n --argjson paths "$checked_json" '{checked_so_far: $paths}')"
  fi
}

# ============================================================================
# CHECK 10 — nix print-dev-env / nix develop <-> mantle develop / mantle shell
# ============================================================================
run_check_10() {
  local c10_err=""
  nix_cmd print-dev-env --impure --offline \
    --store "local?root=$NIX_SRC_ROOT" \
    --option substituters "" --option builders "" \
    --json -f "$WORK_DIR/oracle.nix" devShell \
    >"$WORK_DIR/dev-env.json" 2>"$WORK_DIR/c10.err" || c10_err="nix print-dev-env --json failed"

  # shellcheck disable=SC2016 # Intentionally expanded inside the child shell
  local probe_cmd='printf "IN_NIX_SHELL=%s|IN_MANTLE_SHELL=%s|ORACLE_DEV_VAR=%s|ORACLE_EXTRA=%s|LEAK=%s|HOME=%s|TOOL=%s\n" "${IN_NIX_SHELL-}" "${IN_MANTLE_SHELL-}" "${ORACLE_DEV_VAR-}" "${ORACLE_EXTRA-}" "${AMBIENT_LEAK_VAR-}" "${HOME-}" "$(command -v sha256sum || true)"'

  local nix_probe="" mantle_develop_probe="" mantle_lock_probe="" mantle_print_json=""
  if [ -z "$c10_err" ]; then
    nix_probe=$(AMBIENT_LEAK_VAR="SHOULD_NOT_LEAK" nix_cmd develop --impure --offline \
      --store "local?root=$NIX_SRC_ROOT" \
      --option substituters "" --option builders "" \
      -i -k HOME \
      -f "$WORK_DIR/oracle.nix" devShell \
      -c "$SH_BIN" -c "$probe_cmd" 2>>"$WORK_DIR/c10.err") || c10_err="nix develop -i -k HOME failed"
  fi

  if [ -z "$c10_err" ]; then
    mantle_print_json=$(AMBIENT_LEAK_VAR="SHOULD_NOT_LEAK" "$MANTLE_BIN" --nix-compat \
      --state-dir "$WORK_DIR/mantle-main" --store "$NIX_SRC_ROOT/nix/store" \
      develop --from-nix-dev-env "$WORK_DIR/dev-env.json" \
      --write-flake-lock "$WORK_DIR/devshell-locks" \
      -i -k HOME --print-env json 2>>"$WORK_DIR/c10.err") || c10_err="mantle develop --from-nix-dev-env --print-env json failed"
  fi

  if [ -z "$c10_err" ]; then
    mantle_develop_probe=$(AMBIENT_LEAK_VAR="SHOULD_NOT_LEAK" "$MANTLE_BIN" --nix-compat \
      --state-dir "$WORK_DIR/mantle-main" --store "$NIX_SRC_ROOT/nix/store" \
      develop --from-nix-dev-env "$WORK_DIR/dev-env.json" \
      -i -k HOME -c "$SH_BIN" -c "$probe_cmd" 2>>"$WORK_DIR/c10.err") || c10_err="mantle develop --from-nix-dev-env -i -k HOME -c failed"
  fi

  if [ -z "$c10_err" ]; then
    local lock_file="$WORK_DIR/devshell-locks/default.json"
    mantle_lock_probe=$(AMBIENT_LEAK_VAR="SHOULD_NOT_LEAK" "$MANTLE_BIN" --nix-compat \
      --state-dir "$WORK_DIR/mantle-main" --store "$NIX_SRC_ROOT/nix/store" \
      develop --from-flake-lock "$lock_file" \
      -i -k HOME -c "$SH_BIN" -c "$probe_cmd" 2>>"$WORK_DIR/c10.err") || c10_err="mantle develop --from-flake-lock -i -k HOME -c failed"
  fi

  if [ -z "$c10_err" ]; then
    local expected_tool="$CORE_STORE/bin/sha256sum"
    local expected_home="${HOME-}"
    local expected_mantle="IN_NIX_SHELL=pure|IN_MANTLE_SHELL=1|ORACLE_DEV_VAR=oracle_conformance_value_42|ORACLE_EXTRA=pure_shell_verified|LEAK=|HOME=${expected_home}|TOOL=${expected_tool}"
    local nix_dev_match="ORACLE_DEV_VAR=oracle_conformance_value_42|ORACLE_EXTRA=pure_shell_verified|LEAK=|HOME=${expected_home}|TOOL=${expected_tool}"

    local json_pure json_in_nix json_dev_var
    json_pure=$(printf '%s' "$mantle_print_json" | jq -r '.pure')
    json_in_nix=$(printf '%s' "$mantle_print_json" | jq -r '.env.IN_NIX_SHELL')
    json_dev_var=$(printf '%s' "$mantle_print_json" | jq -r '.env.ORACLE_DEV_VAR')

    if [ "$mantle_develop_probe" != "$expected_mantle" ] \
      || [ "$mantle_lock_probe" != "$expected_mantle" ] \
      || ! printf '%s' "$nix_probe" | grep -Fq "$nix_dev_match" \
      || [ "$json_pure" != "true" ] \
      || [ "$json_in_nix" != "pure" ] \
      || [ "$json_dev_var" != "oracle_conformance_value_42" ]; then
      c10_err="devShell differential mismatch between nix develop and mantle develop"
    fi
  fi

  if [ -z "$c10_err" ]; then
    record_check "check_10_devshell_equivalence" true \
      "mantle develop --from-nix-dev-env and --from-flake-lock match nix print-dev-env/develop on stripped ambient env, kept HOME, dev vars, PATH tool resolution, and IN_NIX_SHELL=pure" \
      "$(jq -n --arg nix_probe "$nix_probe" --arg mantle_probe "$mantle_develop_probe" --arg lock_probe "$mantle_lock_probe" '{nix_develop_probe:$nix_probe, mantle_develop_probe:$mantle_probe, mantle_lock_probe:$lock_probe}')"
  else
    record_check "check_10_devshell_equivalence" false "$c10_err" \
      "$(jq -n --arg nix_probe "$nix_probe" --arg mantle_probe "$mantle_develop_probe" --arg stderr "$(cat "$WORK_DIR/c10.err" 2>/dev/null || true)" '{nix_develop_probe:$nix_probe, mantle_develop_probe:$mantle_probe, stderr:$stderr}')"
  fi
}

# Execute all 10 checks in order
run_check_1
run_checks_2_3_4
run_check_5
run_check_6
run_check_7
run_check_8
run_check_9
run_check_10

# Assemble structured conformance report
REPORT=$(jq -s \
  --arg nix_version "$NIX_VERSION" \
  --arg mantle_binary "$MANTLE_BIN" \
  --arg mantle_version "$MANTLE_VERSION" \
  '
  (add) as $checks |
  ($checks | to_entries | map(select(.value.passed == true)) | length) as $passed |
  ($checks | to_entries | map(select(.value.passed != true) | .key)) as $failed |
  {
    schema: "mantle.nix-oracle-conformance.v1",
    nix_version: $nix_version,
    mantle_binary: $mantle_binary,
    mantle_version: $mantle_version,
    checks: $checks,
    passed: $passed,
    total: ($checks | length),
    failed_checks: $failed,
    non_claims: [
      "Compression: br (brotli) binary cache transport is not implemented or claimed",
      "ssh-ng:// Nix daemon wire protocol and remote nix-daemon build multiplexing are outside scope",
      "Direct C++ Nix .nix language evaluation is not performed by Mantle (requires nix print-dev-env --json, foreign drv JSON, or cached FlakeDevShellLock)",
      "shellHook side-effect exports in mantle shell/develop execute in a dedicated hook subshell rather than mutating the parent process environment of -c commands"
    ]
  }
  ' \
  "$CHECKS_DIR/check_1_key_interop.json" \
  "$CHECKS_DIR/check_2_http_path_info.json" \
  "$CHECKS_DIR/check_3_http_store_ls.json" \
  "$CHECKS_DIR/check_4_http_copy_and_verify.json" \
  "$CHECKS_DIR/check_5_http_push_and_verify.json" \
  "$CHECKS_DIR/check_6_local_push_zstd_xz.json" \
  "$CHECKS_DIR/check_7_reverse_nix_to_mantle.json" \
  "$CHECKS_DIR/check_8_negative_trust.json" \
  "$CHECKS_DIR/check_9_nar_hash_and_ls_parity.json" \
  "$CHECKS_DIR/check_10_devshell_equivalence.json")

printf '%s\n' "$REPORT"
if [ -n "$OUT_FILE" ]; then
  printf '%s\n' "$REPORT" > "$OUT_FILE"
fi

FAILED_COUNT=$(printf '%s' "$REPORT" | jq '.failed_checks | length')
if [ "$FAILED_COUNT" -ne 0 ]; then
  exit 1
fi
exit 0
