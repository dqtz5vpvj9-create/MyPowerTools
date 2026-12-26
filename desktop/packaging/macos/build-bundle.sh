#!/usr/bin/env bash
set -euo pipefail

# Assembles MyPowerTools.app for macOS 13+ (arm64 or x64) from prebuilt Rust binaries,
# including the required mpt-capture executable built via:
#   cargo build -p mpt-screenshot --features capture-bin --bin mpt-capture
#
# Places colocated binaries under Contents/MacOS/ (required by desktop external::sibling,
# core runtime::launch, and mpt-screenshot locate_capture_binary) alongside Cli/ and
# Helpers/*.app identity bundles. No .NET runtime, no deployment, and no signing unless
# --sign-identity is passed explicitly.

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"

ARCH="arm64"
PROFILE="release"
VERSION=""
BIN_DIR=""
CAPTURE_BIN=""
OUTPUT_ROOT=""
MODULES_DIR=""
SERVICE_UNITS_DIR=""
SCHEMAS_DIR=""
SIGN_IDENTITY=""
INCLUDE_OPTIONAL_HELPERS="0"

usage() {
  cat <<'EOF'
Usage: build-bundle.sh [options]
  --arch <arm64|x64>              Target architecture (default: arm64)
  --profile <release|debug>       Cargo profile (default: release)
  --version <X.Y.Z>               Version override (default: version.json)
  --bin-dir <dir>                 Directory containing Rust binaries
  --capture-bin <path>            Optional explicit path to mpt-capture binary
  --output-root <dir>             Output directory (default: artifacts/publish/macos13-<arch>)
  --modules-dir <dir>             Optional modules payload directory
  --service-units-dir <dir>       Optional ServiceUnits payload directory
  --schemas-dir <dir>             Optional schemas payload directory
  --include-optional-helpers      Also materialize preserved ServiceManager/Shell/RemoteNotifications helper identities
  --sign-identity <id>            Opt-in codesign identity (calls sign-and-notarize.sh)
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --arch) ARCH="$2"; shift 2 ;;
    --profile) PROFILE="$2"; shift 2 ;;
    --version) VERSION="$2"; shift 2 ;;
    --bin-dir) BIN_DIR="$2"; shift 2 ;;
    --capture-bin) CAPTURE_BIN="$2"; shift 2 ;;
    --output-root) OUTPUT_ROOT="$2"; shift 2 ;;
    --modules-dir) MODULES_DIR="$2"; shift 2 ;;
    --service-units-dir) SERVICE_UNITS_DIR="$2"; shift 2 ;;
    --schemas-dir) SCHEMAS_DIR="$2"; shift 2 ;;
    --include-optional-helpers) INCLUDE_OPTIONAL_HELPERS="1"; shift ;;
    --sign-identity) SIGN_IDENTITY="$2"; shift 2 ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

case "$ARCH" in
  arm64) RUST_TARGET="aarch64-apple-darwin" ;;
  x64) RUST_TARGET="x86_64-apple-darwin" ;;
  *) echo "Invalid --arch '$ARCH' (expected arm64 or x64)" >&2; exit 2 ;;
esac

case "$PROFILE" in
  release|debug) ;;
  *) echo "Invalid --profile '$PROFILE' (expected release or debug)" >&2; exit 2 ;;
esac

if [ -z "$VERSION" ]; then
  VERSION="$(python3 - "$REPO_ROOT/version.json" <<'PY'
import json, sys
with open(sys.argv[1], "r", encoding="utf-8") as fh:
    print(json.load(fh)["version"])
PY
)"
fi

if ! printf '%s' "$VERSION" | grep -Eq '^[0-9]+\.[0-9]+\.[0-9]+$'; then
  echo "Invalid version '$VERSION' (expected X.Y.Z)" >&2
  exit 2
fi

