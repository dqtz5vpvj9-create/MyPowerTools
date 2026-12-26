#!/usr/bin/env bash
set -euo pipefail

# Deterministic bottom-up macOS code-signing and optional notarization helper for Rust bundles.
# Refuses to run notarization with ad-hoc signatures or command-line secrets.
# Supports --dry-run to inspect every signing command without modifying the bundle or contacting Apple.

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"

BUNDLE=""
IDENTITY="-"
ENTITLEMENTS="$SCRIPT_DIR/MyPowerTools.entitlements"
NOTARIZE="0"
DRY_RUN="0"

usage() {
  cat <<'EOF'
Usage: sign-and-notarize.sh --bundle <path.app> [options]
  --bundle <path.app>        Target .app bundle
  --identity <id>            Codesign identity ('-' for ad-hoc, default: '-')
  --entitlements <plist>     Entitlements plist (default: MyPowerTools.entitlements)
  --notarize                 Submit, wait, staple, and validate (requires MPT_NOTARY_* env vars)
  --dry-run                  Print signing/notarization commands without executing them
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --bundle) BUNDLE="$2"; shift 2 ;;
    --identity) IDENTITY="$2"; shift 2 ;;
    --entitlements) ENTITLEMENTS="$2"; shift 2 ;;
    --notarize) NOTARIZE="1"; shift ;;
    --dry-run) DRY_RUN="1"; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

BUNDLE="${BUNDLE%/}"
if [ -z "$BUNDLE" ] || [ ! -d "$BUNDLE" ]; then
  echo "Bundle directory does not exist: $BUNDLE" >&2
  exit 1
fi
if [ ! -f "$ENTITLEMENTS" ]; then
  echo "Entitlements file does not exist: $ENTITLEMENTS" >&2
  exit 1
fi

run_cmd() {
  if [ "$DRY_RUN" = "1" ]; then
    printf 'DRY-RUN:'
    for arg in "$@"; do
      printf ' %q' "$arg"
    done
    printf '\n'
    return 0
  fi
  "$@"
}

run_codesign_retry() {
  if [ "$DRY_RUN" = "1" ]; then
    run_cmd "$@"
    return 0
  fi
  local attempt=1
  while true; do
    if "$@"; then
      return 0
    fi
    if [ "$attempt" -ge 3 ]; then
      return 1
    fi
    attempt=$((attempt + 1))
    sleep 0.25
  done
}

if [ "$DRY_RUN" != "1" ] && [ "$(uname -s)" != "Darwin" ]; then
  echo "codesign requires macOS. Use --dry-run to inspect the signing plan." >&2
  exit 1
fi

AD_HOC="0"
if [ "$IDENTITY" = "-" ]; then
  AD_HOC="1"
fi

sign_macho_file() {
  local target="$1"
  local is_dylib="$2"
  if [ "$DRY_RUN" = "1" ]; then
    run_cmd /usr/bin/codesign --remove-signature "$target"
  else
    /usr/bin/codesign --remove-signature "$target" >/dev/null 2>&1 || true
  fi
  if [ "$AD_HOC" = "1" ]; then
    run_codesign_retry /usr/bin/codesign --force --sign "$IDENTITY" --timestamp=none "$target"
  elif [ "$is_dylib" = "1" ]; then
    run_codesign_retry /usr/bin/codesign --force --sign "$IDENTITY" --timestamp "$target"
  else
    run_codesign_retry /usr/bin/codesign --force --sign "$IDENTITY" --timestamp \
      --options runtime --entitlements "$ENTITLEMENTS" "$target"
  fi
}

