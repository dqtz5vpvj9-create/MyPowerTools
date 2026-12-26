#!/usr/bin/env bash
set -euo pipefail

# Produces macOS 13+ Rust OTA release assets WITHOUT deploying or modifying legacy
# Windows (channel-<ch>.json) or macOS 12 .NET (channel-<ch>-osx-<arch>.json) feeds.
#
# Output assets under --output-dir (default: artifacts/release):
#   MyPowerTools-macos13-<arch>.zip
#   MyPowerTools-macos13-<arch>.zip.sha256
#   MyPowerTools-macos13-<arch>.manifest.json
#   channel-<channel>-macos13-<arch>.json
#   channel-<channel>-macos13-<arch>.json.sig           (when signed)
#   ota-signing-public-key-<channel>-macos13-<arch>.txt (when signed)

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"

ARCH=""
CHANNEL="local"
VERSION=""
APP_BUNDLE=""
OUTPUT_DIR="$REPO_ROOT/artifacts/release"
SIGNING_KEY_PATH=""
PUBLIC_KEY_PATH=""
ALLOW_UNSIGNED="0"
SKIP_ARCHIVE="0"
UPDATER_BIN=""

usage() {
  cat <<'EOF'
Usage: release-ota.sh --arch <arm64|x64> --app <MyPowerTools.app> [options]
  --arch <arm64|x64>                  Target architecture (required)
  --app <path>                        Signed/validated MyPowerTools.app bundle (required)
  --channel <stable|nightly|local>    OTA channel (default: local)
  --version <X.Y.Z>                   Release version override (default: Info.plist)
  --output-dir <dir>                  Release asset output dir (default: artifacts/release)
  --updater <path>                    Optional path to mpt-updater for feed signing
  --signing-key-path <path>           Ed25519 signing key file (PEM for openssl, or handled by mpt-updater feed-create)
  --public-key-path <path>            Optional 64-hex Ed25519 public key sidecar source
  --allow-unsigned                    Permit unsigned local/nightly feed generation
  --skip-archive                      Validate & emit manifest/feed from existing zip (testing)
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --arch) ARCH="$2"; shift 2 ;;
    --app) APP_BUNDLE="$2"; shift 2 ;;
    --channel) CHANNEL="$2"; shift 2 ;;
    --version) VERSION="$2"; shift 2 ;;
    --output-dir) OUTPUT_DIR="$2"; shift 2 ;;
    --updater) UPDATER_BIN="$2"; shift 2 ;;
    --signing-key-path) SIGNING_KEY_PATH="$2"; shift 2 ;;
    --public-key-path) PUBLIC_KEY_PATH="$2"; shift 2 ;;
    --allow-unsigned) ALLOW_UNSIGNED="1"; shift ;;
    --skip-archive) SKIP_ARCHIVE="1"; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

case "$ARCH" in
  arm64|x64) ;;
  *) echo "Invalid or missing --arch (expected arm64 or x64)" >&2; exit 2 ;;
esac
case "$CHANNEL" in
  stable|nightly|local) ;;
  *) echo "Invalid --channel '$CHANNEL' (expected stable, nightly, or local)" >&2; exit 2 ;;
esac
if [ -z "$APP_BUNDLE" ] || [ ! -d "$APP_BUNDLE" ]; then
  echo "App bundle does not exist: $APP_BUNDLE" >&2
  exit 1
fi

if [ "$CHANNEL" = "stable" ] && [ -z "$SIGNING_KEY_PATH" ] && [ "$ALLOW_UNSIGNED" != "1" ]; then
  echo "Stable macOS 13+ OTA feeds require --signing-key-path (or --allow-unsigned for local tests)." >&2
  exit 1
fi

PLATFORM_TAG="macos13-$ARCH"
ZIP_NAME="MyPowerTools-$PLATFORM_TAG.zip"
MANIFEST_NAME="MyPowerTools-$PLATFORM_TAG.manifest.json"
FEED_NAME="channel-$CHANNEL-$PLATFORM_TAG.json"
SIG_NAME="$FEED_NAME.sig"
PUBKEY_OUT_NAME="ota-signing-public-key-$CHANNEL-$PLATFORM_TAG.txt"

# Explicit guard: never overwrite legacy Windows or macOS 12 .NET feed names.
case "$FEED_NAME" in
  channel-stable.json|channel-nightly.json|channel-local.json|*-web.json|*-osx-arm64.json|*-osx-x64.json|*-macos-arm64.json|*-macos-x64.json)
    echo "Refusing to write legacy feed name: $FEED_NAME" >&2
    exit 1
    ;;
esac

if [ -z "$VERSION" ]; then
  VERSION="$(python3 - "$APP_BUNDLE/Contents/Info.plist" <<'PY'
import plistlib, sys
with open(sys.argv[1], "rb") as fh:
    print(plistlib.load(fh).get("CFBundleShortVersionString", ""))
PY
)"
fi

