#!/usr/bin/env bash
set -euo pipefail

# Assembles the standalone "MyPowerTools Installer.app" containing the CPUI installer
# (mpt-installer-mac) and the shared OTA CLI (mpt-updater).
# Uses separate macOS 13+ archive naming (MyPowerTools-Installer-macos13-<arch>.zip)
# so legacy macOS 12 installer release assets are never overwritten.

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"

ARCH="arm64"
PROFILE="release"
VERSION=""
BIN_DIR=""
OUTPUT_ROOT=""
SIGN_IDENTITY=""
NOTARIZE="0"
ARCHIVE="0"

usage() {
  cat <<'EOF'
Usage: build-installer-bundle.sh [options]
  --arch <arm64|x64>          Target architecture (default: arm64)
  --profile <release|debug>   Cargo profile (default: release)
  --version <X.Y.Z>           Version override (default: version.json)
  --bin-dir <dir>             Directory containing mpt-installer-mac and mpt-updater
  --output-root <dir>         Output directory (default: artifacts/publish/macos13-installer-<arch>)
  --sign-identity <id>        Opt-in codesign identity
  --notarize                  Opt-in notarization (requires non-ad-hoc --sign-identity & MPT_NOTARY_* env)
  --archive                   Create ditto zip + .sha256 sidecar under output-root
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --arch) ARCH="$2"; shift 2 ;;
    --profile) PROFILE="$2"; shift 2 ;;
    --version) VERSION="$2"; shift 2 ;;
    --bin-dir) BIN_DIR="$2"; shift 2 ;;
    --output-root) OUTPUT_ROOT="$2"; shift 2 ;;
    --sign-identity) SIGN_IDENTITY="$2"; shift 2 ;;
    --notarize) NOTARIZE="1"; shift ;;
    --archive) ARCHIVE="1"; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

case "$ARCH" in
  arm64) RUST_TARGET="aarch64-apple-darwin" ;;
  x64) RUST_TARGET="x86_64-apple-darwin" ;;
  *) echo "Invalid --arch '$ARCH' (expected arm64 or x64)" >&2; exit 2 ;;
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

if [ -z "$OUTPUT_ROOT" ]; then
  OUTPUT_ROOT="$REPO_ROOT/artifacts/publish/macos13-installer-$ARCH"
fi

for required_bin in mpt-installer-mac mpt-updater; do
  if [ ! -f "$BIN_DIR/$required_bin" ]; then
    echo "Missing required Rust binary: $BIN_DIR/$required_bin" >&2
    exit 1
  fi
done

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

ZIP_NAME="MyPowerTools-Installer-macos13-$ARCH.zip"
if [ "$OUTPUT_ROOT" = "/" ]; then
  APP_BUNDLE="/MyPowerTools Installer.app"
  WORK_TEMPLATE="/.installer-icon-work.XXXXXX"
  ZIP_PATH="/$ZIP_NAME"
else
  APP_BUNDLE="$OUTPUT_ROOT/MyPowerTools Installer.app"
  WORK_TEMPLATE="$OUTPUT_ROOT/.installer-icon-work.XXXXXX"
  ZIP_PATH="$OUTPUT_ROOT/$ZIP_NAME"
fi
SHA_PATH="$ZIP_PATH.sha256"
WORK_PREFIX="${WORK_TEMPLATE%XXXXXX}"

if [ -L "$APP_BUNDLE" ] || [ -e "$APP_BUNDLE" ]; then
  echo "Refusing to overwrite existing output path: $APP_BUNDLE" >&2
  exit 1
fi
if [ "$ARCHIVE" = "1" ]; then
  if [ -L "$ZIP_PATH" ] || [ -e "$ZIP_PATH" ]; then
    echo "Refusing to overwrite existing output path: $ZIP_PATH" >&2
    exit 1
  fi
  if [ -L "$SHA_PATH" ] || [ -e "$SHA_PATH" ]; then
    echo "Refusing to overwrite existing output path: $SHA_PATH" >&2
    exit 1
  fi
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

STAGE_APP="$WORK_ROOT/MyPowerTools Installer.app"
CONTENTS_ROOT="$STAGE_APP/Contents"
MAC_ROOT="$CONTENTS_ROOT/MacOS"
RESOURCES_ROOT="$CONTENTS_ROOT/Resources"

mkdir -p -- "$MAC_ROOT" "$RESOURCES_ROOT"

cp "$BIN_DIR/mpt-installer-mac" "$MAC_ROOT/mpt-installer-mac"
cp "$BIN_DIR/mpt-updater" "$MAC_ROOT/mpt-updater"
chmod 755 "$MAC_ROOT/mpt-installer-mac" "$MAC_ROOT/mpt-updater"

python3 - "$SCRIPT_DIR/Installer.Info.plist" "$CONTENTS_ROOT/Info.plist" "$VERSION" <<'PY'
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

cp "$SCRIPT_DIR/PkgInfo" "$CONTENTS_ROOT/PkgInfo"
if [ -f "$REPO_ROOT/ota-history/ota-signing-public-key.txt" ]; then
  python3 - "$REPO_ROOT/ota-history/ota-signing-public-key.txt" "$RESOURCES_ROOT/ota-signing-public-key.txt" <<'PY'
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