sign_bundle_tree() {
  local target_bundle="$1"
  local prune_helpers="$2"

  # 1. Sign loose dylibs deepest-first (never traverse symlinks, and prune Helpers/*.app
  #    when signing the outer bundle so already-signed helper seals are preserved).
  if [ "$prune_helpers" = "1" ] && [ -d "$target_bundle/Contents/MacOS/Helpers" ]; then
    while IFS= read -r dylib; do
      [ -n "$dylib" ] || continue
      sign_macho_file "$dylib" "1"
    done < <(find "$target_bundle/Contents" -path "$target_bundle/Contents/MacOS/Helpers" -prune -o -type f -name '*.dylib' -print | awk '{print length($0), $0}' | sort -rn | cut -d' ' -f2-)
  else
    while IFS= read -r dylib; do
      [ -n "$dylib" ] || continue
      sign_macho_file "$dylib" "1"
    done < <(find "$target_bundle/Contents" -type f -name '*.dylib' | awk '{print length($0), $0}' | sort -rn | cut -d' ' -f2-)
  fi

  # 2. Sign direct executables in Contents/MacOS (MyPowerTools, mpt-core, mpt-web,
  #    mpt-updater, mpt-capture) and Contents/MacOS/Cli (mpt, mpt-updater, mpt-transfer-mcp),
  #    explicitly excluding Helpers/*.app bundles already signed bottom-up.
  while IFS= read -r file; do
    [ -n "$file" ] || continue
    case "$file" in
      *.dylib) continue ;;
    esac
    if [ -x "$file" ]; then
      sign_macho_file "$file" "0"
    fi
  done < <(find "$target_bundle/Contents/MacOS" -maxdepth 2 -path "$target_bundle/Contents/MacOS/Helpers" -prune -o -type f -print | sort)

  # 3. Sign the bundle wrapper itself.
  if [ "$AD_HOC" = "1" ]; then
    run_codesign_retry /usr/bin/codesign --force --sign "$IDENTITY" --timestamp=none "$target_bundle"
  else
    run_codesign_retry /usr/bin/codesign --force --sign "$IDENTITY" --timestamp \
      --options runtime --entitlements "$ENTITLEMENTS" "$target_bundle"
  fi
}

# Bottom-up order: nested helper .app bundles before the outer .app bundle.
HELPERS_DIR="$BUNDLE/Contents/MacOS/Helpers"
if [ -d "$HELPERS_DIR" ]; then
  while IFS= read -r helper; do
    [ -n "$helper" ] || continue
    sign_bundle_tree "$helper" "0"
    run_cmd /usr/bin/codesign --verify --strict "$helper"
  done < <(find "$HELPERS_DIR" -maxdepth 1 -type d -name '*.app' | sort)
fi

sign_bundle_tree "$BUNDLE" "1"
run_cmd /usr/bin/codesign --verify --deep --strict "$BUNDLE"

if [ "$NOTARIZE" = "1" ]; then
  if [ "$AD_HOC" = "1" ]; then
    echo "Refusing to notarize an ad-hoc signed bundle. Supply a Developer ID Application identity." >&2
    exit 1
  fi
  if [ "$DRY_RUN" != "1" ]; then
    if [ -z "${MPT_NOTARY_APPLE_ID:-}" ] || [ -z "${MPT_NOTARY_TEAM_ID:-}" ] || [ -z "${MPT_NOTARY_PASSWORD:-}" ]; then
      echo "Notarization requires MPT_NOTARY_APPLE_ID, MPT_NOTARY_TEAM_ID, and MPT_NOTARY_PASSWORD env vars." >&2
      exit 1
    fi
  fi
  TMP_BASE="${TMPDIR:-/tmp}"
  SUBMIT_ZIP="${TMP_BASE%/}/mpt-notarize-$$.zip"
  trap 'rm -f "${SUBMIT_ZIP:-}"' EXIT
  run_cmd /usr/bin/ditto -c -k --keepParent "$BUNDLE" "$SUBMIT_ZIP"
  if [ "$DRY_RUN" = "1" ]; then
    run_cmd /usr/bin/xcrun notarytool submit "$SUBMIT_ZIP" \
      --apple-id "<MPT_NOTARY_APPLE_ID>" \
      --team-id "<MPT_NOTARY_TEAM_ID>" \
      --password "<MPT_NOTARY_PASSWORD>" \
      --wait
  else
    /usr/bin/xcrun notarytool submit "$SUBMIT_ZIP" \
      --apple-id "$MPT_NOTARY_APPLE_ID" \
      --team-id "$MPT_NOTARY_TEAM_ID" \
      --password "$MPT_NOTARY_PASSWORD" \
      --wait
  fi
  run_cmd /usr/bin/xcrun stapler staple "$BUNDLE"
  run_cmd /usr/bin/xcrun stapler validate "$BUNDLE"
fi
