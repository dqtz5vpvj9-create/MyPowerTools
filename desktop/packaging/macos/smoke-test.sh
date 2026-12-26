#!/usr/bin/env bash
set -euo pipefail

# Non-destructive staging smoke test for macOS 13+ Rust bundles.
# Validates real .app layout (including mpt-capture), helper identities, entitlements,
# dry-run signing/install/uninstall plans, opt-in LaunchAgent plist lifecycle (--no-load),
# and macOS 13+ OTA feed isolation using isolated temporary directories ONLY.
#
# Never executes the app binaries, never signs, never calls launchctl, never touches
# user data, and never modifies legacy macOS 12 or Windows OTA feeds.

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"

APP_BUNDLE=""
INSTALLER_BUNDLE=""
ARCH=""
VERSION=""
OTA_FEED=""
VERIFY_SIGNATURE="0"
CHECK_LINKAGE="0"

usage() {
  cat <<'EOF'
Usage: smoke-test.sh --app <MyPowerTools.app> [options]
  --app <path>                Staged MyPowerTools.app bundle (required)
  --installer <path>          Optional staged MyPowerTools Installer.app bundle
  --arch <arm64|x64>          Target architecture for checks and OTA fixture (required for OTA check)
  --version <X.Y.Z>           Expected bundle version override
  --ota-feed <path>           Optional existing macOS 13+ feed JSON to validate
  --verify-signature          Forward --verify-signature to validate-bundle.sh (macOS only)
  --check-linkage             Forward --check-linkage to validate-bundle.sh (macOS only)
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --app) APP_BUNDLE="$2"; shift 2 ;;
    --installer) INSTALLER_BUNDLE="$2"; shift 2 ;;
    --arch) ARCH="$2"; shift 2 ;;
    --version) VERSION="$2"; shift 2 ;;
    --ota-feed) OTA_FEED="$2"; shift 2 ;;
    --verify-signature) VERIFY_SIGNATURE="1"; shift ;;
    --check-linkage) CHECK_LINKAGE="1"; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

if [ -z "$APP_BUNDLE" ] || [ ! -d "$APP_BUNDLE" ]; then
  echo "App bundle does not exist: $APP_BUNDLE" >&2
  exit 1
fi
if [ -n "$ARCH" ] && [ "$ARCH" != "arm64" ] && [ "$ARCH" != "x64" ]; then
  echo "Invalid --arch '$ARCH' (expected arm64 or x64)." >&2
  exit 2
fi

SMOKE_TMP="$(mktemp -d "${TMPDIR:-/tmp}/mpt-macos-smoke.XXXXXX")"
trap 'rm -rf "$SMOKE_TMP"' EXIT

TMP_APPS="$SMOKE_TMP/Applications"
TMP_DATA="$SMOKE_TMP/Library/Application Support/MyPowerTools"
TMP_AGENTS="$SMOKE_TMP/Library/LaunchAgents"
TMP_LOGS="$SMOKE_TMP/Library/Logs/MyPowerTools"
TMP_RELEASE="$SMOKE_TMP/release"
mkdir -p "$TMP_APPS" "$TMP_DATA" "$TMP_AGENTS" "$TMP_LOGS" "$TMP_RELEASE"
printf '{"theme":"dark"}\n' > "$TMP_DATA/settings.json"

# 1. Validate MyPowerTools.app without running it.
VAL_ARGS=(--app "$APP_BUNDLE")
[ -n "$ARCH" ] && VAL_ARGS+=(--arch "$ARCH")
[ -n "$VERSION" ] && VAL_ARGS+=(--version "$VERSION")
[ -n "$OTA_FEED" ] && VAL_ARGS+=(--check-ota-feed "$OTA_FEED")
[ "$VERIFY_SIGNATURE" = "1" ] && VAL_ARGS+=(--verify-signature)
[ "$CHECK_LINKAGE" = "1" ] && VAL_ARGS+=(--check-linkage)
"$SCRIPT_DIR/validate-bundle.sh" "${VAL_ARGS[@]}"

# 2. Optional validation of standalone MyPowerTools Installer.app.
if [ -n "$INSTALLER_BUNDLE" ]; then
  INST_ARGS=(--installer "$INSTALLER_BUNDLE")
  [ -n "$ARCH" ] && INST_ARGS+=(--arch "$ARCH")
  [ -n "$VERSION" ] && INST_ARGS+=(--version "$VERSION")
  [ "$VERIFY_SIGNATURE" = "1" ] && INST_ARGS+=(--verify-signature)
  [ "$CHECK_LINKAGE" = "1" ] && INST_ARGS+=(--check-linkage)
  "$SCRIPT_DIR/validate-bundle.sh" "${INST_ARGS[@]}"
fi

# 3. Validate hardened-runtime entitlements contain no legacy .NET relaxations.
python3 - "$SCRIPT_DIR/MyPowerTools.entitlements" <<'PY'
import plistlib, sys
with open(sys.argv[1], "rb") as fh:
    ent = plistlib.load(fh)
forbidden = (
    "com.apple.security.cs.allow-jit",
    "com.apple.security.cs.allow-unsigned-executable-memory",
    "com.apple.security.cs.disable-library-validation",
)
hits = [k for k in forbidden if ent.get(k)]
if hits:
    raise SystemExit(f"Forbidden legacy .NET entitlements present: {hits}")