if [ "$(uname -s)" = "Darwin" ] && [ -f "$REPO_ROOT/assets/MyPowerTools.svg" ]; then
  PNG="$WORK_ROOT/MyPowerTools-1024.png"
  ICONSET="$WORK_ROOT/MyPowerTools.iconset"
  mkdir -p "$ICONSET"
  if ! /usr/bin/sips -s format png "$REPO_ROOT/assets/MyPowerTools.svg" --out "$PNG" >/dev/null 2>&1; then
    /usr/bin/qlmanage -t -s 1024 -o "$WORK_ROOT" "$REPO_ROOT/assets/MyPowerTools.svg" >/dev/null 2>&1
    mv "$WORK_ROOT/MyPowerTools.svg.png" "$PNG"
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
    /usr/bin/sips -z "$size" "$size" "$PNG" --out "$ICONSET/$name" >/dev/null
  done
  /usr/bin/iconutil -c icns "$ICONSET" -o "$RESOURCES_ROOT/MyPowerTools.icns"
fi

"$SCRIPT_DIR/validate-bundle.sh" --installer "$STAGE_APP" --arch "$ARCH" --version "$VERSION"

if [ -n "$SIGN_IDENTITY" ]; then
  SIGN_ARGS=(
    --bundle "$STAGE_APP"
    --identity "$SIGN_IDENTITY"
    --entitlements "$SCRIPT_DIR/MyPowerTools.entitlements"
  )
  if [ "$NOTARIZE" = "1" ]; then
    SIGN_ARGS+=(--notarize)
  fi
  "$SCRIPT_DIR/sign-and-notarize.sh" "${SIGN_ARGS[@]}"
fi

STAGE_ZIP=""
STAGE_SHA=""
if [ "$ARCHIVE" = "1" ]; then
  if [ "$(uname -s)" != "Darwin" ]; then
    echo "Creating macOS installer archive with ditto requires macOS." >&2
    exit 1
  fi
  STAGE_ZIP="$WORK_ROOT/$ZIP_NAME"
  STAGE_SHA="$WORK_ROOT/$ZIP_NAME.sha256"
  /usr/bin/ditto -c -k --keepParent "$STAGE_APP" "$STAGE_ZIP"
  SHA="$(/usr/bin/shasum -a 256 "$STAGE_ZIP" | awk '{print $1}')"
  printf '%s  %s\n' "$SHA" "$ZIP_NAME" > "$STAGE_SHA"
fi

if [ -L "$OUTPUT_ROOT" ] || [ ! -d "$OUTPUT_ROOT" ]; then
  echo "Refusing unsafe output root: $OUTPUT_ROOT" >&2
  exit 1
fi
if [ -L "$APP_BUNDLE" ] || [ -e "$APP_BUNDLE" ]; then
  echo "Refusing to overwrite existing output path: $APP_BUNDLE" >&2
  exit 1
fi
if [ "$ARCHIVE" = "1" ]; then
  if [ -L "$ZIP_PATH" ] || [ -e "$ZIP_PATH" ]; then
    echo "Refusing to overwrite existing output path: $ZIP_PATH" >&2
    exit 1
  fi
  if [ -L "$SHA_PATH" ] || [ -e "$SHA_PATH" ]; then
    echo "Refusing to overwrite existing output path: $SHA_PATH" >&2
    exit 1
  fi
fi

python3 - "$ARCHIVE" "$STAGE_APP" "$APP_BUNDLE" "$STAGE_ZIP" "$ZIP_PATH" "$STAGE_SHA" "$SHA_PATH" <<'PY'
import errno, os, shutil, sys

archive, stage_app, app_bundle, stage_zip, zip_path, stage_sha, sha_path = sys.argv[1:8]

targets = [app_bundle]
if archive == "1":
    targets.extend([zip_path, sha_path])
for dst in targets:
    if os.path.lexists(dst):
        raise SystemExit(f"Refusing to overwrite existing output path: {dst}")

created_files = []

def publish_file(src, dst):
    try:
        os.link(src, dst)
        created_files.append(dst)
        return
    except OSError as exc:
        if exc.errno not in (errno.ENOTSUP, errno.EOPNOTSUPP):
            raise SystemExit(f"Refusing to overwrite or publish output file {dst}: {exc}")
    opened = False
    try:
        with open(src, "rb") as src_fh, open(dst, "xb") as dst_fh:
            opened = True
            created_files.append(dst)
            shutil.copyfileobj(src_fh, dst_fh)
    except OSError as exc:
        if opened:
            try:
                os.unlink(dst)
            except OSError:
                pass
            if dst in created_files:
                created_files.remove(dst)
        raise SystemExit(f"Refusing to overwrite or publish output file {dst}: {exc}")

try:
    if archive == "1":
        publish_file(stage_zip, zip_path)
        publish_file(stage_sha, sha_path)
    if os.path.lexists(app_bundle):
        raise SystemExit(f"Refusing to overwrite existing output path: {app_bundle}")
    os.rename(stage_app, app_bundle)
except BaseException:
    for path in reversed(created_files):
        try:
            os.unlink(path)
        except OSError:
            pass
    raise
PY
BUILD_SUCCEEDED="1"

printf '%s\n' "$APP_BUNDLE"