if [ -z "$BIN_DIR" ]; then
  if [ -d "$REPO_ROOT/desktop/target/$RUST_TARGET/$PROFILE" ]; then
    BIN_DIR="$REPO_ROOT/desktop/target/$RUST_TARGET/$PROFILE"
  else
    BIN_DIR="$REPO_ROOT/target/$RUST_TARGET/$PROFILE"
  fi
fi

if [ -z "$CAPTURE_BIN" ]; then
  CAPTURE_BIN="$BIN_DIR/mpt-capture"
fi

if [ -z "$OUTPUT_ROOT" ]; then
  OUTPUT_ROOT="$REPO_ROOT/artifacts/publish/macos13-$ARCH"
fi

for required_bin in MyPowerTools mpt-core mpt mpt-transfer-mcp mpt-web mpt-updater; do
  if [ ! -f "$BIN_DIR/$required_bin" ]; then
    echo "Missing required Rust binary: $BIN_DIR/$required_bin" >&2
    exit 1
  fi
done

if [ ! -f "$CAPTURE_BIN" ]; then
  echo "Missing required mpt-capture binary: $CAPTURE_BIN" >&2
  echo "Build it with: cargo build --target $RUST_TARGET $([ "$PROFILE" = "release" ] && echo --release) -p mpt-screenshot --features capture-bin --bin mpt-capture" >&2
  exit 1
fi

stamp_plist() {
  local src="$1"
  local dst="$2"
  local ver="$3"
  mkdir -p "$(dirname "$dst")"
  python3 - "$src" "$dst" "$ver" <<'PY'
import plistlib, re, sys
from xml.sax.saxutils import escape
src, dst, ver = sys.argv[1], sys.argv[2], sys.argv[3]
with open(src, "r", encoding="utf-8") as fh:
    text = fh.read()
for key in ("CFBundleShortVersionString", "CFBundleVersion"):
    pattern = rf"(<key>{key}</key>\s*<string>)[^<]*(</string>)"
    text, count = re.subn(pattern, lambda m: f"{m.group(1)}{escape(ver)}{m.group(2)}", text, count=1)
    if count != 1:
        raise SystemExit(f"Could not stamp {key} in {src}")
parsed = plistlib.loads(text.encode("utf-8"))
if parsed.get("CFBundleShortVersionString") != ver or parsed.get("CFBundleVersion") != ver:
    raise SystemExit(f"Version verification failed after stamping {src}")
with open(dst, "w", encoding="utf-8") as fh:
    fh.write(text)
PY
}

render_icns() {
  local svg="$1"
  local work="$2"
  local dst="$3"
  local png="$work/MyPowerTools-1024.png"
  local iconset="$work/MyPowerTools.iconset"
  if [ "$(uname -s)" != "Darwin" ] || [ ! -f "$svg" ]; then
    echo "note: skipping .icns rendering (requires macOS and $svg)" >&2
    return 0
  fi
  mkdir -p "$iconset"
  if ! /usr/bin/sips -s format png "$svg" --out "$png" >/dev/null 2>&1; then
    /usr/bin/qlmanage -t -s 1024 -o "$work" "$svg" >/dev/null 2>&1
    mv "$work/$(basename "$svg").png" "$png"
  fi
  for entry in \
    "16:icon_16x16.png" \
    "32:icon_16x16@2x.png" \
    "32:icon_32x32.png" \
    "64:icon_32x32@2x.png" \
    "128:icon_128x128.png" \
    "256:icon_128x128@2x.png" \
    "256:icon_256x256.png" \
    "512:icon_256x256@2x.png" \
    "512:icon_512x512.png" \
    "1024:icon_512x512@2x.png"; do
    size="${entry%%:*}"
    name="${entry#*:}"
    /usr/bin/sips -z "$size" "$size" "$png" --out "$iconset/$name" >/dev/null
  done
  /usr/bin/iconutil -c icns "$iconset" -o "$dst"
}

