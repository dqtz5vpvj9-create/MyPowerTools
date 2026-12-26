#!/usr/bin/env bash
set -euo pipefail

# Validates macOS 13+ Rust app/installer bundles and optional OTA feed documents.
# Works structurally on Linux/macOS via python3 stdlib plistlib without running the app;
# runs plutil/lipo/otool/codesign when executed on macOS.

APP_BUNDLE=""
INSTALLER_BUNDLE=""
ARCH=""
EXPECTED_VERSION=""
FEED_PATH=""
VERIFY_SIGNATURE="0"
CHECK_LINKAGE="0"
JSON_OUT="0"

usage() {
  cat <<'EOF'
Usage: validate-bundle.sh (--app <MyPowerTools.app> | --installer <MyPowerTools Installer.app>) [options]
  --arch <arm64|x64>         Expected single-arch Mach-O slice
  --version <X.Y.Z>          Expected CFBundleShortVersionString
  --check-ota-feed <path>    Validate a macOS 13+ channel feed JSON for separation and no deltas
  --verify-signature         Run codesign --verify --deep --strict (macOS only)
  --check-linkage            Verify otool -L uses only /usr/lib and /System/Library (macOS only)
  --json                     Print JSON report
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --app) APP_BUNDLE="$2"; shift 2 ;;
    --installer) INSTALLER_BUNDLE="$2"; shift 2 ;;
    --arch) ARCH="$2"; shift 2 ;;
    --version) EXPECTED_VERSION="$2"; shift 2 ;;
    --check-ota-feed) FEED_PATH="$2"; shift 2 ;;
    --verify-signature) VERIFY_SIGNATURE="1"; shift ;;
    --check-linkage) CHECK_LINKAGE="1"; shift ;;
    --json) JSON_OUT="1"; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

if [ -n "$APP_BUNDLE" ] && [ -n "$INSTALLER_BUNDLE" ]; then
  echo "Pass either --app or --installer, not both." >&2
  exit 2
fi
if [ -z "$APP_BUNDLE" ] && [ -z "$INSTALLER_BUNDLE" ]; then
  echo "Missing --app or --installer." >&2
  usage >&2
  exit 2
fi
if [ -n "$ARCH" ] && [ "$ARCH" != "arm64" ] && [ "$ARCH" != "x64" ]; then
  echo "Invalid --arch '$ARCH' (expected arm64 or x64)." >&2
  exit 2
fi

TARGET="${APP_BUNDLE:-$INSTALLER_BUNDLE}"
TARGET="${TARGET%/}"
MODE="app"
if [ -n "$INSTALLER_BUNDLE" ]; then
  MODE="installer"
fi

if REPORT_JSON="$(python3 - "$MODE" "$TARGET" "$ARCH" "$EXPECTED_VERSION" "$FEED_PATH" <<'PY'
import json, os, plistlib, re, sys

mode, target, arch, expected_version, feed_path = sys.argv[1:6]
errors = []
warnings = []

FORBIDDEN_NAMES = {
    "dotnet-runtime",
    "libhostfxr.dylib",
    "libcoreclr.dylib",
    "libclrjit.dylib",
    "libhostpolicy.dylib",
    "System.Private.CoreLib.dll",
    "MyPowerTools.Shell.Avalonia",
    "MyPowerTools.Runner",
    "MyPowerTools.ServiceManager",
    "MyPowerTools.Cli",
    "MyPowerToolsInstaller",
    "RemoteNotifications.Service",
    "MPTAndroidTools.Runtime",
}
FORBIDDEN_EXTS = (".dll", ".pdb", ".runtimeconfig.json", ".deps.json")

REQUIRED_APP_EXECUTABLES = (
    "Contents/MacOS/MyPowerTools",
    "Contents/MacOS/mpt-core",
    "Contents/MacOS/mpt-web",
    "Contents/MacOS/mpt-updater",
    "Contents/MacOS/mpt-capture",
    "Contents/MacOS/Cli/mpt",
    "Contents/MacOS/Cli/mpt-updater",
    "Contents/MacOS/Cli/mpt-transfer-mcp",
)

