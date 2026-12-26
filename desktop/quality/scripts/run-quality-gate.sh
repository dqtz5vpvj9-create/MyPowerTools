#!/usr/bin/env bash
# Read-only, least-privilege MyPowerTools Rust desktop quality gate wrapper for macOS/Linux.
# Never deploys, terminates processes, persists services/timers, or launches installed apps.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../../.." && pwd)"
MANIFEST="${REPO_ROOT}/desktop/quality/Cargo.toml"

MODE="offline-check"
OUTPUT=""
TARGET_ROOT=""
SCENARIO="idle-baseline"
WARMUP_SECS="60"
DURATION_SECS="120"
INTERVAL_SECS="5"
RELEASE_DIR=""
BASELINE=""
CANDIDATE=""
MD_OUTPUT=""
PROFILE="ci-offline"
RUN_TESTS="0"
ALLOW_DIAGNOSTIC="0"
ENFORCE_RESIDENT="0"
DRY_RUN="0"
ERROR_ACCEPT_ARGS=()

while [ "$#" -gt 0 ]; do
  case "$1" in
    --mode) MODE="$2"; shift 2 ;;
    --repo-root) REPO_ROOT="$2"; MANIFEST="${REPO_ROOT}/desktop/quality/Cargo.toml"; shift 2 ;;
    --manifest-path) MANIFEST="$2"; shift 2 ;;
    --output) OUTPUT="$2"; shift 2 ;;
    --target-root) TARGET_ROOT="$2"; shift 2 ;;
    --scenario) SCENARIO="$2"; shift 2 ;;
    --warmup-secs) WARMUP_SECS="$2"; shift 2 ;;
    --duration-secs) DURATION_SECS="$2"; shift 2 ;;
    --interval-secs) INTERVAL_SECS="$2"; shift 2 ;;
    --release-dir) RELEASE_DIR="$2"; shift 2 ;;
    --baseline) BASELINE="$2"; shift 2 ;;
    --candidate) CANDIDATE="$2"; shift 2 ;;
    --markdown-output) MD_OUTPUT="$2"; shift 2 ;;
    --profile) PROFILE="$2"; shift 2 ;;
    --accept-snapshot-error) ERROR_ACCEPT_ARGS+=("--accept-snapshot-error" "$2"); shift 2 ;;
    --accept-snapshot-error-reason) ERROR_ACCEPT_ARGS+=("--accept-snapshot-error-reason" "$2"); shift 2 ;;
    --run-tests) RUN_TESTS="1"; shift ;;
    --allow-diagnostic) ALLOW_DIAGNOSTIC="1"; shift ;;
    --enforce-resident) ENFORCE_RESIDENT="1"; shift ;;
    --dry-run) DRY_RUN="1"; shift ;;
    *) echo "error: unknown option '$1'" >&2; exit 2 ;;
  esac
done

run_cmd() {
  if [ "${DRY_RUN}" = "1" ]; then
    printf '[dry-run]'
    for a in "$@"; do printf ' %q' "$a"; done
    printf '\n'
    return 0
  fi
  "$@"
}

if [ "${RUN_TESTS}" = "1" ]; then
  run_cmd cargo test --offline --manifest-path "${MANIFEST}"
fi

CMD=(cargo run --offline --quiet --manifest-path "${MANIFEST}" --)

case "${MODE}" in
  offline-check)
    CMD+=(check-workspace --repo-root "${REPO_ROOT}")
    [ -n "${OUTPUT}" ] && CMD+=(--output "${OUTPUT}")
    ;;
  snapshot)
    CMD+=(snapshot --no-elevate)
    [ -n "${TARGET_ROOT}" ] && CMD+=(--target-root "${TARGET_ROOT}")
    [ -n "${OUTPUT}" ] && CMD+=(--output "${OUTPUT}")
    [ "${#ERROR_ACCEPT_ARGS[@]}" -gt 0 ] && CMD+=("${ERROR_ACCEPT_ARGS[@]}")
    ;;
  measure)
    if [ -z "${OUTPUT}" ]; then
      echo "error: --output is required for --mode measure" >&2
      exit 2
    fi
    CMD+=(measure --no-elevate --scenario "${SCENARIO}" --warmup-secs "${WARMUP_SECS}" --duration-secs "${DURATION_SECS}" --interval-secs "${INTERVAL_SECS}" --mac-min-duration-secs 120 --output "${OUTPUT}")
    [ -n "${TARGET_ROOT}" ] && CMD+=(--target-root "${TARGET_ROOT}")
    [ "${ENFORCE_RESIDENT}" = "1" ] && CMD+=(--enforce-resident)
    [ "${ALLOW_DIAGNOSTIC}" = "1" ] && CMD+=(--allow-diagnostic)
    [ "${#ERROR_ACCEPT_ARGS[@]}" -gt 0 ] && CMD+=("${ERROR_ACCEPT_ARGS[@]}")
    ;;
  compare)
    if [ -z "${BASELINE}" ] || [ -z "${CANDIDATE}" ]; then
      echo "error: --baseline and --candidate are required for --mode compare" >&2
      exit 2
    fi
    CMD+=(compare --baseline "${BASELINE}" --candidate "${CANDIDATE}")
    [ -n "${OUTPUT}" ] && CMD+=(--output "${OUTPUT}")
    [ -n "${MD_OUTPUT}" ] && CMD+=(--markdown-output "${MD_OUTPUT}")
    [ "${ALLOW_DIAGNOSTIC}" = "1" ] && CMD+=(--allow-diagnostic)
    ;;
  audit-release)
    if [ -z "${RELEASE_DIR}" ]; then
      echo "error: --release-dir is required for --mode audit-release" >&2
      exit 2
    fi
    CMD+=(audit-release --release-dir "${RELEASE_DIR}" --platform macos --strict)
    [ -n "${OUTPUT}" ] && CMD+=(--output "${OUTPUT}")
    ;;
  gate)
    CMD+=(gate --profile "${PROFILE}")
    [ "${ALLOW_DIAGNOSTIC}" = "1" ] && CMD+=(--allow-diagnostic)
    [ -n "${OUTPUT}" ] && CMD+=(--output "${OUTPUT}")
    ;;
  *)
    echo "error: unknown mode '${MODE}'" >&2
    exit 2
    ;;
esac

run_cmd "${CMD[@]}"
