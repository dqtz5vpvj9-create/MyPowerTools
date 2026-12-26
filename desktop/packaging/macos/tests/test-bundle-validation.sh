#!/usr/bin/env bash
# Acceptance test for desktop/packaging/macos/build-bundle.sh and validate-bundle.sh.
#
# Scope:
# - Exercises the real build-bundle.sh and validate-bundle.sh scripts against isolated
#   fixtures created in mktemp outside repo release/publish directories.
# - Covers arm64 default assembly, x64 assembly with optional helpers and separate
#   --capture-bin, missing Rust binaries (including mpt-capture), non-executable binaries,
#   invalid outer/helper executable layouts, PkgInfo/LSMinimumSystemVersion/LSUIElement/
#   URL-scheme/escaping-symlink/arch checks, legacy .NET artifacts and macOS 12 bundle
#   layouts, the new Rust file manifest (mypowertools-ota-file-manifest), and valid vs
#   wrong macOS OTA channel feeds.
# - Never runs installers, sign-and-notarize.sh, release-ota.sh, launchctl, or any
#   product binary, and never touches installed apps or user home data.
#
# Portability:
# - Compatible with macOS 13+ /bin/bash (3.2) and Linux bash 4+/5+.
# - Uses no external packages (standard POSIX/macOS utilities plus python3 stdlib,
#   which build-bundle.sh and validate-bundle.sh already require).
# - On macOS (Darwin), creates single-arch Mach-O stub fixtures (preferring built-in
#   /usr/bin/clang, falling back to /usr/bin/lipo -thin /usr/bin/true, then a minimal
#   32-byte mach_header_64 verified via /usr/bin/lipo -archs) so real lipo checks run.
#
# Known script problems/gaps noted for parent (not asserted as failures here):
# - desktop/apps/updater/src/layout.rs still uses legacy osx-arm64/osx-x64 RIDs and
#   checks !rid.starts_with("osx-") in supports_delta_packages instead of macos13-*.
# - validate-bundle.sh --check-ota-feed does not verify product, channel, version,
#   platform, or runtime fields, nor feed filename arch matching --arch, nor legacy
#   full.asset/manifestAsset names when --arch is omitted; malformed JSON or non-numeric
#   full.size raises an unhandled Python traceback instead of JSON errors.
# - validate-bundle.sh check_helper does not wrap plistlib.load in try/except, and on
#   Darwin native check failures (plutil/lipo/otool/codesign) print to stderr while
#   --json stdout still reports "valid": true with exit code 1.
# - build-bundle.sh leaves the invalid assembled .app on disk when trailing validation
#   fails, silently ignores nonexistent --modules-dir/--service-units-dir/--schemas-dir,
#   does not guard shift 2 against missing flag values (same in validate-bundle.sh),
#   and runs sips/qlmanage+iconutil on Darwin when assets/MyPowerTools.svg exists.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd -P)"
PKG_DIR="$(cd "$SCRIPT_DIR/.." && pwd -P)"
REPO_ROOT="$(cd "$PKG_DIR/../../.." && pwd -P)"
BUILD_SCRIPT="$PKG_DIR/build-bundle.sh"
VALIDATE_SCRIPT="$PKG_DIR/validate-bundle.sh"
BASH_BIN="${BASH:-bash}"

PASS_COUNT=0
FAIL_COUNT=0
SKIP_COUNT=0
WORK_ROOT=""
LAST_OUT=""
LAST_ERR=""
LAST_RC=0
CMD_SEQ=0
UNAME_S="$(uname -s)"

cleanup() {
  if [ -n "${WORK_ROOT:-}" ] && [ -d "$WORK_ROOT" ]; then
    rm -rf "$WORK_ROOT"
  fi
}
trap cleanup EXIT

fail() {
  FAIL_COUNT=$((FAIL_COUNT + 1))
  printf 'FAIL: %s\n' "$1" >&2
}

pass() {
  PASS_COUNT=$((PASS_COUNT + 1))
  printf 'PASS: %s\n' "$1"
}

skip() {
  SKIP_COUNT=$((SKIP_COUNT + 1))
  printf 'SKIP: %s\n' "$1"
}

require_tool() {
  if ! command -v "$1" >/dev/null 2>&1; then
    printf 'ERROR: required tool not found: %s\n' "$1" >&2
    exit 1
  fi
}

require_tool python3
[ -f "$BUILD_SCRIPT" ] || { printf 'ERROR: missing %s\n' "$BUILD_SCRIPT" >&2; exit 1; }
[ -f "$VALIDATE_SCRIPT" ] || { printf 'ERROR: missing %s\n' "$VALIDATE_SCRIPT" >&2; exit 1; }

