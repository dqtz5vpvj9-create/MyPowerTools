#!/usr/bin/env bash
# Single-shot, non-persistent 100-navigation and 24-hour soak hook helper for macOS/Linux.
# Never installs background daemons or timers, and never launches or kills MyPowerTools.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../../.." && pwd)"
MANIFEST="${REPO_ROOT}/desktop/quality/Cargo.toml"

ACTION=""
INPUT_FILE=""
PLAN_OUTPUT=""
CHECKPOINT_FILE=""
OUTPUT_PATH=""
SCENARIO="idle-baseline"
ALLOW_DIAGNOSTIC="0"
DRY_RUN="0"

while [ "$#" -gt 0 ]; do
  case "$1" in
    --action) ACTION="$2"; shift 2 ;;
    --manifest-path) MANIFEST="$2"; shift 2 ;;
    --input) INPUT_FILE="$2"; shift 2 ;;
    --plan-output) PLAN_OUTPUT="$2"; shift 2 ;;
    --checkpoint-file) CHECKPOINT_FILE="$2"; shift 2 ;;
    --output) OUTPUT_PATH="$2"; shift 2 ;;
    --scenario) SCENARIO="$2"; shift 2 ;;
    --allow-diagnostic) ALLOW_DIAGNOSTIC="1"; shift ;;
    --dry-run) DRY_RUN="1"; shift ;;
    *) echo "error: unknown option '$1'" >&2; exit 2 ;;
  esac
done

CMD=(cargo run --offline --quiet --manifest-path "${MANIFEST}" --)

case "${ACTION}" in
  nav-analyze)
    [ -z "${INPUT_FILE}" ] && { echo "error: --input required" >&2; exit 2; }
    CMD+=(nav-hook --input "${INPUT_FILE}")
    [ "${ALLOW_DIAGNOSTIC}" = "1" ] && CMD+=(--allow-diagnostic)
    ;;
  soak-init)
    { [ -z "${PLAN_OUTPUT}" ] || [ -z "${CHECKPOINT_FILE}" ]; } && { echo "error: --plan-output and --checkpoint-file required" >&2; exit 2; }
    CMD+=(soak-hook --mode init --plan-output "${PLAN_OUTPUT}" --checkpoint-file "${CHECKPOINT_FILE}" --scenario "${SCENARIO}")
    ;;
  soak-checkpoint)
    { [ -z "${INPUT_FILE}" ] || [ -z "${CHECKPOINT_FILE}" ]; } && { echo "error: --input and --checkpoint-file required" >&2; exit 2; }
    CMD+=(soak-hook --mode checkpoint --input-report "${INPUT_FILE}" --checkpoint-file "${CHECKPOINT_FILE}")
    ;;
  soak-analyze)
    [ -z "${CHECKPOINT_FILE}" ] && { echo "error: --checkpoint-file required" >&2; exit 2; }
    CMD+=(soak-hook --mode analyze --checkpoint-file "${CHECKPOINT_FILE}")
    [ "${ALLOW_DIAGNOSTIC}" = "1" ] && CMD+=(--allow-diagnostic)
    ;;
  *)
    echo "error: --action must be nav-analyze|soak-init|soak-checkpoint|soak-analyze" >&2
    exit 2
    ;;
esac

[ -n "${OUTPUT_PATH}" ] && CMD+=(--output "${OUTPUT_PATH}")

if [ "${DRY_RUN}" = "1" ]; then
  printf '[dry-run]'
  for a in "${CMD[@]}"; do printf ' %q' "$a"; done
  printf '\n'
  exit 0
fi

"${CMD[@]}"