copy_helper() {
  local bundle_name="$1"
  local plist_file="$2"
  local executable="$3"
  local helper_root="$HELPERS_ROOT/$bundle_name"
  local helper_contents="$helper_root/Contents"
  local helper_macos="$helper_contents/MacOS"
  local helper_resources="$helper_contents/Resources"
  mkdir -p "$helper_macos" "$helper_resources"
  cp "$BIN_DIR/$executable" "$helper_macos/$executable"
  chmod 755 "$helper_macos/$executable"
  stamp_plist "$SCRIPT_DIR/Helpers/$plist_file" "$helper_contents/Info.plist" "$VERSION"
  cp "$SCRIPT_DIR/PkgInfo" "$helper_contents/PkgInfo"
  if [ -f "$RESOURCES_ROOT/MyPowerTools.icns" ]; then
    cp "$RESOURCES_ROOT/MyPowerTools.icns" "$helper_resources/MyPowerTools.icns"
  fi
}

normalize_output_root() {
  local raw="$1"
  while true; do
    if [ "$raw" != "/" ] && [ "${raw%/}" != "$raw" ]; then
      raw="${raw%/}"
    elif [ "${raw%/.}" != "$raw" ]; then
      raw="${raw%/.}"
      if [ -z "$raw" ]; then
        raw="/"
      fi
    else
      break
    fi
  done
  case "$raw" in
    -*) raw="./$raw" ;;
  esac
  printf '%s' "$raw"
}

OUTPUT_ROOT="$(normalize_output_root "$OUTPUT_ROOT")"

if [ -L "$OUTPUT_ROOT" ]; then
  echo "Refusing symlink output root: $OUTPUT_ROOT" >&2
  exit 1
fi
if [ -e "$OUTPUT_ROOT" ] && [ ! -d "$OUTPUT_ROOT" ]; then
  echo "Refusing non-directory output root: $OUTPUT_ROOT" >&2
  exit 1
fi

if [ "$OUTPUT_ROOT" = "/" ]; then
  APP_BUNDLE="/MyPowerTools.app"
  WORK_TEMPLATE="/.icon-work.XXXXXX"
else
  APP_BUNDLE="$OUTPUT_ROOT/MyPowerTools.app"
  WORK_TEMPLATE="$OUTPUT_ROOT/.icon-work.XXXXXX"
fi
WORK_PREFIX="${WORK_TEMPLATE%XXXXXX}"

if [ -L "$APP_BUNDLE" ] || [ -e "$APP_BUNDLE" ]; then
  echo "Refusing to overwrite existing output path: $APP_BUNDLE" >&2
  exit 1
fi

WORK_ROOT=""
CREATED_WORK_ROOT="0"
CREATED_OUTPUT_ROOT="0"
BUILD_SUCCEEDED="0"

cleanup() {
  local exit_code="$?"
  if [ "$CREATED_WORK_ROOT" = "1" ] && [ -n "$WORK_ROOT" ] && [ "$WORK_ROOT" != "/" ] && [ "$WORK_ROOT" != "$OUTPUT_ROOT" ] && [ ! -L "$WORK_ROOT" ] && [ -d "$WORK_ROOT" ]; then
    case "$WORK_ROOT" in
      "$WORK_PREFIX"*) rm -rf -- "$WORK_ROOT" || true ;;
    esac
  fi
  if [ "$BUILD_SUCCEEDED" != "1" ] && [ "$CREATED_OUTPUT_ROOT" = "1" ] && [ -n "$OUTPUT_ROOT" ] && [ "$OUTPUT_ROOT" != "/" ] && [ ! -L "$OUTPUT_ROOT" ] && [ -d "$OUTPUT_ROOT" ]; then
    rmdir -- "$OUTPUT_ROOT" 2>/dev/null || true
  fi
  return "$exit_code"
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

if [ ! -d "$OUTPUT_ROOT" ]; then
  mkdir -p -- "$OUTPUT_ROOT"
  CREATED_OUTPUT_ROOT="1"
