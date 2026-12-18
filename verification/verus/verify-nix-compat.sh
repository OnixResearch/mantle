#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
RECEIPT_PATH="${SCRIPT_DIR}/nix-compat-receipt.json"
DEFAULT_VERUS_BIN="/nix/store/01xldjq2qkr0xamww5id6w6mmmyjgj53-octet-production-verus-0.2026.05.17.e479cce/bin/verus"

MODE="emit"
if [[ "${1:-}" == "--check" ]]; then
  MODE="check"
elif [[ "${1:-}" == "--emit" || -z "${1:-}" ]]; then
  MODE="emit"
else
  echo "Usage: $0 [--emit|--check]" >&2
  exit 2
fi

if [[ -n "${VERUS_BIN:-}" ]]; then
  VERUS="${VERUS_BIN}"
elif command -v verus >/dev/null 2>&1; then
  VERUS="$(command -v verus)"
elif [[ -x "${DEFAULT_VERUS_BIN}" ]]; then
  VERUS="${DEFAULT_VERUS_BIN}"
else
  echo "ERROR: verus binary not found (set VERUS_BIN or install verus)" >&2
  exit 1
fi

PROOF_FILES=(
  "nix_cache_protocol_proof.rs"
  "nix_develop_isolation_proof.rs"
  "nix_ca_realisation_proof.rs"
)

# Forbidden proof-bypass / cheat tokens (zero tolerance)
FORBIDDEN_REGEX='(\bassume\s*\(|\badmit\s*\(|external_body|verifier::external|assume_specification|\bunsafe\b)'

verus_version_raw="$("${VERUS}" --version 2>&1)"
verus_version="$(printf '%s\n' "${verus_version_raw}" | sed -nE 's/^[[:space:]]*Version:[[:space:]]*([^[:space:]]+).*/\1/p' | head -n 1)"
verus_toolchain="$(printf '%s\n' "${verus_version_raw}" | sed -nE 's/^[[:space:]]*Toolchain:[[:space:]]*([^[:space:]]+).*/\1/p' | head -n 1)"
verus_version="${verus_version:-unknown}"
verus_toolchain="${verus_toolchain:-unknown}"

total_verified=0
total_errors=0
file_json_entries=()

for fname in "${PROOF_FILES[@]}"; do
  fpath="${SCRIPT_DIR}/${fname}"
  if [[ ! -f "${fpath}" ]]; then
    echo "ERROR: missing proof file: ${fpath}" >&2
    exit 1
  fi

  # 1. Zero-cheat static audit
  if grep -En "${FORBIDDEN_REGEX}" "${fpath}" >&2; then
    echo "ERROR: forbidden proof bypass token detected in ${fname}" >&2
    exit 1
  fi

  # 2. Compute SHA-256
  sha256_line="$(sha256sum "${fpath}")"
  sha256="${sha256_line%%[[:space:]]*}"

  # 3. Run Verus live
  echo "Verifying ${fname}..."
  if ! verus_out="$("${VERUS}" "${fpath}" 2>&1)"; then
    printf '%s\n' "${verus_out}" >&2
    echo "ERROR: Verus verification failed for ${fname}" >&2
    exit 1
  fi
  printf '%s\n' "${verus_out}"

  summary_line="$(printf '%s\n' "${verus_out}" | grep -E 'verification results:: [0-9]+ verified, [0-9]+ errors' | tail -n 1 || true)"
  if [[ -z "${summary_line}" ]]; then
    echo "ERROR: could not parse Verus summary line for ${fname}" >&2
    exit 1
  fi

  verified="$(printf '%s\n' "${summary_line}" | sed -E 's/.*verification results:: ([0-9]+) verified, ([0-9]+) errors.*/\1/')"
  errors="$(printf '%s\n' "${summary_line}" | sed -E 's/.*verification results:: ([0-9]+) verified, ([0-9]+) errors.*/\2/')"

  if [[ "${errors}" -ne 0 || "${verified}" -le 0 ]]; then
    echo "ERROR: invalid verification counts for ${fname}: verified=${verified}, errors=${errors}" >&2
    exit 1
  fi

  total_verified=$((total_verified + verified))
  total_errors=$((total_errors + errors))

  entry="$(printf '    {\n      "file": "verification/verus/%s",\n      "sha256": "%s",\n      "verified": %d,\n      "errors": %d,\n      "cheat_tokens_found": 0\n    }' \
    "${fname}" "${sha256}" "${verified}" "${errors}")"
  file_json_entries+=("${entry}")
done

joined_entries=""
for idx in "${!file_json_entries[@]}"; do
  if [[ "${idx}" -gt 0 ]]; then
    joined_entries+=$',\n'
  fi
  joined_entries+="${file_json_entries[$idx]}"
done

generated_json="$(cat <<EOF
{
  "schema": "mantle.verus.nix_compat_receipt.v1",
  "verus_version": "${verus_version}",
  "rust_toolchain": "${verus_toolchain}",
  "zero_cheat_verified": true,
  "forbidden_tokens_checked": [
    "assume(",
    "admit(",
    "external_body",
    "verifier::external",
    "assume_specification",
    "unsafe"
  ],
  "totals": {
    "files": ${#PROOF_FILES[@]},
    "verified": ${total_verified},
    "errors": ${total_errors},
    "cheat_tokens_found": 0
  },
  "proofs": [
${joined_entries}
  ]
}
EOF
)"

if [[ "${MODE}" == "emit" ]]; then
  printf '%s\n' "${generated_json}" > "${RECEIPT_PATH}"
  echo "Emitted receipt: ${RECEIPT_PATH} (${total_verified} verified, ${total_errors} errors, 0 cheat tokens)"
else
  if [[ ! -f "${RECEIPT_PATH}" ]]; then
    echo "ERROR: receipt not found at ${RECEIPT_PATH} (run without --check to emit)" >&2
    exit 1
  fi
  if ! diff -u "${RECEIPT_PATH}" <(printf '%s\n' "${generated_json}"); then
    echo "ERROR: nix-compat-receipt.json does not match live Verus verification!" >&2
    exit 1
  fi
  echo "Receipt verified: ${RECEIPT_PATH} matches live Verus run (${total_verified} verified, ${total_errors} errors, 0 cheat tokens)"
fi