def valid_version(v):
    return isinstance(v, str) and bool(re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", v))

def min_os_ok(v):
    if not isinstance(v, str):
        return False
    parts = v.strip().split(".")
    if len(parts) not in (2, 3) or not all(p.isdigit() for p in parts):
        return False
    return int(parts[0]) >= 13

def load_plist(path):
    with open(path, "rb") as fh:
        return plistlib.load(fh)

def check_pkg_info(bundle_dir, label):
    pkg_info = os.path.join(bundle_dir, "Contents/PkgInfo")
    if not os.path.isfile(pkg_info):
        errors.append(f"{label} missing Contents/PkgInfo")
        return
    with open(pkg_info, "rb") as fh:
        data = fh.read()
    if data != b"APPL????":
        errors.append(f"{label} Contents/PkgInfo must be exactly 'APPL????', got {data!r}")

def check_public_key():
    key_path = os.path.join(target, "Contents/Resources/ota-signing-public-key.txt")
    if not os.path.isfile(key_path):
        warnings.append("Contents/Resources/ota-signing-public-key.txt is absent")
        return
    with open(key_path, "r", encoding="utf-8-sig") as fh:
        key = fh.read().strip()
    if not re.fullmatch(r"[0-9a-fA-F]{64}", key):
        errors.append("Contents/Resources/ota-signing-public-key.txt must contain a 64-char hex Ed25519 key")

def check_exec(rel):
    full = os.path.join(target, rel)
    if not os.path.isfile(full):
        errors.append(f"Missing required executable: {rel}")
    elif os.name == "posix" and not os.access(full, os.X_OK):
        errors.append(f"Executable lacks execute bit: {rel}")

def check_helper(name, expected_id, expected_exe, require_lsui, require_bg, required):
    helper_dir = os.path.join(target, "Contents/MacOS/Helpers", name)
    if not os.path.isdir(helper_dir):
        if required:
            errors.append(f"Missing required helper bundle: Contents/MacOS/Helpers/{name}")
        return
    plist_path = os.path.join(helper_dir, "Contents/Info.plist")
    if not os.path.isfile(plist_path):
        errors.append(f"Helper missing Info.plist: {name}")
        return
    pl = load_plist(plist_path)
    if pl.get("CFBundleIdentifier") != expected_id:
        errors.append(f"Helper {name} CFBundleIdentifier mismatch: {pl.get('CFBundleIdentifier')!r} != {expected_id!r}")
    if pl.get("CFBundleExecutable") != expected_exe:
        errors.append(f"Helper {name} CFBundleExecutable mismatch: {pl.get('CFBundleExecutable')!r} != {expected_exe!r}")
    if not min_os_ok(pl.get("LSMinimumSystemVersion")):
        errors.append(f"Helper {name} LSMinimumSystemVersion must be >= 13.0, got {pl.get('LSMinimumSystemVersion')!r}")
    if require_lsui and pl.get("LSUIElement") is not True:
        errors.append(f"Helper {name} must set LSUIElement=true")
    if require_bg and pl.get("LSBackgroundOnly") is not True:
        errors.append(f"Helper {name} must set LSBackgroundOnly=true")
    if "CFBundleURLTypes" in pl:
        errors.append(f"Helper {name} must not declare CFBundleURLTypes")
    check_pkg_info(helper_dir, f"Helper {name}")
    check_exec(f"Contents/MacOS/Helpers/{name}/Contents/MacOS/{expected_exe}")

info_path = os.path.join(target, "Contents/Info.plist")
bundle_id = None
version = None
min_os = None
if not os.path.isfile(info_path):
    errors.append("Missing Contents/Info.plist")
else:
    try:
        info = load_plist(info_path)
    except Exception as exc:
        info = {}
        errors.append(f"Invalid Contents/Info.plist XML: {exc}")
    bundle_id = info.get("CFBundleIdentifier")
    version = info.get("CFBundleShortVersionString")
    min_os = info.get("LSMinimumSystemVersion")
    if not min_os_ok(min_os):
        errors.append(f"LSMinimumSystemVersion must be >= 13.0, got {min_os!r}")
    if not valid_version(version):
        errors.append(f"Invalid CFBundleShortVersionString: {version!r}")
    elif expected_version and version != expected_version:
        errors.append(f"Version mismatch: bundle={version!r}, expected={expected_version!r}")
    check_pkg_info(target, "Bundle")
    check_public_key()

    if mode == "app":
        if bundle_id != "com.mypowertools.desktop":
            errors.append(f"Unexpected CFBundleIdentifier: {bundle_id!r}")
        if info.get("CFBundleExecutable") != "MyPowerTools":
            errors.append(f"Unexpected CFBundleExecutable: {info.get('CFBundleExecutable')!r}")
        if info.get("LSUIElement") is not True:
            errors.append("Outer MyPowerTools.app must set LSUIElement=true")
        schemes = [
            s
            for entry in (info.get("CFBundleURLTypes") or [])
            if isinstance(entry, dict)
            for s in (entry.get("CFBundleURLSchemes") or [])
        ]
        if "mypowertools" not in schemes:
            errors.append("Outer MyPowerTools.app must declare URL scheme 'mypowertools'")
        for rel in REQUIRED_APP_EXECUTABLES:
            check_exec(rel)
        for rel in ("Contents/MacOS/modules", "Contents/MacOS/ServiceUnits"):
            if not os.path.isdir(os.path.join(target, rel)):
                errors.append(f"Missing required payload directory: {rel}")
        check_helper("MyPowerTools Runner.app", "com.mypowertools.runner", "mpt-core", True, False, True)
        check_helper("MyPowerTools Web.app", "com.mypowertools.web", "mpt-web", True, False, True)
        check_helper("MyPowerTools Shell.app", "com.mypowertools.shell", "MyPowerTools", True, False, False)
        check_helper("MyPowerTools ServiceManager.app", "com.mypowertools.servicemanager", "mpt-core", False, True, False)
        check_helper("MyPowerTools Remote Notifications.app", "com.mypowertools.remote-notifications", "mpt-core", True, False, False)
        if not os.path.isfile(os.path.join(target, "Contents/MacOS/ServiceUnits/runner-hosted")):
            warnings.append("ServiceUnits/runner-hosted marker is absent")
    else:
        if bundle_id != "com.mypowertools.installer":
            errors.append(f"Unexpected installer CFBundleIdentifier: {bundle_id!r}")
        if info.get("CFBundleExecutable") != "mpt-installer-mac":
            errors.append(f"Unexpected installer CFBundleExecutable: {info.get('CFBundleExecutable')!r}")
        check_exec("Contents/MacOS/mpt-installer-mac")
        check_exec("Contents/MacOS/mpt-updater")

# Reject legacy .NET artifacts and symlinks escaping the bundle root.
real_target = os.path.realpath(target)
for dirpath, dirnames, filenames in os.walk(target, followlinks=False):
    for name in list(dirnames) + list(filenames):
        full = os.path.join(dirpath, name)
        rel = os.path.relpath(full, target)
        if name in FORBIDDEN_NAMES:
            errors.append(f"Forbidden legacy .NET artifact: {rel}")
        if name.lower().endswith(FORBIDDEN_EXTS):
            errors.append(f"Forbidden legacy .NET file: {rel}")
        if os.path.islink(full):
            resolved = os.path.realpath(full)
            if resolved != real_target and not resolved.startswith(real_target + os.sep):
                errors.append(f"Symlink escapes bundle root: {rel} -> {os.readlink(full)}")

# Optional OTA feed separation check.
if feed_path:
    if not os.path.isfile(feed_path):
        errors.append(f"OTA feed file not found: {feed_path}")
    else:
        feed_name = os.path.basename(feed_path)
        lower_name = feed_name.lower()
        if (
            "macos13" not in lower_name
            or "osx-" in lower_name
            or "win-x64" in lower_name
            or lower_name in ("channel-stable.json", "channel-nightly.json", "channel-local.json")
            or lower_name.endswith("-web.json")
            or "-macos-arm64" in lower_name
            or "-macos-x64" in lower_name
        ):
            errors.append(f"Feed filename collides with legacy Windows/macOS 12 feeds: {feed_name}")
        with open(feed_path, "r", encoding="utf-8-sig") as fh:
            feed = json.load(fh)
        if feed.get("schemaVersion") != 1 or feed.get("kind") != "mypowertools-ota-channel-feed":
            errors.append("Invalid OTA feed schemaVersion/kind")
        if not min_os_ok(feed.get("minOsVersion")):
            errors.append(f"Feed minOsVersion must be >= 13.0, got {feed.get('minOsVersion')!r}")
        deltas = feed.get("deltas")
        if deltas not in (None, []):
            errors.append("macOS 13+ OTA feed must not include delta packages")
        full = feed.get("full") or {}
        if arch:
            expected_zip = f"MyPowerTools-macos13-{arch}.zip"
            expected_manifest = f"MyPowerTools-macos13-{arch}.manifest.json"
            if full.get("asset") != expected_zip:
                errors.append(f"Feed asset mismatch: {full.get('asset')!r} != {expected_zip!r}")
            if full.get("manifestAsset") != expected_manifest:
                errors.append(f"Feed manifestAsset mismatch: {full.get('manifestAsset')!r} != {expected_manifest!r}")
        if not re.fullmatch(r"[0-9a-fA-F]{64}", str(full.get("sha256", ""))):
            errors.append("Feed full.sha256 is invalid")
        if not re.fullmatch(r"[0-9a-fA-F]{64}", str(full.get("manifestSha256", ""))):
            errors.append("Feed full.manifestSha256 is invalid")
        if int(full.get("size", 0) or 0) <= 0:
            errors.append("Feed full.size must be positive")

report = {
    "valid": len(errors) == 0,
    "mode": mode,
    "bundle": target,
    "bundleIdentifier": bundle_id,
    "version": version,
    "minOsVersion": min_os,
    "errors": errors,
    "warnings": warnings,
}
print(json.dumps(report, indent=2))
sys.exit(0 if report["valid"] else 1)
PY
)"; then
  PY_EXIT=0