PY

# 4. Dry-run signing plan (never signs, never contacts Apple).
"$SCRIPT_DIR/sign-and-notarize.sh" \
  --bundle "$APP_BUNDLE" \
  --identity "Developer ID Application: DryRun Check" \
  --notarize \
  --dry-run >/dev/null

# 5. Dry-run installer (verify default is opt-in preserve-existing) and uninstaller.
INSTALL_PLAN="$("$SCRIPT_DIR/install-macos.sh" \
  --source-app "$APP_BUNDLE" \
  --applications-root "$TMP_APPS" \
  --data-root "$TMP_DATA" \
  --launch-agents-root "$TMP_AGENTS" \
  --logs-root "$TMP_LOGS" \
  --dry-run)"
printf '%s\n' "$INSTALL_PLAN" | grep -q 'policy=opt-in-preserve-existing'

"$SCRIPT_DIR/uninstall-macos.sh" \
  --applications-root "$TMP_APPS" \
  --data-root "$TMP_DATA" \
  --launch-agents-root "$TMP_AGENTS" \
  --logs-root "$TMP_LOGS" \
  --dry-run >/dev/null

# 6. Opt-in LaunchAgent lifecycle smoke test using isolated temp dir (--no-load).
BEFORE_JSON="$("$SCRIPT_DIR/manage-launch-agent.sh" status \
  --app "$APP_BUNDLE" \
  --data-root "$TMP_DATA" \
  --launch-agents-root "$TMP_AGENTS" \
  --logs-root "$TMP_LOGS" \
  --no-load --json)"
python3 - "$BEFORE_JSON" <<'PY'
import json, sys
if json.loads(sys.argv[1])["enabled"] is not False:
    raise SystemExit("Fresh LaunchAgent state must start disabled (user opt-in).")
PY

"$SCRIPT_DIR/manage-launch-agent.sh" enable \
  --app "$APP_BUNDLE" \
  --data-root "$TMP_DATA" \
  --launch-agents-root "$TMP_AGENTS" \
  --logs-root "$TMP_LOGS" \
  --no-load --json >/dev/null

PLIST_FILE="$TMP_AGENTS/com.mypowertools.runner.plist"
python3 - "$PLIST_FILE" "$APP_BUNDLE" "$TMP_DATA" <<'PY'
import plistlib, sys
plist_path, app_bundle, data_root = sys.argv[1:4]
with open(plist_path, "rb") as fh:
    pl = plistlib.load(fh)
expected_args = [
    app_bundle.rstrip("/") + "/Contents/MacOS/mpt-core",
    "--data-root",
    data_root.rstrip("/"),
]
if pl.get("ProgramArguments") != expected_args:
    raise SystemExit(f"Unexpected LaunchAgent args: {pl.get('ProgramArguments')!r} != {expected_args!r}")
for forbidden in ("--modules", "--deploy-root"):
    if forbidden in pl.get("ProgramArguments", []):
        raise SystemExit(f"Legacy unsupported mpt-core flag in LaunchAgent: {forbidden}")
PY

"$SCRIPT_DIR/manage-launch-agent.sh" disable \
  --app "$APP_BUNDLE" \
  --data-root "$TMP_DATA" \
  --launch-agents-root "$TMP_AGENTS" \
  --logs-root "$TMP_LOGS" \
  --no-load --json >/dev/null

if [ -e "$PLIST_FILE" ]; then
  echo "LaunchAgent plist remained after disable: $PLIST_FILE" >&2
  exit 1
fi
if [ ! -f "$TMP_DATA/settings.json" ]; then
  echo "User data was not preserved after LaunchAgent disable." >&2
  exit 1
fi

# 7. OTA asset separation smoke check using a synthetic local zip (does not run ditto/signing).
TEST_ARCH="${ARCH:-arm64}"
python3 - "$TMP_RELEASE/MyPowerTools-macos13-$TEST_ARCH.zip" <<'PY'
import sys, zipfile
with zipfile.ZipFile(sys.argv[1], "w") as zf:
    zf.writestr("placeholder.txt", "smoke-fixture")
PY
"$SCRIPT_DIR/release-ota.sh" \
  --arch "$TEST_ARCH" \
  --app "$APP_BUNDLE" \
  --channel local \
  --output-dir "$TMP_RELEASE" \
  --allow-unsigned \
  --skip-archive >/dev/null

EXPECTED_FEED="$TMP_RELEASE/channel-local-macos13-$TEST_ARCH.json"
[ -f "$EXPECTED_FEED" ] || { echo "Missing expected feed: $EXPECTED_FEED" >&2; exit 1; }
for legacy in \
  "$TMP_RELEASE/channel-local.json" \
  "$TMP_RELEASE/channel-local-web.json" \
  "$TMP_RELEASE/channel-local-osx-arm64.json" \
  "$TMP_RELEASE/channel-local-osx-x64.json"; do
  if [ -e "$legacy" ]; then
    echo "Legacy feed file must not be produced: $legacy" >&2
    exit 1
  fi
done

printf 'SMOKE OK: %s (arch=%s)\n' "$APP_BUNDLE" "$TEST_ARCH"