fi
if [ -L "$OUTPUT_ROOT" ] || [ ! -d "$OUTPUT_ROOT" ]; then
  echo "Refusing unsafe output root: $OUTPUT_ROOT" >&2
  exit 1
fi

WORK_ROOT="$(mktemp -d "$WORK_TEMPLATE")"
if [ -z "$WORK_ROOT" ] || [ "$WORK_ROOT" = "/" ] || [ "$WORK_ROOT" = "$OUTPUT_ROOT" ] || [ -L "$WORK_ROOT" ] || [ ! -d "$WORK_ROOT" ]; then
  echo "Failed to create isolated temporary directory under: $OUTPUT_ROOT" >&2
  exit 1
fi
case "$WORK_ROOT" in
  "$WORK_PREFIX"*) CREATED_WORK_ROOT="1" ;;
  *)
    echo "Unexpected temporary directory path: $WORK_ROOT" >&2
    exit 1
    ;;
esac

STAGE_APP="$WORK_ROOT/MyPowerTools.app"
CONTENTS_ROOT="$STAGE_APP/Contents"
MAC_ROOT="$CONTENTS_ROOT/MacOS"
CLI_ROOT="$MAC_ROOT/Cli"
HELPERS_ROOT="$MAC_ROOT/Helpers"
RESOURCES_ROOT="$CONTENTS_ROOT/Resources"

mkdir -p -- "$MAC_ROOT" "$CLI_ROOT" "$HELPERS_ROOT" "$RESOURCES_ROOT" "$MAC_ROOT/modules" "$MAC_ROOT/ServiceUnits/units" "$MAC_ROOT/schemas"

# Main launcher / CPUI desktop application and colocated runtime binaries.
# Keeping mpt-core, mpt-web, mpt-updater, and mpt-capture alongside MyPowerTools
# satisfies desktop/apps/desktop/src/external.rs::sibling, core runtime::launch,
# and mpt-screenshot::locate_capture_binary, and keeps mpt-capture under the outer
# MyPowerTools.app TCC Screen Recording/Accessibility identity.
cp "$BIN_DIR/MyPowerTools" "$MAC_ROOT/MyPowerTools"
cp "$BIN_DIR/mpt-core" "$MAC_ROOT/mpt-core"
cp "$BIN_DIR/mpt-web" "$MAC_ROOT/mpt-web"
cp "$BIN_DIR/mpt-updater" "$MAC_ROOT/mpt-updater"
cp "$CAPTURE_BIN" "$MAC_ROOT/mpt-capture"
chmod 755 "$MAC_ROOT/MyPowerTools" "$MAC_ROOT/mpt-core" "$MAC_ROOT/mpt-web" "$MAC_ROOT/mpt-updater" "$MAC_ROOT/mpt-capture"

# CLI, updater, and MCP helper binaries (preserves legacy Contents/MacOS/Cli/ discovery).
for cli_bin in mpt mpt-updater mpt-transfer-mcp; do
  cp "$BIN_DIR/$cli_bin" "$CLI_ROOT/$cli_bin"
  chmod 755 "$CLI_ROOT/$cli_bin"
done

# Outer metadata and icon.
stamp_plist "$SCRIPT_DIR/Info.plist" "$CONTENTS_ROOT/Info.plist" "$VERSION"
cp "$SCRIPT_DIR/PkgInfo" "$CONTENTS_ROOT/PkgInfo"
if [ -f "$REPO_ROOT/assets/MyPowerTools.svg" ]; then
  cp "$REPO_ROOT/assets/MyPowerTools.svg" "$RESOURCES_ROOT/MyPowerTools.svg"
  render_icns "$REPO_ROOT/assets/MyPowerTools.svg" "$WORK_ROOT" "$RESOURCES_ROOT/MyPowerTools.icns"
fi