"$SCRIPT_DIR/validate-bundle.sh" --app "$APP_BUNDLE" --arch "$ARCH" --version "$VERSION"

mkdir -p "$OUTPUT_DIR"
MANIFEST_PATH="$OUTPUT_DIR/$MANIFEST_NAME"
ZIP_PATH="$OUTPUT_DIR/$ZIP_NAME"
FEED_PATH="$OUTPUT_DIR/$FEED_NAME"
SIG_PATH="$OUTPUT_DIR/$SIG_NAME"
PUBKEY_OUT_PATH="$OUTPUT_DIR/$PUBKEY_OUT_NAME"

# Generate deterministic post-signing file manifest (excluding symlinks).
python3 - "$APP_BUNDLE" "$MANIFEST_PATH" "$VERSION" <<'PY'
import datetime, hashlib, json, os, sys
root = os.path.abspath(sys.argv[1])
out_path = os.path.abspath(sys.argv[2])
version = sys.argv[3]
records = []
total_bytes = 0
for dirpath, dirnames, filenames in os.walk(root, followlinks=False):
    dirnames[:] = sorted(d for d in dirnames if not os.path.islink(os.path.join(dirpath, d)))
    for filename in sorted(filenames):
        full = os.path.join(dirpath, filename)
        if os.path.islink(full) or os.path.abspath(full) == out_path:
            continue
        rel = os.path.relpath(full, root).replace(os.sep, "/")
        h = hashlib.sha256()
        with open(full, "rb") as fh:
            for chunk in iter(lambda: fh.read(131072), b""):
                h.update(chunk)
        size = os.path.getsize(full)
        total_bytes += size
        records.append({"path": rel, "length": size, "sha256": h.hexdigest()})
manifest = {
    "schemaVersion": 1,
    "kind": "mypowertools-ota-file-manifest",
    "product": "MyPowerTools",
    "version": version,
    "minOsVersion": "13.0",
    "runtime": "rust",
    "generatedAtUtc": datetime.datetime.now(datetime.timezone.utc).isoformat().replace("+00:00", "Z"),
    "fileCount": len(records),
    "totalBytes": total_bytes,
    "files": records,
}
with open(out_path, "w", encoding="utf-8") as fh:
    json.dump(manifest, fh, indent=2)
    fh.write("\n")
PY

if [ "$SKIP_ARCHIVE" != "1" ]; then
  if [ "$(uname -s)" != "Darwin" ]; then
    echo "Creating macOS OTA archive with ditto requires macOS (use --skip-archive for non-macOS fixture checks)." >&2
    exit 1
  fi
  rm -f "$ZIP_PATH" "$ZIP_PATH.sha256"
  # ditto preserves symlinks, executable bits, and extended attributes required by codesign.
  /usr/bin/ditto -c -k --keepParent "$APP_BUNDLE" "$ZIP_PATH"
fi

if [ ! -f "$ZIP_PATH" ]; then
  echo "Expected OTA archive does not exist: $ZIP_PATH" >&2
  exit 1
fi

ZIP_HASH="$(python3 - "$ZIP_PATH" <<'PY'
import hashlib, sys
h = hashlib.sha256()
with open(sys.argv[1], "rb") as fh:
    for chunk in iter(lambda: fh.read(131072), b""):
        h.update(chunk)
print(h.hexdigest())
PY
)"
printf '%s  %s\n' "$ZIP_HASH" "$ZIP_NAME" > "$ZIP_PATH.sha256"

# Signing: use mpt-updater feed-create if supported by the supplied binary; otherwise
# support Ed25519 PEM signing via OpenSSL 3+; never fall back silently to unsigned.
if [ -n "$SIGNING_KEY_PATH" ]; then
  if [ ! -f "$SIGNING_KEY_PATH" ]; then
    echo "Signing key file does not exist: $SIGNING_KEY_PATH" >&2
    exit 1
  fi
  if [ -z "$UPDATER_BIN" ]; then
    if [ -x "$APP_BUNDLE/Contents/MacOS/mpt-updater" ]; then
      UPDATER_BIN="$APP_BUNDLE/Contents/MacOS/mpt-updater"
    elif [ -x "$APP_BUNDLE/Contents/MacOS/Cli/mpt-updater" ]; then
      UPDATER_BIN="$APP_BUNDLE/Contents/MacOS/Cli/mpt-updater"
    else
      UPDATER_BIN="mpt-updater"
    fi
  fi

  if command -v "$UPDATER_BIN" >/dev/null 2>&1 && "$UPDATER_BIN" --help 2>&1 | grep -q 'feed-create'; then
    "$UPDATER_BIN" feed-create \
      --channel "$CHANNEL" \
      --rid "$PLATFORM_TAG" \
      --version "$VERSION" \
      --min-os-version "13.0" \
      --runtime "rust" \
      --archive "$ZIP_PATH" \
      --manifest "$MANIFEST_PATH" \
      --output "$FEED_PATH" \
      --signing-key-path "$SIGNING_KEY_PATH" \
      --public-key-output "$PUBKEY_OUT_PATH"
  elif head -n 1 "$SIGNING_KEY_PATH" | grep -q '^-----BEGIN '; then
    PUBKEY_HEX=""
    if [ -n "$PUBLIC_KEY_PATH" ] && [ -f "$PUBLIC_KEY_PATH" ]; then
      PUBKEY_HEX="$(tr -d '\r\n\t ' < "$PUBLIC_KEY_PATH" | tr '[:upper:]' '[:lower:]')"
    elif command -v openssl >/dev/null 2>&1; then
      PUBKEY_HEX="$(openssl pkey -in "$SIGNING_KEY_PATH" -pubout -outform DER 2>/dev/null | tail -c 32 | python3 -c 'import sys; print(sys.stdin.buffer.read().hex())')"
    fi
    if ! printf '%s' "$PUBKEY_HEX" | grep -Eq '^[0-9a-f]{64}$'; then
      echo "Could not derive a 64-hex Ed25519 public key for $SIGNING_KEY_PATH" >&2
      exit 1
    fi
    python3 - "$FEED_PATH" "$CHANNEL" "$VERSION" "$PLATFORM_TAG" "$ZIP_NAME" "$ZIP_PATH" "$MANIFEST_NAME" "$MANIFEST_PATH" "$PUBKEY_HEX" "$SIG_NAME" <<'PY'