WORK_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/mpt-bundle-validation.XXXXXX")"
WORK_REAL="$(cd "$WORK_ROOT" && pwd -P)"
case "$WORK_REAL" in
  "$REPO_ROOT/artifacts"|"$REPO_ROOT/artifacts/"*|/Applications|/Applications/*)
    printf 'ERROR: mktemp directory is inside release or installed-app path: %s\n' "$WORK_REAL" >&2
    exit 1
    ;;
esac
if [ -n "${HOME:-}" ]; then
  case "$WORK_REAL" in
    "$HOME/Applications"|"$HOME/Applications/"*|"$HOME/Library/Application Support/MyPowerTools"|"$HOME/Library/Application Support/MyPowerTools/"*)
      printf 'ERROR: mktemp directory is inside user app/data path: %s\n' "$WORK_REAL" >&2
      exit 1
      ;;
  esac
fi

mkdir -p "$WORK_ROOT/logs" "$WORK_ROOT/stubs" "$WORK_ROOT/bundles"

run_cmd() {
  CMD_SEQ=$((CMD_SEQ + 1))
  LAST_OUT="$WORK_ROOT/logs/$CMD_SEQ.out"
  LAST_ERR="$WORK_ROOT/logs/$CMD_SEQ.err"
  if "$@" >"$LAST_OUT" 2>"$LAST_ERR"; then
    LAST_RC=0
  else
    LAST_RC=$?
  fi
}

file_contains() {
  grep -F -- "$2" "$1" >/dev/null 2>&1
}

copy_bundle() {
  local src="$1"
  local dst="$2"
  rm -rf "$dst"
  mkdir -p "$(dirname "$dst")"
  cp -RPp "$src" "$dst"
}

build_stub_template() {
  local arch="$1"
  local out="$2"
  local lipo_arch="arm64"
  local cputype="0x0100000c"
  local cpusubtype="0"
  if [ "$arch" = "x64" ]; then
    lipo_arch="x86_64"
    cputype="0x01000007"
    cpusubtype="3"
  fi
  mkdir -p "$(dirname "$out")"

  if [ "$UNAME_S" != "Darwin" ]; then
    printf '#!/bin/sh\nexit 0\n' > "$out"
    chmod 755 "$out"
    return 0
  fi

  local c_src="$WORK_ROOT/stubs/stub.c"
  local actual_lipo=""
  if [ ! -f "$c_src" ]; then
    printf 'int main(void) { return 0; }\n' > "$c_src"
  fi

  # Prefer a minimal Mach-O built by Apple's built-in clang (never executed).
  if [ -x /usr/bin/clang ]; then
    if /usr/bin/clang -arch "$lipo_arch" -O0 -o "$out" "$c_src" >/dev/null 2>&1; then
      actual_lipo="$(/usr/bin/lipo -archs "$out" 2>/dev/null || true)"
      if [ "$actual_lipo" = "$lipo_arch" ]; then
        chmod 755 "$out"
        return 0
      fi
      rm -f "$out"
    fi
  fi

  # Fallback without compiler: thin /usr/bin/true to the requested slice.
  if [ -x /usr/bin/lipo ] && [ -f /usr/bin/true ]; then
    if /usr/bin/lipo -thin "$lipo_arch" /usr/bin/true -output "$out" >/dev/null 2>&1; then
      actual_lipo="$(/usr/bin/lipo -archs "$out" 2>/dev/null || true)"
      if [ "$actual_lipo" = "$lipo_arch" ]; then
        chmod 755 "$out"
        return 0
      fi
      rm -f "$out"
    fi
  fi

  # Final fallback: minimal 32-byte little-endian mach_header_64 (MH_MAGIC_64, MH_EXECUTE).
  python3 - "$out" "$cputype" "$cpusubtype" <<'PY'
import struct, sys
out_path = sys.argv[1]
cputype = int(sys.argv[2], 0)
cpusubtype = int(sys.argv[3], 0)
header = struct.pack("<IIIIIIII", 0xFEEDFACF, cputype, cpusubtype, 2, 0, 0, 0, 0)
with open(out_path, "wb") as fh:
    fh.write(header)
PY
  chmod 755 "$out"
  if [ -x /usr/bin/lipo ]; then
    actual_lipo="$(/usr/bin/lipo -archs "$out" 2>/dev/null || true)"
    if [ "$actual_lipo" != "$lipo_arch" ]; then
      printf 'ERROR: could not build single-arch %s Mach-O fixture (got: %s)\n' "$lipo_arch" "$actual_lipo" >&2
      return 1
    fi
  fi
}

populate_bin_dir() {
  local stub="$1"
  local dir="$2"
  local omit="${3:-}"
  local bin_name=""
  rm -rf "$dir"
  mkdir -p "$dir"
  for bin_name in MyPowerTools mpt-core mpt mpt-transfer-mcp mpt-web mpt-updater mpt-capture; do
    if [ "$bin_name" = "$omit" ]; then
      continue
    fi
    cp "$stub" "$dir/$bin_name"
    chmod 755 "$dir/$bin_name"
  done
}

# Asserts validate-bundle.sh --json fails and its JSON errors contain all expected tokens.
expect_validate_error() {
  local label="$1"
  local expected_tokens="$2"
  shift 2
  run_cmd "$BASH_BIN" "$VALIDATE_SCRIPT" "$@" --json
  if [ "$LAST_RC" -eq 0 ]; then
    fail "$label (expected non-zero exit, got 0)"
    return 0
  fi
  if python3 - "$LAST_OUT" "$expected_tokens" <<'PY'
import json, sys
out_path, tokens_raw = sys.argv[1], sys.argv[2]
with open(out_path, "r", encoding="utf-8") as fh:
    text = fh.read()
report = json.loads(text)
if report.get("valid") is not False:
    raise SystemExit(f"expected valid=False, got {report!r}")
joined = "\n".join(str(e) for e in report.get("errors", []))
for token in tokens_raw.split("|"):
    if token and token not in joined:
        raise SystemExit(f"missing expected error token {token!r} in:\n{joined}")
PY
  then
    pass "$label"
  else
    fail "$label (stdout=$(cat "$LAST_OUT") stderr=$(cat "$LAST_ERR"))"
  fi
}

write_feed_json() {
  local path="$1"
  local schema_version="$2"
  local kind="$3"
  local channel="$4"
  local version="$5"
  local platform="$6"
  local min_os="$7"
  local asset="$8"
  local sha256="$9"
  local size="${10}"
  local manifest_asset="${11}"
  local manifest_sha="${12}"
  local deltas_mode="${13}"
  python3 - "$path" "$schema_version" "$kind" "$channel" "$version" "$platform" "$min_os" "$asset" "$sha256" "$size" "$manifest_asset" "$manifest_sha" "$deltas_mode" <<'PY'
import json, os, sys
(
    path,
    schema_version,
    kind,
    channel,
    version,
    platform,
    min_os,
    asset,
    sha256,
    size,
    manifest_asset,
    manifest_sha,
    deltas_mode,
) = sys.argv[1:14]
deltas = []
if deltas_mode == "nonempty":
    deltas = [{
        "fromVersion": "0.3.27",
        "fromManifestSha256": "c" * 64,
        "asset": "MyPowerTools-delta.zip",
        "sha256": "d" * 64,
        "size": 100,
    }]
feed = {
    "schemaVersion": int(schema_version),
    "kind": kind,
    "product": "MyPowerTools",
    "channel": channel,
    "version": version,
    "platform": platform,
    "runtime": "rust",
    "minOsVersion": min_os,
    "publishedAtUtc": "2026-12-26T00:00:00Z",
    "full": {
        "asset": asset,
        "sha256": sha256,
        "size": int(size),
        "manifestAsset": manifest_asset,
        "manifestSha256": manifest_sha,
    },
    "deltas": deltas,
    "signing": {
        "algorithm": "ed25519",
        "signed": False,
        "publicKeyHex": "",
        "signatureAsset": "",
    },
}
os.makedirs(os.path.dirname(path), exist_ok=True)
with open(path, "w", encoding="utf-8") as fh:
    json.dump(feed, fh, indent=2)
    fh.write("\n")
PY
}

ARM64_STUB="$WORK_ROOT/stubs/arm64.bin"
X64_STUB="$WORK_ROOT/stubs/x64.bin"
build_stub_template arm64 "$ARM64_STUB"
build_stub_template x64 "$X64_STUB"

# Payload fixtures (strictly Rust-safe, zero .NET files).
MOD_DIR="$WORK_ROOT/payload/modules"
SVC_DIR="$WORK_ROOT/payload/service-units"
SCH_DIR="$WORK_ROOT/payload/schemas"
mkdir -p "$MOD_DIR/sample-tool" "$SVC_DIR/units" "$SCH_DIR"
printf '{"id":"sample-tool","runtime":"rust"}\n' > "$MOD_DIR/sample-tool/tool.json"
printf '{"id":"sample.service"}\n' > "$SVC_DIR/units/sample.json"
printf '{"$schema":"https://json-schema.org/draft/2020-12/schema"}\n' > "$SCH_DIR/sample.schema.json"

# ---------------------------------------------------------------------------
# T01: Real build-bundle.sh (arm64, default helpers, output path with spaces)
# ---------------------------------------------------------------------------
ARM64_BINS="$WORK_ROOT/bins-arm64"
ARM64_OUT="$WORK_ROOT/out arm64"
APP_VERSION="0.4.1"
populate_bin_dir "$ARM64_STUB" "$ARM64_BINS"

run_cmd "$BASH_BIN" "$BUILD_SCRIPT" \
  --arch arm64 \
  --profile release \
  --version "$APP_VERSION" \
  --bin-dir "$ARM64_BINS" \
  --capture-bin "$ARM64_BINS/mpt-capture" \
  --output-root "$ARM64_OUT" \
  --modules-dir "$MOD_DIR" \
  --service-units-dir "$SVC_DIR" \
  --schemas-dir "$SCH_DIR"

GOLDEN_APP="$ARM64_OUT/MyPowerTools.app"
if [ "$LAST_RC" -ne 0 ]; then
  fail "build-bundle.sh arm64 failed (rc=$LAST_RC stderr=$(cat "$LAST_ERR"))"
  exit 1
fi
if [ "$(tail -n 1 "$LAST_OUT")" != "$GOLDEN_APP" ] || [ ! -d "$GOLDEN_APP" ]; then
  fail "build-bundle.sh arm64 stdout did not return assembled bundle path"
  exit 1
fi

if python3 - "$GOLDEN_APP" "$APP_VERSION" "$REPO_ROOT/ota-history/ota-signing-public-key.txt" <<'PY'
import os, plistlib, re, sys

app, version, repo_key_path = sys.argv[1:4]

required_execs = (
    "Contents/MacOS/MyPowerTools",
    "Contents/MacOS/mpt-core",
    "Contents/MacOS/mpt-web",
    "Contents/MacOS/mpt-updater",
    "Contents/MacOS/mpt-capture",
    "Contents/MacOS/Cli/mpt",
    "Contents/MacOS/Cli/mpt-updater",
    "Contents/MacOS/Cli/mpt-transfer-mcp",
    "Contents/MacOS/Helpers/MyPowerTools Runner.app/Contents/MacOS/mpt-core",
    "Contents/MacOS/Helpers/MyPowerTools Web.app/Contents/MacOS/mpt-web",
)
for rel in required_execs:
    full = os.path.join(app, rel)
    if not os.path.isfile(full) or os.path.islink(full):
        raise SystemExit(f"expected regular file: {rel}")
    if os.name == "posix" and not os.access(full, os.X_OK):
        raise SystemExit(f"expected executable bit: {rel}")

for optional in (
    "Contents/MacOS/Helpers/MyPowerTools Shell.app",
    "Contents/MacOS/Helpers/MyPowerTools ServiceManager.app",
    "Contents/MacOS/Helpers/MyPowerTools Remote Notifications.app",
):
    if os.path.exists(os.path.join(app, optional)):
        raise SystemExit(f"optional helper should not be materialized by default: {optional}")

for rel in (
    "Contents/MacOS/ServiceUnits/runner-hosted",
    "Contents/MacOS/modules/sample-tool/tool.json",
    "Contents/MacOS/ServiceUnits/units/sample.json",
    "Contents/MacOS/schemas/sample.schema.json",
):
    if not os.path.isfile(os.path.join(app, rel)):
        raise SystemExit(f"missing expected payload file: {rel}")

def check_pkg_info(bundle_dir, label):
    with open(os.path.join(bundle_dir, "Contents/PkgInfo"), "rb") as fh:
        data = fh.read()
    if data != b"APPL????":
        raise SystemExit(f"{label} PkgInfo mismatch: {data!r}")

check_pkg_info(app, "outer")
with open(os.path.join(app, "Contents/Info.plist"), "rb") as fh:
    outer = plistlib.load(fh)
assert outer["CFBundleIdentifier"] == "com.mypowertools.desktop", outer
assert outer["CFBundleExecutable"] == "MyPowerTools", outer
assert outer["CFBundleShortVersionString"] == version, outer
assert outer["CFBundleVersion"] == version, outer
assert outer["LSMinimumSystemVersion"] == "13.0", outer
assert outer["LSUIElement"] is True, outer
schemes = [s for e in outer.get("CFBundleURLTypes", []) for s in e.get("CFBundleURLSchemes", [])]
assert "mypowertools" in schemes, schemes

for name, bid, exe in (
    ("MyPowerTools Runner.app", "com.mypowertools.runner", "mpt-core"),
    ("MyPowerTools Web.app", "com.mypowertools.web", "mpt-web"),
):
    hdir = os.path.join(app, "Contents/MacOS/Helpers", name)
    check_pkg_info(hdir, name)
    with open(os.path.join(hdir, "Contents/Info.plist"), "rb") as fh:
        hp = plistlib.load(fh)
    assert hp["CFBundleIdentifier"] == bid, (name, hp)
    assert hp["CFBundleExecutable"] == exe, (name, hp)
    assert hp["CFBundleShortVersionString"] == version, (name, hp)
    assert hp["CFBundleVersion"] == version, (name, hp)
    assert hp["LSMinimumSystemVersion"] == "13.0", (name, hp)
    assert hp["LSUIElement"] is True, (name, hp)
    assert "CFBundleURLTypes" not in hp, (name, hp)

if os.path.isfile(repo_key_path):
    with open(repo_key_path, "r", encoding="utf-8-sig") as fh:
        expected_key = "".join(fh.read().split()).lower()
    with open(os.path.join(app, "Contents/Resources/ota-signing-public-key.txt"), "r", encoding="utf-8") as fh:
        actual_key = fh.read()
    assert re.fullmatch(r"[0-9a-f]{64}", actual_key), repr(actual_key)
    assert actual_key == expected_key, (actual_key, expected_key)
PY
then
  pass "build-bundle.sh arm64 assembles exact colocated Rust layout, stamped plists, PkgInfo, and payloads"
else
  fail "build-bundle.sh arm64 post-build layout verification failed"
fi

run_cmd "$BASH_BIN" "$VALIDATE_SCRIPT" --app "$GOLDEN_APP" --arch arm64 --version "$APP_VERSION" --json
if [ "$LAST_RC" -eq 0 ] && python3 - "$LAST_OUT" "$APP_VERSION" <<'PY'
import json, sys
report = json.loads(open(sys.argv[1], "r", encoding="utf-8").read())
assert report["valid"] is True, report
assert report["mode"] == "app", report
assert report["bundleIdentifier"] == "com.mypowertools.desktop", report
assert report["version"] == sys.argv[2], report
assert report["minOsVersion"] == "13.0", report
assert report["errors"] == [], report
PY
then
  pass "validate-bundle.sh accepts golden arm64 bundle with JSON report"
else
  fail "validate-bundle.sh rejected golden arm64 bundle (rc=$LAST_RC stdout=$(cat "$LAST_OUT") stderr=$(cat "$LAST_ERR"))"
fi

# ---------------------------------------------------------------------------
# T02: Real build-bundle.sh (x64, --include-optional-helpers, separate --capture-bin)
# ---------------------------------------------------------------------------
X64_BINS="$WORK_ROOT/bins-x64"
X64_OUT="$WORK_ROOT/out-x64"
X64_CAPTURE_DIR="$WORK_ROOT/separate-capture"
X64_VERSION="0.4.2"
populate_bin_dir "$X64_STUB" "$X64_BINS" "mpt-capture"
mkdir -p "$X64_CAPTURE_DIR"
cp "$X64_STUB" "$X64_CAPTURE_DIR/mpt-capture"
chmod 755 "$X64_CAPTURE_DIR/mpt-capture"

run_cmd "$BASH_BIN" "$BUILD_SCRIPT" \
  --arch x64 \
  --profile release \
  --version "$X64_VERSION" \
  --bin-dir "$X64_BINS" \
  --capture-bin "$X64_CAPTURE_DIR/mpt-capture" \
  --output-root "$X64_OUT" \
  --include-optional-helpers

X64_APP="$X64_OUT/MyPowerTools.app"
if [ "$LAST_RC" -eq 0 ] && python3 - "$X64_APP" "$X64_VERSION" <<'PY'
import os, plistlib, sys
app, version = sys.argv[1:3]
expected = (
    ("MyPowerTools Runner.app", "com.mypowertools.runner", "mpt-core", True, False),
    ("MyPowerTools Web.app", "com.mypowertools.web", "mpt-web", True, False),
    ("MyPowerTools Shell.app", "com.mypowertools.shell", "MyPowerTools", True, False),
    ("MyPowerTools ServiceManager.app", "com.mypowertools.servicemanager", "mpt-core", False, True),
    ("MyPowerTools Remote Notifications.app", "com.mypowertools.remote-notifications", "mpt-core", True, False),
)
for name, bid, exe, req_lsui, req_bg in expected:
    hdir = os.path.join(app, "Contents/MacOS/Helpers", name)
    with open(os.path.join(hdir, "Contents/Info.plist"), "rb") as fh:
        hp = plistlib.load(fh)
    assert hp["CFBundleIdentifier"] == bid, (name, hp)
    assert hp["CFBundleExecutable"] == exe, (name, hp)
    assert hp["CFBundleShortVersionString"] == version, (name, hp)
    assert hp["CFBundleVersion"] == version, (name, hp)
    assert hp["LSMinimumSystemVersion"] == "13.0", (name, hp)
    assert "CFBundleURLTypes" not in hp, (name, hp)
    if req_lsui:
        assert hp.get("LSUIElement") is True, (name, hp)
    if req_bg:
        assert hp.get("LSBackgroundOnly") is True, (name, hp)
    with open(os.path.join(hdir, "Contents/PkgInfo"), "rb") as fh:
        assert fh.read() == b"APPL????", name
    exe_path = os.path.join(hdir, "Contents/MacOS", exe)
    assert os.path.isfile(exe_path), exe_path
PY
then
  pass "build-bundle.sh x64 materializes all 5 helpers and honors separate --capture-bin"
else
  fail "build-bundle.sh x64 with --include-optional-helpers failed (rc=$LAST_RC stderr=$(cat "$LAST_ERR"))"
fi

# ---------------------------------------------------------------------------
# T03: Real build-bundle.sh catches every missing Rust binary
# ---------------------------------------------------------------------------
for missing_bin in MyPowerTools mpt-core mpt mpt-transfer-mcp mpt-web mpt-updater mpt-capture; do
  MISSING_BINS="$WORK_ROOT/missing-$missing_bin"
  MISSING_OUT="$WORK_ROOT/missing-out-$missing_bin"
  populate_bin_dir "$ARM64_STUB" "$MISSING_BINS" "$missing_bin"
  run_cmd "$BASH_BIN" "$BUILD_SCRIPT" \
    --arch arm64 \
    --profile release \
    --version "$APP_VERSION" \
    --bin-dir "$MISSING_BINS" \
    --capture-bin "$MISSING_BINS/mpt-capture" \
    --output-root "$MISSING_OUT"
  if [ "$LAST_RC" -ne 0 ] && file_contains "$LAST_ERR" "$missing_bin" && [ ! -d "$MISSING_OUT/MyPowerTools.app" ]; then
    pass "build-bundle.sh rejects missing binary $missing_bin"
  else
    fail "build-bundle.sh missing $missing_bin (rc=$LAST_RC stderr=$(cat "$LAST_ERR"))"
  fi
done

# ---------------------------------------------------------------------------
# T04: build-bundle.sh rejects forbidden .NET payload and invalid CLI args
# ---------------------------------------------------------------------------
DOTNET_MODS="$WORK_ROOT/dotnet-mods"
DOTNET_OUT="$WORK_ROOT/dotnet-build-out"
mkdir -p "$DOTNET_MODS"
printf 'not-allowed\n' > "$DOTNET_MODS/System.Private.CoreLib.dll"
run_cmd "$BASH_BIN" "$BUILD_SCRIPT" \
  --arch arm64 \
  --profile release \
  --version "$APP_VERSION" \
  --bin-dir "$ARM64_BINS" \
  --capture-bin "$ARM64_BINS/mpt-capture" \
  --output-root "$DOTNET_OUT" \
  --modules-dir "$DOTNET_MODS"
if [ "$LAST_RC" -ne 0 ] && file_contains "$LAST_ERR" "System.Private.CoreLib.dll"; then
  pass "build-bundle.sh fails fast via validate-bundle.sh on legacy .NET payload"
else
  fail "build-bundle.sh did not reject legacy .NET payload (rc=$LAST_RC stderr=$(cat "$LAST_ERR"))"
fi

run_cmd "$BASH_BIN" "$BUILD_SCRIPT" --arch arm32 --bin-dir "$ARM64_BINS" --output-root "$WORK_ROOT/bad-arch"
if [ "$LAST_RC" -ne 0 ]; then
  pass "build-bundle.sh rejects invalid --arch"
else
  fail "build-bundle.sh accepted invalid --arch"
fi

run_cmd "$BASH_BIN" "$BUILD_SCRIPT" --arch arm64 --profile fast --bin-dir "$ARM64_BINS" --output-root "$WORK_ROOT/bad-prof"
if [ "$LAST_RC" -ne 0 ]; then
  pass "build-bundle.sh rejects invalid --profile"
else
  fail "build-bundle.sh accepted invalid --profile"
fi

run_cmd "$BASH_BIN" "$BUILD_SCRIPT" --arch arm64 --version "v$APP_VERSION" --bin-dir "$ARM64_BINS" --output-root "$WORK_ROOT/bad-ver"
if [ "$LAST_RC" -ne 0 ]; then
  pass "build-bundle.sh rejects invalid --version"
else
  fail "build-bundle.sh accepted invalid --version"
fi

# ---------------------------------------------------------------------------
# T05: validate-bundle.sh catches every missing required executable
# ---------------------------------------------------------------------------
for rel_exec in \
  "Contents/MacOS/MyPowerTools" \
  "Contents/MacOS/mpt-core" \
  "Contents/MacOS/mpt-web" \
  "Contents/MacOS/mpt-updater" \
  "Contents/MacOS/mpt-capture" \
  "Contents/MacOS/Cli/mpt" \
  "Contents/MacOS/Cli/mpt-updater" \
  "Contents/MacOS/Cli/mpt-transfer-mcp" \
  "Contents/MacOS/Helpers/MyPowerTools Runner.app/Contents/MacOS/mpt-core" \
  "Contents/MacOS/Helpers/MyPowerTools Web.app/Contents/MacOS/mpt-web"; do
  BAD_APP="$WORK_ROOT/bundles/missing-exec.app"
  copy_bundle "$GOLDEN_APP" "$BAD_APP"
  rm -f "$BAD_APP/$rel_exec"
  expect_validate_error "validate-bundle.sh rejects missing $rel_exec" "$rel_exec" --app "$BAD_APP" --arch arm64
done

# ---------------------------------------------------------------------------
# T06: validate-bundle.sh catches non-executable binary
# ---------------------------------------------------------------------------
BAD_APP="$WORK_ROOT/bundles/non-exec.app"
copy_bundle "$GOLDEN_APP" "$BAD_APP"
chmod 644 "$BAD_APP/Contents/MacOS/mpt-capture"
expect_validate_error "validate-bundle.sh rejects missing execute bit" "execute bit|mpt-capture" --app "$BAD_APP" --arch arm64

# ---------------------------------------------------------------------------
# T07 & T08: validate-bundle.sh catches invalid helper layout and identities
# ---------------------------------------------------------------------------
BAD_APP="$WORK_ROOT/bundles/missing-runner-helper.app"
copy_bundle "$GOLDEN_APP" "$BAD_APP"
rm -rf "$BAD_APP/Contents/MacOS/Helpers/MyPowerTools Runner.app"
expect_validate_error "validate-bundle.sh rejects missing Runner helper bundle" "MyPowerTools Runner.app" --app "$BAD_APP" --arch arm64

BAD_APP="$WORK_ROOT/bundles/missing-web-helper.app"
copy_bundle "$GOLDEN_APP" "$BAD_APP"
rm -rf "$BAD_APP/Contents/MacOS/Helpers/MyPowerTools Web.app"
expect_validate_error "validate-bundle.sh rejects missing Web helper bundle" "MyPowerTools Web.app" --app "$BAD_APP" --arch arm64

BAD_APP="$WORK_ROOT/bundles/helper-url-scheme.app"
copy_bundle "$GOLDEN_APP" "$BAD_APP"
python3 - "$BAD_APP/Contents/MacOS/Helpers/MyPowerTools Runner.app/Contents/Info.plist" <<'PY'
import plistlib, sys
p = sys.argv[1]
with open(p, "rb") as fh:
    pl = plistlib.load(fh)
pl["CFBundleURLTypes"] = [{"CFBundleURLSchemes": ["mypowertools"]}]
with open(p, "wb") as fh:
    plistlib.dump(pl, fh)
PY
expect_validate_error "validate-bundle.sh rejects CFBundleURLTypes on helper" "CFBundleURLTypes" --app "$BAD_APP" --arch arm64

BAD_APP="$WORK_ROOT/bundles/helper-wrong-exe.app"
copy_bundle "$GOLDEN_APP" "$BAD_APP"
python3 - "$BAD_APP/Contents/MacOS/Helpers/MyPowerTools Web.app/Contents/Info.plist" <<'PY'
import plistlib, sys
p = sys.argv[1]
with open(p, "rb") as fh:
    pl = plistlib.load(fh)
pl["CFBundleExecutable"] = "MyPowerTools.Web"
with open(p, "wb") as fh:
    plistlib.dump(pl, fh)
PY
expect_validate_error "validate-bundle.sh rejects wrong helper CFBundleExecutable" "CFBundleExecutable" --app "$BAD_APP" --arch arm64

BAD_APP="$WORK_ROOT/bundles/helper-wrong-id.app"
copy_bundle "$GOLDEN_APP" "$BAD_APP"
python3 - "$BAD_APP/Contents/MacOS/Helpers/MyPowerTools Runner.app/Contents/Info.plist" <<'PY'
import plistlib, sys
p = sys.argv[1]
with open(p, "rb") as fh:
    pl = plistlib.load(fh)
pl["CFBundleIdentifier"] = "com.mypowertools.wrong"
with open(p, "wb") as fh:
    plistlib.dump(pl, fh)
PY
expect_validate_error "validate-bundle.sh rejects wrong helper CFBundleIdentifier" "CFBundleIdentifier" --app "$BAD_APP" --arch arm64

BAD_APP="$WORK_ROOT/bundles/helper-lsui-false.app"
copy_bundle "$GOLDEN_APP" "$BAD_APP"
python3 - "$BAD_APP/Contents/MacOS/Helpers/MyPowerTools Runner.app/Contents/Info.plist" <<'PY'
import plistlib, sys
p = sys.argv[1]
with open(p, "rb") as fh:
    pl = plistlib.load(fh)
pl["LSUIElement"] = False
with open(p, "wb") as fh:
    plistlib.dump(pl, fh)
PY
expect_validate_error "validate-bundle.sh rejects helper LSUIElement=false" "LSUIElement" --app "$BAD_APP" --arch arm64

if [ -d "$X64_APP" ]; then
  BAD_APP="$WORK_ROOT/bundles/helper-sm-bg-false.app"
  copy_bundle "$X64_APP" "$BAD_APP"
  python3 - "$BAD_APP/Contents/MacOS/Helpers/MyPowerTools ServiceManager.app/Contents/Info.plist" <<'PY'
import plistlib, sys
p = sys.argv[1]
with open(p, "rb") as fh:
    pl = plistlib.load(fh)
pl["LSBackgroundOnly"] = False
with open(p, "wb") as fh:
    plistlib.dump(pl, fh)
PY
  expect_validate_error "validate-bundle.sh rejects ServiceManager LSBackgroundOnly=false" "LSBackgroundOnly" --app "$BAD_APP" --arch x64
else
  skip "ServiceManager LSBackgroundOnly=false check skipped (x64 fixture unavailable)"
fi

# ---------------------------------------------------------------------------
# T09: validate-bundle.sh catches invalid outer metadata, layout, symlinks, arch
# ---------------------------------------------------------------------------
BAD_APP="$WORK_ROOT/bundles/outer-wrong-exe.app"
copy_bundle "$GOLDEN_APP" "$BAD_APP"
python3 - "$BAD_APP/Contents/Info.plist" <<'PY'
import plistlib, sys
p = sys.argv[1]
with open(p, "rb") as fh:
    pl = plistlib.load(fh)
pl["CFBundleExecutable"] = "MyPowerTools.Shell.Avalonia"
with open(p, "wb") as fh:
    plistlib.dump(pl, fh)
PY
expect_validate_error "validate-bundle.sh rejects wrong outer CFBundleExecutable" "CFBundleExecutable" --app "$BAD_APP" --arch arm64

BAD_APP="$WORK_ROOT/bundles/outer-wrong-id.app"
copy_bundle "$GOLDEN_APP" "$BAD_APP"
python3 - "$BAD_APP/Contents/Info.plist" <<'PY'
import plistlib, sys
p = sys.argv[1]
with open(p, "rb") as fh:
    pl = plistlib.load(fh)
pl["CFBundleIdentifier"] = "com.example.wrong"
with open(p, "wb") as fh:
    plistlib.dump(pl, fh)
PY
expect_validate_error "validate-bundle.sh rejects wrong outer CFBundleIdentifier" "CFBundleIdentifier" --app "$BAD_APP" --arch arm64

BAD_APP="$WORK_ROOT/bundles/outer-lsui-false.app"
copy_bundle "$GOLDEN_APP" "$BAD_APP"
python3 - "$BAD_APP/Contents/Info.plist" <<'PY'
import plistlib, sys
p = sys.argv[1]
with open(p, "rb") as fh:
    pl = plistlib.load(fh)
pl["LSUIElement"] = False
with open(p, "wb") as fh:
    plistlib.dump(pl, fh)
PY
expect_validate_error "validate-bundle.sh rejects outer LSUIElement=false" "LSUIElement" --app "$BAD_APP" --arch arm64

BAD_APP="$WORK_ROOT/bundles/outer-no-scheme.app"
copy_bundle "$GOLDEN_APP" "$BAD_APP"
python3 - "$BAD_APP/Contents/Info.plist" <<'PY'
import plistlib, sys
p = sys.argv[1]
with open(p, "rb") as fh:
    pl = plistlib.load(fh)
pl["CFBundleURLTypes"] = [{"CFBundleURLSchemes": ["other"]}]
with open(p, "wb") as fh:
    plistlib.dump(pl, fh)
PY
expect_validate_error "validate-bundle.sh rejects missing mypowertools URL scheme" "mypowertools" --app "$BAD_APP" --arch arm64

BAD_APP="$WORK_ROOT/bundles/outer-bad-pkginfo.app"
copy_bundle "$GOLDEN_APP" "$BAD_APP"
printf 'APPL????\n' > "$BAD_APP/Contents/PkgInfo"
expect_validate_error "validate-bundle.sh rejects PkgInfo with trailing newline" "PkgInfo" --app "$BAD_APP" --arch arm64

BAD_APP="$WORK_ROOT/bundles/outer-macos12.app"
copy_bundle "$GOLDEN_APP" "$BAD_APP"
python3 - "$BAD_APP/Contents/Info.plist" <<'PY'
import plistlib, sys
p = sys.argv[1]
with open(p, "rb") as fh:
    pl = plistlib.load(fh)
pl["LSMinimumSystemVersion"] = "12.0"
with open(p, "wb") as fh:
    plistlib.dump(pl, fh)
PY
expect_validate_error "validate-bundle.sh rejects LSMinimumSystemVersion 12.0" "13.0" --app "$BAD_APP" --arch arm64

BAD_APP="$WORK_ROOT/bundles/missing-modules.app"
copy_bundle "$GOLDEN_APP" "$BAD_APP"
rm -rf "$BAD_APP/Contents/MacOS/modules"
expect_validate_error "validate-bundle.sh rejects missing modules directory" "Contents/MacOS/modules" --app "$BAD_APP" --arch arm64

BAD_APP="$WORK_ROOT/bundles/missing-service-units.app"
copy_bundle "$GOLDEN_APP" "$BAD_APP"
rm -rf "$BAD_APP/Contents/MacOS/ServiceUnits"
expect_validate_error "validate-bundle.sh rejects missing ServiceUnits directory" "Contents/MacOS/ServiceUnits" --app "$BAD_APP" --arch arm64

expect_validate_error "validate-bundle.sh rejects version mismatch" "Version mismatch" --app "$GOLDEN_APP" --arch arm64 --version "9.9.9"

BAD_APP="$WORK_ROOT/bundles/bad-pubkey.app"
copy_bundle "$GOLDEN_APP" "$BAD_APP"
mkdir -p "$BAD_APP/Contents/Resources"
printf 'not-a-hex-key' > "$BAD_APP/Contents/Resources/ota-signing-public-key.txt"
expect_validate_error "validate-bundle.sh rejects invalid Ed25519 public key" "ota-signing-public-key.txt" --app "$BAD_APP" --arch arm64

BAD_APP="$WORK_ROOT/bundles/escaping-symlink.app"
copy_bundle "$GOLDEN_APP" "$BAD_APP"
printf 'outside\n' > "$WORK_ROOT/outside.txt"
ln -s "$WORK_ROOT/outside.txt" "$BAD_APP/Contents/Resources/escape"
expect_validate_error "validate-bundle.sh rejects symlink escaping bundle root" "Symlink escapes" --app "$BAD_APP" --arch arm64

if [ "$UNAME_S" = "Darwin" ]; then
  run_cmd "$BASH_BIN" "$VALIDATE_SCRIPT" --app "$GOLDEN_APP" --arch x64 --json
  if [ "$LAST_RC" -ne 0 ] && file_contains "$LAST_ERR" "Architecture mismatch"; then
    pass "validate-bundle.sh rejects wrong Mach-O architecture slice on macOS"
  else
    fail "validate-bundle.sh did not reject wrong Mach-O slice (rc=$LAST_RC stderr=$(cat "$LAST_ERR"))"
  fi
else
  skip "Mach-O slice mismatch check requires macOS (lipo)"
fi

run_cmd "$BASH_BIN" "$VALIDATE_SCRIPT" --app "$GOLDEN_APP" --installer "$GOLDEN_APP"
if [ "$LAST_RC" -ne 0 ]; then
  pass "validate-bundle.sh rejects passing both --app and --installer"
else
  fail "validate-bundle.sh accepted both --app and --installer"
fi

run_cmd "$BASH_BIN" "$VALIDATE_SCRIPT" --app "$GOLDEN_APP" --arch invalid
if [ "$LAST_RC" -ne 0 ]; then
  pass "validate-bundle.sh rejects invalid --arch"
else
  fail "validate-bundle.sh accepted invalid --arch"
fi

# ---------------------------------------------------------------------------
# T10: validate-bundle.sh catches .NET artifacts and legacy macOS 12 bundle
# ---------------------------------------------------------------------------
for legacy_rel in \
  "Contents/MacOS/dotnet-runtime/placeholder" \
  "Contents/MacOS/libhostfxr.dylib" \
  "Contents/MacOS/libcoreclr.dylib" \
  "Contents/MacOS/libclrjit.dylib" \
  "Contents/MacOS/libhostpolicy.dylib" \
  "Contents/MacOS/System.Private.CoreLib.dll" \
  "Contents/MacOS/MyPowerTools.Shell.Avalonia" \
  "Contents/MacOS/MyPowerTools.Runner" \
  "Contents/MacOS/MyPowerTools.ServiceManager" \
  "Contents/MacOS/MyPowerTools.Cli" \
  "Contents/MacOS/RemoteNotifications.Service" \
  "Contents/MacOS/MPTAndroidTools.Runtime" \
  "Contents/MacOS/modules/plugin.dll" \
  "Contents/MacOS/modules/plugin.pdb" \
  "Contents/MacOS/modules/app.runtimeconfig.json" \
  "Contents/MacOS/modules/app.deps.json"; do
  BAD_APP="$WORK_ROOT/bundles/legacy-artifact.app"
  copy_bundle "$GOLDEN_APP" "$BAD_APP"
  mkdir -p "$(dirname "$BAD_APP/$legacy_rel")"
  printf 'legacy\n' > "$BAD_APP/$legacy_rel"
  artifact_name="$(basename "$legacy_rel")"
  if [ "$legacy_rel" = "Contents/MacOS/dotnet-runtime/placeholder" ]; then
    artifact_name="dotnet-runtime"
  fi
  expect_validate_error "validate-bundle.sh rejects legacy artifact $artifact_name" "$artifact_name" --app "$BAD_APP" --arch arm64
done

LEGACY_APP="$WORK_ROOT/bundles/legacy-macos12-dotnet.app"
mkdir -p \
  "$LEGACY_APP/Contents/MacOS/dotnet-runtime" \
  "$LEGACY_APP/Contents/MacOS/modules" \
  "$LEGACY_APP/Contents/MacOS/ServiceUnits" \
  "$LEGACY_APP/Contents/MacOS/Helpers/MyPowerTools Shell.app/Contents/MacOS" \
  "$LEGACY_APP/Contents/MacOS/Helpers/MyPowerTools Runner.app/Contents/MacOS" \
  "$LEGACY_APP/Contents/MacOS/Helpers/MyPowerTools ServiceManager.app/Contents/MacOS"
printf 'APPL????' > "$LEGACY_APP/Contents/PkgInfo"
cat > "$LEGACY_APP/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>com.mypowertools.desktop</string>
  <key>CFBundleExecutable</key><string>MyPowerTools</string>
  <key>CFBundleShortVersionString</key><string>0.3.27</string>
  <key>CFBundleVersion</key><string>0.3.27</string>
  <key>LSMinimumSystemVersion</key><string>12.0</string>
  <key>LSUIElement</key><true/>
  <key>CFBundleURLTypes</key><array><dict>
    <key>CFBundleURLSchemes</key><array><string>mypowertools</string></array>
  </dict></array>
</dict>
</plist>
PLIST
cp "$ARM64_STUB" "$LEGACY_APP/Contents/MacOS/MyPowerTools"
chmod 755 "$LEGACY_APP/Contents/MacOS/MyPowerTools"
printf 'legacy\n' > "$LEGACY_APP/Contents/MacOS/dotnet-runtime/libhostfxr.dylib"
printf 'legacy\n' > "$LEGACY_APP/Contents/MacOS/modules/MyPowerTools.dll"
printf 'legacy\n' > "$LEGACY_APP/Contents/MacOS/Helpers/MyPowerTools Shell.app/Contents/MacOS/MyPowerTools.Shell.Avalonia"
printf 'legacy\n' > "$LEGACY_APP/Contents/MacOS/Helpers/MyPowerTools Runner.app/Contents/MacOS/MyPowerTools.Runner"
printf 'legacy\n' > "$LEGACY_APP/Contents/MacOS/Helpers/MyPowerTools ServiceManager.app/Contents/MacOS/MyPowerTools.ServiceManager"
expect_validate_error \
  "validate-bundle.sh rejects full legacy macOS 12 .NET bundle" \
  "13.0|mpt-core|mpt-capture|dotnet-runtime|libhostfxr.dylib|MyPowerTools.dll" \
  --app "$LEGACY_APP" --arch arm64

# ---------------------------------------------------------------------------
# T11: Canonical Rust file manifest + valid macOS 13+ OTA channel feed
# ---------------------------------------------------------------------------
MANIFEST_DIR="$WORK_ROOT/feeds"
mkdir -p "$MANIFEST_DIR"
MANIFEST_PATH="$MANIFEST_DIR/MyPowerTools-macos13-arm64.manifest.json"
VALID_FEED="$MANIFEST_DIR/channel-stable-macos13-arm64.json"
ZIP_SHA="1111111111111111111111111111111111111111111111111111111111111111"

if MANIFEST_SHA="$(python3 - "$GOLDEN_APP" "$MANIFEST_PATH" "$APP_VERSION" <<'PY'
import datetime, hashlib, json, os, re, sys

root = os.path.abspath(sys.argv[1])
out_path = os.path.abspath(sys.argv[2])
version = sys.argv[3]

records = []
total_bytes = 0
for dirpath, dirnames, filenames in os.walk(root, followlinks=False):
    dirnames[:] = sorted(d for d in dirnames if not os.path.islink(os.path.join(dirpath, d)))
    for filename in sorted(filenames):
        full = os.path.join(dirpath, filename)
        if os.path.islink(full):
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

# Verify manifest matches Rust updater/installer-mac contract and bundle bytes.
with open(out_path, "r", encoding="utf-8") as fh:
    parsed = json.load(fh)
assert parsed["schemaVersion"] == 1
assert parsed["kind"] == "mypowertools-ota-file-manifest"
assert parsed["product"] == "MyPowerTools"
assert parsed["version"] == version
assert parsed["minOsVersion"] == "13.0"
assert parsed["runtime"] == "rust"
assert parsed["fileCount"] == len(parsed["files"])
assert parsed["totalBytes"] == sum(item["length"] for item in parsed["files"])

seen = set()
by_path = {}
forbidden_exts = (".dll", ".pdb", ".runtimeconfig.json", ".deps.json")
for entry in parsed["files"]:
    rel = entry["path"]
    assert "\\" not in rel and not rel.startswith("/") and ".." not in rel.split("/"), rel
    low = rel.lower()
    assert low not in seen, f"duplicate manifest path {rel}"
    assert not low.endswith(forbidden_exts), f"legacy .NET path in manifest: {rel}"
    assert re.fullmatch(r"[0-9a-f]{64}", entry["sha256"]), entry
    seen.add(low)
    by_path[rel] = entry

for required in (
    "Contents/Info.plist",
    "Contents/PkgInfo",
    "Contents/MacOS/MyPowerTools",
    "Contents/MacOS/mpt-core",
    "Contents/MacOS/mpt-web",
    "Contents/MacOS/mpt-updater",
    "Contents/MacOS/mpt-capture",
    "Contents/MacOS/Cli/mpt",
    "Contents/MacOS/Cli/mpt-updater",
    "Contents/MacOS/Cli/mpt-transfer-mcp",
    "Contents/MacOS/Helpers/MyPowerTools Runner.app/Contents/MacOS/mpt-core",
    "Contents/MacOS/Helpers/MyPowerTools Web.app/Contents/MacOS/mpt-web",
    "Contents/MacOS/ServiceUnits/runner-hosted",
):
    assert required in by_path, f"missing from manifest: {required}"
    disk_path = os.path.join(root, required)
    assert by_path[required]["length"] == os.path.getsize(disk_path), required

mh = hashlib.sha256()
with open(out_path, "rb") as fh:
    mh.update(fh.read())
print(mh.hexdigest())
PY
)"; then
  pass "golden arm64 bundle matches canonical Rust file manifest contract"
else
  fail "golden arm64 bundle failed canonical Rust file manifest check"
  exit 1
fi

write_feed_json \
  "$VALID_FEED" \
  1 "mypowertools-ota-channel-feed" "stable" "$APP_VERSION" "macos13-arm64" "13.0" \
  "MyPowerTools-macos13-arm64.zip" "$ZIP_SHA" 4096 \
  "MyPowerTools-macos13-arm64.manifest.json" "$MANIFEST_SHA" "empty"

run_cmd "$BASH_BIN" "$VALIDATE_SCRIPT" \
  --app "$GOLDEN_APP" --arch arm64 --version "$APP_VERSION" --check-ota-feed "$VALID_FEED" --json
if [ "$LAST_RC" -eq 0 ] && python3 - "$LAST_OUT" <<'PY'
import json, sys
report = json.loads(open(sys.argv[1], "r", encoding="utf-8").read())
assert report["valid"] is True, report
assert report["errors"] == [], report
PY
then
  pass "validate-bundle.sh accepts valid macOS 13+ Rust OTA feed"
else
  fail "validate-bundle.sh rejected valid macOS 13+ feed (rc=$LAST_RC stdout=$(cat "$LAST_OUT") stderr=$(cat "$LAST_ERR"))"
fi

# ---------------------------------------------------------------------------
# T12: validate-bundle.sh rejects wrong macOS/legacy/delta/malformed OTA feeds
# ---------------------------------------------------------------------------
FEED_OSX_ARM="$MANIFEST_DIR/channel-stable-osx-arm64.json"
write_feed_json \
  "$FEED_OSX_ARM" \
  1 "mypowertools-ota-channel-feed" "stable" "$APP_VERSION" "osx-arm64" "12.0" \
  "MyPowerTools-osx-arm64.zip" "$ZIP_SHA" 4096 \
  "MyPowerTools-osx-arm64.manifest.json" "$MANIFEST_SHA" "empty"
expect_validate_error "validate-bundle.sh rejects legacy osx-arm64 feed" "collides|13.0|Feed asset mismatch" \
  --app "$GOLDEN_APP" --arch arm64 --check-ota-feed "$FEED_OSX_ARM"

FEED_OSX_X64="$MANIFEST_DIR/channel-stable-osx-x64.json"
write_feed_json \
  "$FEED_OSX_X64" \
  1 "mypowertools-ota-channel-feed" "stable" "$APP_VERSION" "osx-x64" "12.0" \
  "MyPowerTools-osx-x64.zip" "$ZIP_SHA" 4096 \
  "MyPowerTools-osx-x64.manifest.json" "$MANIFEST_SHA" "empty"
expect_validate_error "validate-bundle.sh rejects legacy osx-x64 feed" "collides|13.0" \
  --app "$GOLDEN_APP" --arch x64 --check-ota-feed "$FEED_OSX_X64"

FEED_WIN="$MANIFEST_DIR/channel-stable.json"
write_feed_json \
  "$FEED_WIN" \
  1 "mypowertools-ota-channel-feed" "stable" "$APP_VERSION" "win-x64" "13.0" \
  "MyPowerTools-win-x64.zip" "$ZIP_SHA" 4096 \
  "MyPowerTools-win-x64.manifest.json" "$MANIFEST_SHA" "empty"
expect_validate_error "validate-bundle.sh rejects legacy Windows channel-stable.json" "collides" \
  --app "$GOLDEN_APP" --arch arm64 --check-ota-feed "$FEED_WIN"

FEED_WIN_WEB="$MANIFEST_DIR/channel-stable-web.json"
write_feed_json \
  "$FEED_WIN_WEB" \
  1 "mypowertools-ota-channel-feed" "stable" "$APP_VERSION" "win-x64" "13.0" \
  "MyPowerTools-core-win-x64.zip" "$ZIP_SHA" 4096 \
  "MyPowerTools-core-win-x64.manifest.json" "$MANIFEST_SHA" "empty"
expect_validate_error "validate-bundle.sh rejects legacy Windows web feed" "collides" \
  --app "$GOLDEN_APP" --arch arm64 --check-ota-feed "$FEED_WIN_WEB"

FEED_NO_13="$MANIFEST_DIR/channel-stable-macos-arm64.json"
write_feed_json \
  "$FEED_NO_13" \
  1 "mypowertools-ota-channel-feed" "stable" "$APP_VERSION" "macos-arm64" "13.0" \
  "MyPowerTools-macos13-arm64.zip" "$ZIP_SHA" 4096 \
  "MyPowerTools-macos13-arm64.manifest.json" "$MANIFEST_SHA" "empty"
expect_validate_error "validate-bundle.sh rejects feed name missing macos13 infix" "collides" \
  --app "$GOLDEN_APP" --arch arm64 --check-ota-feed "$FEED_NO_13"

FEED_MIN12="$WORK_ROOT/feeds-min12/channel-stable-macos13-arm64.json"
write_feed_json \
  "$FEED_MIN12" \
  1 "mypowertools-ota-channel-feed" "stable" "$APP_VERSION" "macos13-arm64" "12.0" \
  "MyPowerTools-macos13-arm64.zip" "$ZIP_SHA" 4096 \
  "MyPowerTools-macos13-arm64.manifest.json" "$MANIFEST_SHA" "empty"
expect_validate_error "validate-bundle.sh rejects feed with minOsVersion 12.0" "13.0" \
  --app "$GOLDEN_APP" --arch arm64 --check-ota-feed "$FEED_MIN12"

FEED_LEGACY_ASSET="$WORK_ROOT/feeds-legacy-asset/channel-stable-macos13-arm64.json"
write_feed_json \
  "$FEED_LEGACY_ASSET" \
  1 "mypowertools-ota-channel-feed" "stable" "$APP_VERSION" "macos13-arm64" "13.0" \
  "MyPowerTools-osx-arm64.zip" "$ZIP_SHA" 4096 \
  "MyPowerTools-macos13-arm64.manifest.json" "$MANIFEST_SHA" "empty"
expect_validate_error "validate-bundle.sh rejects legacy zip asset inside macos13 feed" "Feed asset mismatch" \
  --app "$GOLDEN_APP" --arch arm64 --check-ota-feed "$FEED_LEGACY_ASSET"

FEED_LEGACY_MANIFEST="$WORK_ROOT/feeds-legacy-manifest/channel-stable-macos13-arm64.json"
write_feed_json \
  "$FEED_LEGACY_MANIFEST" \
  1 "mypowertools-ota-channel-feed" "stable" "$APP_VERSION" "macos13-arm64" "13.0" \
  "MyPowerTools-macos13-arm64.zip" "$ZIP_SHA" 4096 \
  "MyPowerTools-osx-arm64.manifest.json" "$MANIFEST_SHA" "empty"
expect_validate_error "validate-bundle.sh rejects legacy manifest asset inside macos13 feed" "Feed manifestAsset mismatch" \
  --app "$GOLDEN_APP" --arch arm64 --check-ota-feed "$FEED_LEGACY_MANIFEST"

FEED_WRONG_ARCH="$WORK_ROOT/feeds-wrong-arch/channel-stable-macos13-arm64.json"
write_feed_json \
  "$FEED_WRONG_ARCH" \
  1 "mypowertools-ota-channel-feed" "stable" "$APP_VERSION" "macos13-x64" "13.0" \
  "MyPowerTools-macos13-x64.zip" "$ZIP_SHA" 4096 \
  "MyPowerTools-macos13-x64.manifest.json" "$MANIFEST_SHA" "empty"
expect_validate_error "validate-bundle.sh rejects x64 feed assets when --arch arm64" "Feed asset mismatch|Feed manifestAsset mismatch" \
  --app "$GOLDEN_APP" --arch arm64 --check-ota-feed "$FEED_WRONG_ARCH"

FEED_DELTA="$WORK_ROOT/feeds-delta/channel-stable-macos13-arm64.json"
write_feed_json \
  "$FEED_DELTA" \
  1 "mypowertools-ota-channel-feed" "stable" "$APP_VERSION" "macos13-arm64" "13.0" \
  "MyPowerTools-macos13-arm64.zip" "$ZIP_SHA" 4096 \
  "MyPowerTools-macos13-arm64.manifest.json" "$MANIFEST_SHA" "nonempty"
expect_validate_error "validate-bundle.sh rejects non-empty deltas in macOS feed" "delta" \
  --app "$GOLDEN_APP" --arch arm64 --check-ota-feed "$FEED_DELTA"

FEED_BAD_KIND="$WORK_ROOT/feeds-bad-kind/channel-stable-macos13-arm64.json"
write_feed_json \
  "$FEED_BAD_KIND" \
  2 "legacy-feed" "stable" "$APP_VERSION" "macos13-arm64" "13.0" \
  "MyPowerTools-macos13-arm64.zip" "$ZIP_SHA" 4096 \
  "MyPowerTools-macos13-arm64.manifest.json" "$MANIFEST_SHA" "empty"
expect_validate_error "validate-bundle.sh rejects bad feed schemaVersion/kind" "schemaVersion/kind" \
  --app "$GOLDEN_APP" --arch arm64 --check-ota-feed "$FEED_BAD_KIND"

FEED_BAD_SHA="$WORK_ROOT/feeds-bad-sha/channel-stable-macos13-arm64.json"
write_feed_json \
  "$FEED_BAD_SHA" \
  1 "mypowertools-ota-channel-feed" "stable" "$APP_VERSION" "macos13-arm64" "13.0" \
  "MyPowerTools-macos13-arm64.zip" "bad" 4096 \
  "MyPowerTools-macos13-arm64.manifest.json" "bad" "empty"
expect_validate_error "validate-bundle.sh rejects invalid feed sha256/manifestSha256" "full.sha256|full.manifestSha256" \
  --app "$GOLDEN_APP" --arch arm64 --check-ota-feed "$FEED_BAD_SHA"

FEED_ZERO_SIZE="$WORK_ROOT/feeds-zero-size/channel-stable-macos13-arm64.json"
write_feed_json \
  "$FEED_ZERO_SIZE" \
  1 "mypowertools-ota-channel-feed" "stable" "$APP_VERSION" "macos13-arm64" "13.0" \
  "MyPowerTools-macos13-arm64.zip" "$ZIP_SHA" 0 \
  "MyPowerTools-macos13-arm64.manifest.json" "$MANIFEST_SHA" "empty"
expect_validate_error "validate-bundle.sh rejects zero feed size" "full.size" \
  --app "$GOLDEN_APP" --arch arm64 --check-ota-feed "$FEED_ZERO_SIZE"

expect_validate_error "validate-bundle.sh rejects missing OTA feed path" "not found" \
  --app "$GOLDEN_APP" --arch arm64 --check-ota-feed "$MANIFEST_DIR/does-not-exist-macos13-arm64.json"

printf 'SUMMARY: passed=%d failed=%d skipped=%d\n' "$PASS_COUNT" "$FAIL_COUNT" "$SKIP_COUNT"
if [ "$FAIL_COUNT" -ne 0 ]; then
  exit 1
fi