else
  PY_EXIT=$?
fi

EXTRA_ERRORS=0
if [ "$(uname -s)" = "Darwin" ]; then
  if [ -f "$TARGET/Contents/Info.plist" ]; then
    /usr/bin/plutil -lint "$TARGET/Contents/Info.plist" >/dev/null || EXTRA_ERRORS=1
  fi
  if [ -d "$TARGET/Contents/MacOS/Helpers" ]; then
    while IFS= read -r helper_plist; do
      [ -n "$helper_plist" ] || continue
      /usr/bin/plutil -lint "$helper_plist" >/dev/null || EXTRA_ERRORS=1
    done < <(find "$TARGET/Contents/MacOS/Helpers" -maxdepth 3 -type f -name 'Info.plist' | sort)
  fi

  if [ -n "$ARCH" ]; then
    EXPECTED_LIPO="arm64"
    if [ "$ARCH" = "x64" ]; then
      EXPECTED_LIPO="x86_64"
    fi
    if [ "$MODE" = "app" ]; then
      CHECK_BINS=(
        "$TARGET/Contents/MacOS/MyPowerTools"
        "$TARGET/Contents/MacOS/mpt-core"
        "$TARGET/Contents/MacOS/mpt-web"
        "$TARGET/Contents/MacOS/mpt-updater"
        "$TARGET/Contents/MacOS/mpt-capture"
        "$TARGET/Contents/MacOS/Cli/mpt"
        "$TARGET/Contents/MacOS/Cli/mpt-updater"
        "$TARGET/Contents/MacOS/Cli/mpt-transfer-mcp"
        "$TARGET/Contents/MacOS/Helpers/MyPowerTools Runner.app/Contents/MacOS/mpt-core"
        "$TARGET/Contents/MacOS/Helpers/MyPowerTools Web.app/Contents/MacOS/mpt-web"
      )
    else
      CHECK_BINS=(
        "$TARGET/Contents/MacOS/mpt-installer-mac"
        "$TARGET/Contents/MacOS/mpt-updater"
      )
    fi
    for bin_path in "${CHECK_BINS[@]}"; do
      [ -f "$bin_path" ] || continue
      ACTUAL_LIPO="$(/usr/bin/lipo -archs "$bin_path" 2>/dev/null || true)"
      if [ "$ACTUAL_LIPO" != "$EXPECTED_LIPO" ]; then
        echo "Architecture mismatch for $bin_path: expected '$EXPECTED_LIPO', got '$ACTUAL_LIPO'" >&2
        EXTRA_ERRORS=1
      fi
      if [ "$CHECK_LINKAGE" = "1" ]; then
        BAD_LIBS="$(/usr/bin/otool -L "$bin_path" | tail -n +2 | awk '{print $1}' | grep -E '^/' | grep -vE '^(/usr/lib/|/System/Library/)' || true)"
        if [ -n "$BAD_LIBS" ]; then
          echo "Non-system library linkage in $bin_path: $BAD_LIBS" >&2
          EXTRA_ERRORS=1
        fi
      fi
    done
  fi

  if [ "$VERIFY_SIGNATURE" = "1" ]; then
    /usr/bin/codesign --verify --deep --strict "$TARGET" || EXTRA_ERRORS=1
  fi
fi

if [ "$JSON_OUT" = "1" ]; then
  printf '%s\n' "$REPORT_JSON"
else
  if [ "$PY_EXIT" -eq 0 ] && [ "$EXTRA_ERRORS" -eq 0 ]; then
    printf 'OK: %s validated (%s)\n' "$TARGET" "$MODE"
  else
    printf '%s\n' "$REPORT_JSON" >&2
  fi
fi

if [ "$PY_EXIT" -ne 0 ] || [ "$EXTRA_ERRORS" -ne 0 ]; then
  exit 1
fi