import datetime, hashlib, json, os, sys
feed_path, channel, version, platform_tag, zip_name, zip_path, manifest_name, manifest_path, pub_hex, sig_name = sys.argv[1:11]
def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(131072), b""):
            h.update(chunk)
    return h.hexdigest()
feed = {
    "schemaVersion": 1,
    "kind": "mypowertools-ota-channel-feed",
    "product": "MyPowerTools",
    "channel": channel,
    "version": version,
    "platform": platform_tag,
    "runtime": "rust",
    "minOsVersion": "13.0",
    "publishedAtUtc": datetime.datetime.now(datetime.timezone.utc).isoformat().replace("+00:00", "Z"),
    "full": {
        "asset": zip_name,
        "sha256": sha256(zip_path),
        "size": os.path.getsize(zip_path),
        "manifestAsset": manifest_name,
        "manifestSha256": sha256(manifest_path),
    },
    "deltas": [],
    "signing": {
        "algorithm": "ed25519",
        "signed": True,
        "publicKeyHex": pub_hex,
        "signatureAsset": sig_name,
    },
}
with open(feed_path, "wb") as fh:
    fh.write((json.dumps(feed, indent=2) + "\n").encode("utf-8"))
PY
    openssl pkeyutl -sign -inkey "$SIGNING_KEY_PATH" -rawin -in "$FEED_PATH" | python3 -c 'import base64, sys; print(base64.b64encode(sys.stdin.buffer.read()).decode("ascii"))' > "$SIG_PATH"
    printf '%s\n' "$PUBKEY_HEX" > "$PUBKEY_OUT_PATH"
  else
    echo "Signing requested, but '$UPDATER_BIN' does not expose 'feed-create' and '$SIGNING_KEY_PATH' is not an OpenSSL Ed25519 PEM key." >&2
    exit 1
  fi
else
  python3 - "$FEED_PATH" "$CHANNEL" "$VERSION" "$PLATFORM_TAG" "$ZIP_NAME" "$ZIP_PATH" "$MANIFEST_NAME" "$MANIFEST_PATH" <<'PY'
import datetime, hashlib, json, os, sys
feed_path, channel, version, platform_tag, zip_name, zip_path, manifest_name, manifest_path = sys.argv[1:9]
def sha256(path):
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(131072), b""):
            h.update(chunk)
    return h.hexdigest()
feed = {
    "schemaVersion": 1,
    "kind": "mypowertools-ota-channel-feed",
    "product": "MyPowerTools",
    "channel": channel,
    "version": version,
    "platform": platform_tag,
    "runtime": "rust",
    "minOsVersion": "13.0",
    "publishedAtUtc": datetime.datetime.now(datetime.timezone.utc).isoformat().replace("+00:00", "Z"),
    "full": {
        "asset": zip_name,
        "sha256": sha256(zip_path),
        "size": os.path.getsize(zip_path),
        "manifestAsset": manifest_name,
        "manifestSha256": sha256(manifest_path),
    },
    "deltas": [],
    "signing": {
        "algorithm": "ed25519",
        "signed": False,
        "publicKeyHex": "",
        "signatureAsset": "",
    },
}
with open(feed_path, "wb") as fh:
    fh.write((json.dumps(feed, indent=2) + "\n").encode("utf-8"))
PY
fi

# Double-check the emitted feed satisfies macOS 13+ safety rules.
"$SCRIPT_DIR/validate-bundle.sh" --app "$APP_BUNDLE" --arch "$ARCH" --version "$VERSION" --check-ota-feed "$FEED_PATH"
printf '%s\n' "$FEED_PATH"
