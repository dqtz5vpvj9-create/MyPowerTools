#!/usr/bin/env bash
# A/B performance comparison wrapper for macOS/Linux (read-only, no launch/kill/deploy/persist).
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
GATE_SCRIPT="${SCRIPT_DIR}/run-quality-gate.sh"

MODE="compare"
BASELINE=""
CANDIDATE=""
OUTPUT_JSON=""
OUTPUT_MD=""
SCENARIO="idle-baseline"
WARMUP_SECS="60"
DURATION_SECS="120"
INTERVAL_SECS="5"
TARGET_ROOT=""
ALLOW_DIAGNOSTIC="0"
DRY_RUN="0"

while [ "$#" -gt 0 ]; do
  case "$1" in
    --mode) MODE="$2"; shift 2 ;;
    --baseline) BASELINE="$2"; shift 2 ;;
    --candidate) CANDIDATE="$2"; shift 2 ;;
    --output-json) OUTPUT_JSON="$2"; shift 2 ;;
    --output-md) OUTPUT_MD="$2"; shift 2 ;;
    --scenario) SCENARIO="$2"; shift 2 ;;
    --warmup-secs) WARMUP_SECS="$2"; shift 2 ;;
    --duration-secs) DURATION_SECS="$2"; shift 2 ;;
    --interval-secs) INTERVAL_SECS="$2"; shift 2 ;;
    --target-root) TARGET_ROOT="$2"; shift 2 ;;
    --allow-diagnostic) ALLOW_DIAGNOSTIC="1"; shift ;;
    --dry-run) DRY_RUN="1"; shift ;;
    *) echo "error: unknown option '$1'" >&2; exit 2 ;;
  esac
done

ARGS=()
case "${MODE}" in
  measure-side)
    if [ -z "${OUTPUT_JSON}" ]; then
      echo "error: --output-json is required for --mode measure-side" >&2
      exit 2
    fi
    ARGS+=(--mode measure --scenario "${SCENARIO}" --warmup-secs "${WARMUP_SECS}" --duration-secs "${DURATION_SECS}" --interval-secs "${INTERVAL_SECS}" --output "${OUTPUT_JSON}")
    [ -n "${TARGET_ROOT}" ] && ARGS+=(--target-root "${TARGET_ROOT}")
    ;;
  compare)
    if [ -z "${BASELINE}" ] || [ -z "${CANDIDATE}" ]; then
      echo "error: --baseline and --candidate are required for --mode compare" >&2
      exit 2
    fi
    ARGS+=(--mode compare --baseline "${BASELINE}" --candidate "${CANDIDATE}")
    [ -n "${OUTPUT_JSON}" ] && ARGS+=(--output "${OUTPUT_JSON}")
    [ -n "${OUTPUT_MD}" ] && ARGS+=(--markdown-output "${OUTPUT_MD}")
    ;;
  *)
    echo "error: unknown mode '${MODE}'" >&2
    exit 2
    ;;
esac

[ "${ALLOW_DIAGNOSTIC}" = "1" ] && ARGS+=(--allow-diagnostic)
[ "${DRY_RUN}" = "1" ] && ARGS+=(--dry-run)
exec bash "${GATE_SCRIPT}" "${ARGS[@]}"