# Nested helper bundles keep legacy identifiers for LaunchServices & notification compatibility.
copy_helper "MyPowerTools Runner.app" "Runner.Info.plist" "mpt-core"
copy_helper "MyPowerTools Web.app" "Web.Info.plist" "mpt-web"
if [ "$INCLUDE_OPTIONAL_HELPERS" = "1" ]; then
  copy_helper "MyPowerTools Shell.app" "Shell.Info.plist" "MyPowerTools"
  copy_helper "MyPowerTools ServiceManager.app" "ServiceManager.Info.plist" "mpt-core"
  copy_helper "MyPowerTools Remote Notifications.app" "RemoteNotifications.Info.plist" "mpt-core"
fi

# Mark that mpt-core hosts both HostControl and ServiceManager services directly.
printf '1\n' > "$MAC_ROOT/ServiceUnits/runner-hosted"

if [ -n "$MODULES_DIR" ] && [ -d "$MODULES_DIR" ]; then
  cp -R "$MODULES_DIR"/. "$MAC_ROOT/modules/"
fi
if [ -n "$SERVICE_UNITS_DIR" ] && [ -d "$SERVICE_UNITS_DIR" ]; then
  cp -R "$SERVICE_UNITS_DIR"/. "$MAC_ROOT/ServiceUnits/"
fi
if [ -n "$SCHEMAS_DIR" ] && [ -d "$SCHEMAS_DIR" ]; then
  cp -R "$SCHEMAS_DIR"/. "$MAC_ROOT/schemas/"
elif [ -d "$REPO_ROOT/schemas" ]; then
  cp -R "$REPO_ROOT/schemas"/. "$MAC_ROOT/schemas/"
fi

# Seal the trusted OTA Ed25519 public key into the bundle after validating format.
PUBLIC_KEY_SRC="$REPO_ROOT/ota-history/ota-signing-public-key.txt"
if [ -f "$PUBLIC_KEY_SRC" ]; then
  python3 - "$PUBLIC_KEY_SRC" "$RESOURCES_ROOT/ota-signing-public-key.txt" <<'PY'
import re, sys
src, dst = sys.argv[1], sys.argv[2]
with open(src, "r", encoding="utf-8-sig") as fh:
    key = "".join(fh.read().split()).lower()
if not re.fullmatch(r"[0-9a-f]{64}", key):
    raise SystemExit(f"Invalid Ed25519 public key in {src}")
with open(dst, "w", encoding="utf-8") as fh:
    fh.write(key)
PY
fi

# Fail fast if the assembled bundle violates layout, mpt-capture, or zero-legacy-.NET guarantees.
"$SCRIPT_DIR/validate-bundle.sh" --app "$STAGE_APP" --arch "$ARCH" --version "$VERSION"

# Opt-in signing only (never executed by default).
if [ -n "$SIGN_IDENTITY" ]; then
  "$SCRIPT_DIR/sign-and-notarize.sh" \
    --bundle "$STAGE_APP" \
    --identity "$SIGN_IDENTITY" \
    --entitlements "$SCRIPT_DIR/MyPowerTools.entitlements"
fi

if [ -L "$OUTPUT_ROOT" ] || [ ! -d "$OUTPUT_ROOT" ]; then
  echo "Refusing unsafe output root: $OUTPUT_ROOT" >&2
  exit 1
fi
if [ -L "$APP_BUNDLE" ] || [ -e "$APP_BUNDLE" ]; then
  echo "Refusing to overwrite existing output path: $APP_BUNDLE" >&2
  exit 1
fi
python3 - "$STAGE_APP" "$APP_BUNDLE" <<'PY'
import os, sys
src, dst = sys.argv[1], sys.argv[2]
if os.path.lexists(dst):
    raise SystemExit(f"Refusing to overwrite existing output path: {dst}")
os.rename(src, dst)
PY
BUILD_SUCCEEDED="1"

printf '%s\n' "$APP_BUNDLE"
