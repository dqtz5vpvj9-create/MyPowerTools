#!/usr/bin/env bash
set -euo pipefail

# Portable, no-side-effect regression test for macOS bundle staging safety.
# Copies build-bundle.sh and build-installer-bundle.sh into a temporary fixture
# repository with stub validate-bundle.sh and no assets/signing/archive tools,
# so no real directories, packaging, signing, installs, or network calls occur.
# Compatible with Bash 3.2 on macOS and GNU Bash on Linux.

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
MACOS_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

TMPDIR_BASE="${TMPDIR:-/tmp}"
while [ "$TMPDIR_BASE" != "/" ] && [ "${TMPDIR_BASE%/}" != "$TMPDIR_BASE" ]; do
  TMPDIR_BASE="${TMPDIR_BASE%/}"
done

TMP_ROOT="$(mktemp -d "$TMPDIR_BASE/mpt-staging-safety.XXXXXX")"
cleanup() {
  local exit_code="$?"
  if [ -n "${TMP_ROOT:-}" ] && [ "$TMP_ROOT" != "/" ] && [ ! -L "$TMP_ROOT" ] && [ -d "$TMP_ROOT" ]; then
    case "$TMP_ROOT" in
      "$TMPDIR_BASE/mpt-staging-safety."*) rm -rf -- "$TMP_ROOT" || true ;;
    esac
  fi
  return "$exit_code"
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

fail() {
  printf 'FAIL: %s\n' "$1" >&2
  exit 1
}

assert_file_equals() {
  local path="$1"
  local expected="$2"
  local label="$3"
  [ -f "$path" ] && [ ! -L "$path" ] || fail "$label: missing regular file $path"
  local actual
  actual="$(cat "$path")"
  [ "$actual" = "$expected" ] || fail "$label: expected '$expected' in $path, got '$actual'"
}

assert_no_new_work_dirs() {
  local dir="$1"
  local prefix="$2"
  local allowed="${3:-}"
  local entry
  local found
  found="$(find "$dir" -maxdepth 1 -name "${prefix}*" -print)"
  if [ -z "$found" ]; then
    return 0
  fi
  while IFS= read -r entry; do
    [ -n "$entry" ] || continue
    if [ -n "$allowed" ] && [ "$entry" = "$allowed" ]; then
      continue
    fi
    fail "unexpected leftover temp dir: $entry"
  done <<EOF
$found
EOF
}

write_plist_fixture() {
  local dst="$1"
  local bundle_id="$2"
  local executable="$3"
  cat > "$dst" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key>
  <string>${bundle_id}</string>
  <key>CFBundleExecutable</key>
  <string>${executable}</string>
  <key>CFBundleShortVersionString</key>
  <string>0.0.0</string>
  <key>CFBundleVersion</key>
  <string>0.0.0</string>
  <key>LSMinimumSystemVersion</key>
  <string>13.0</string>
</dict>
</plist>
EOF
}

# Build isolated fixture repository (no assets/, no ota-history/, no sign-and-notarize.sh).
FIXTURE_REPO="$TMP_ROOT/repo"
FIXTURE_MACOS="$FIXTURE_REPO/desktop/packaging/macos"
FIXTURE_HELPERS="$FIXTURE_MACOS/Helpers"
FIXTURE_BINS="$TMP_ROOT/bins"
STATE_FILE="$TMP_ROOT/validate-state.txt"
VALIDATE_MODE_FILE="$TMP_ROOT/validate-mode.txt"

mkdir -p "$FIXTURE_HELPERS" "$FIXTURE_BINS"

cp "$MACOS_DIR/build-bundle.sh" "$FIXTURE_MACOS/build-bundle.sh"
cp "$MACOS_DIR/build-installer-bundle.sh" "$FIXTURE_MACOS/build-installer-bundle.sh"
chmod 755 "$FIXTURE_MACOS/build-bundle.sh" "$FIXTURE_MACOS/build-installer-bundle.sh"

printf 'APPL????' > "$FIXTURE_MACOS/PkgInfo"
write_plist_fixture "$FIXTURE_MACOS/Info.plist" "com.mypowertools.desktop" "MyPowerTools"
write_plist_fixture "$FIXTURE_MACOS/Installer.Info.plist" "com.mypowertools.installer" "mpt-installer-mac"
write_plist_fixture "$FIXTURE_HELPERS/Runner.Info.plist" "com.mypowertools.runner" "mpt-core"
write_plist_fixture "$FIXTURE_HELPERS/Web.Info.plist" "com.mypowertools.web" "mpt-web"

cat > "$FIXTURE_MACOS/validate-bundle.sh" <<EOF
#!/usr/bin/env bash
set -euo pipefail
target=""
while [ \$# -gt 0 ]; do
  case "\$1" in
    --app|--installer) target="\$2"; shift 2 ;;
    *) shift ;;
  esac
done
printf '%s\n' "\$target" > "$STATE_FILE"
[ -d "\$target" ] || exit 1
mode="ok"
if [ -f "$VALIDATE_MODE_FILE" ]; then
  mode="\$(cat "$VALIDATE_MODE_FILE")"
fi
if [ "\$mode" = "fail" ]; then
  echo "simulated validate failure" >&2
  exit 1
fi
exit 0
EOF
chmod 755 "$FIXTURE_MACOS/validate-bundle.sh"

for bin_name in MyPowerTools mpt-core mpt mpt-transfer-mcp mpt-web mpt-updater mpt-capture mpt-installer-mac; do
  printf 'stub-%s\n' "$bin_name" > "$FIXTURE_BINS/$bin_name"
  chmod 755 "$FIXTURE_BINS/$bin_name"
done

run_app_build() {
  local out_root="$1"
  bash "$FIXTURE_MACOS/build-bundle.sh" \
    --arch arm64 \
    --version 0.3.27 \
    --bin-dir "$FIXTURE_BINS" \
    --output-root "$out_root"
}

run_installer_build() {
  local out_root="$1"
  shift
  bash "$FIXTURE_MACOS/build-installer-bundle.sh" \
    --arch arm64 \
    --version 0.3.27 \
    --bin-dir "$FIXTURE_BINS" \
    --output-root "$out_root" \
    "$@"
}

expect_fails() {
  local label="$1"
  shift
  if "$@" >/dev/null 2>&1; then
    fail "$label: expected non-zero exit"
  fi
}

# --- App bundle checks ---

# 1. Pre-existing app bundle directory with sentinel survives.
APP_EXISTING="$TMP_ROOT/app-existing"
mkdir -p "$APP_EXISTING/MyPowerTools.app/Contents"
printf 'keep-app-dir' > "$APP_EXISTING/MyPowerTools.app/Contents/sentinel.txt"
expect_fails "app existing bundle dir" run_app_build "$APP_EXISTING"
assert_file_equals "$APP_EXISTING/MyPowerTools.app/Contents/sentinel.txt" "keep-app-dir" "app existing bundle dir"
assert_no_new_work_dirs "$APP_EXISTING" ".icon-work."

# 2. Pre-existing empty app bundle directory is refused.
APP_EMPTY_DIR="$TMP_ROOT/app-empty-dir"
mkdir -p "$APP_EMPTY_DIR/MyPowerTools.app"
expect_fails "app existing empty bundle dir" run_app_build "$APP_EMPTY_DIR"
[ -d "$APP_EMPTY_DIR/MyPowerTools.app" ] && [ ! -L "$APP_EMPTY_DIR/MyPowerTools.app" ] || fail "app existing empty bundle dir removed"
assert_no_new_work_dirs "$APP_EMPTY_DIR" ".icon-work."

# 3. Pre-existing file / Finder-alias collision at app bundle path survives.
APP_FILE="$TMP_ROOT/app-file-collision"
mkdir -p "$APP_FILE"
printf 'keep-app-file' > "$APP_FILE/MyPowerTools.app"
expect_fails "app file collision" run_app_build "$APP_FILE"
assert_file_equals "$APP_FILE/MyPowerTools.app" "keep-app-file" "app file collision"
assert_no_new_work_dirs "$APP_FILE" ".icon-work."

# 4. Pre-existing symlink at app bundle path is rejected and target survives.
APP_SYMLINK="$TMP_ROOT/app-symlink-collision"
APP_SYMLINK_TARGET="$TMP_ROOT/app-symlink-target"
mkdir -p "$APP_SYMLINK" "$APP_SYMLINK_TARGET"
printf 'keep-app-target' > "$APP_SYMLINK_TARGET/sentinel.txt"
ln -s "$APP_SYMLINK_TARGET" "$APP_SYMLINK/MyPowerTools.app"
expect_fails "app symlink collision" run_app_build "$APP_SYMLINK"
[ -L "$APP_SYMLINK/MyPowerTools.app" ] || fail "app symlink collision: symlink removed"
[ "$(readlink "$APP_SYMLINK/MyPowerTools.app")" = "$APP_SYMLINK_TARGET" ] || fail "app symlink collision: symlink retargeted"
assert_file_equals "$APP_SYMLINK_TARGET/sentinel.txt" "keep-app-target" "app symlink collision"
assert_no_new_work_dirs "$APP_SYMLINK" ".icon-work."

# 5. Dangling symlink at app bundle path is rejected and preserved.
APP_DANGLING="$TMP_ROOT/app-dangling-collision"
mkdir -p "$APP_DANGLING"
ln -s "$TMP_ROOT/does-not-exist-app" "$APP_DANGLING/MyPowerTools.app"
expect_fails "app dangling symlink collision" run_app_build "$APP_DANGLING"
[ -L "$APP_DANGLING/MyPowerTools.app" ] || fail "app dangling symlink collision: symlink removed"
[ ! -e "$TMP_ROOT/does-not-exist-app" ] || fail "app dangling symlink target created"
assert_no_new_work_dirs "$APP_DANGLING" ".icon-work."

# 6. Symlink output root (plain, trailing slash, trailing /.) is rejected.
APP_OUT_REAL="$TMP_ROOT/app-out-real"
APP_OUT_LINK="$TMP_ROOT/app-out-link"
mkdir -p "$APP_OUT_REAL"
printf 'keep-out-root' > "$APP_OUT_REAL/sentinel.txt"
ln -s "$APP_OUT_REAL" "$APP_OUT_LINK"
expect_fails "app symlink output root" run_app_build "$APP_OUT_LINK"
expect_fails "app symlink output root trailing slash" run_app_build "$APP_OUT_LINK/"
expect_fails "app symlink output root trailing dot" run_app_build "$APP_OUT_LINK/."
[ -L "$APP_OUT_LINK" ] || fail "app symlink output root removed"
assert_file_equals "$APP_OUT_REAL/sentinel.txt" "keep-out-root" "app symlink output root"
[ ! -e "$APP_OUT_REAL/MyPowerTools.app" ] || fail "app symlink output root modified"
assert_no_new_work_dirs "$APP_OUT_REAL" ".icon-work."

# 7. Dangling symlink and regular file output roots are rejected.
APP_OUT_DANGLING="$TMP_ROOT/app-out-dangling"
ln -s "$TMP_ROOT/does-not-exist-app-out" "$APP_OUT_DANGLING"
expect_fails "app dangling symlink output root" run_app_build "$APP_OUT_DANGLING"
[ -L "$APP_OUT_DANGLING" ] || fail "app dangling symlink output root removed"
[ ! -e "$TMP_ROOT/does-not-exist-app-out" ] || fail "app dangling output root target created"

APP_OUT_FILE="$TMP_ROOT/app-out-file"
printf 'keep-out-file' > "$APP_OUT_FILE"
expect_fails "app file output root" run_app_build "$APP_OUT_FILE"
assert_file_equals "$APP_OUT_FILE" "keep-out-file" "app file output root"

# 8. Fresh output root succeeds, stages in unique temp dir, and cleans up temp dir.
APP_FRESH="$TMP_ROOT/app fresh/nested"
printf 'ok' > "$VALIDATE_MODE_FILE"
: > "$STATE_FILE"
run_app_build "$APP_FRESH" >/dev/null
[ -f "$APP_FRESH/MyPowerTools.app/Contents/MacOS/MyPowerTools" ] || fail "app fresh build missing executable"
[ -f "$APP_FRESH/MyPowerTools.app/Contents/Info.plist" ] || fail "app fresh build missing Info.plist"
grep -q '<string>0.3.27</string>' "$APP_FRESH/MyPowerTools.app/Contents/Info.plist" || fail "app fresh build version not stamped"
[ -d "$APP_FRESH/MyPowerTools.app/Contents/MacOS/Helpers/MyPowerTools Runner.app" ] || fail "app fresh build missing Runner helper"
STAGED_APP="$(cat "$STATE_FILE")"
case "$STAGED_APP" in
  "$APP_FRESH"/.icon-work.*/MyPowerTools.app) ;;
  *) fail "app fresh build did not stage inside unique temp dir: $STAGED_APP" ;;
esac
[ "$STAGED_APP" != "$APP_FRESH/MyPowerTools.app" ] || fail "app fresh build validated final path instead of staged dir"
[ ! -e "$(dirname "$STAGED_APP")" ] || fail "app fresh build temp dir leaked"
assert_no_new_work_dirs "$APP_FRESH" ".icon-work."

# 9. Existing output root with unrelated sentinels and pre-existing .icon-work.* survives on success and failure.
APP_KEEP="$TMP_ROOT/app-keep"
mkdir -p "$APP_KEEP/.icon-work.preexisting"
printf 'keep-sibling' > "$APP_KEEP/keep.txt"
printf 'keep-work' > "$APP_KEEP/.icon-work.preexisting/sentinel.txt"
printf 'fail' > "$VALIDATE_MODE_FILE"
: > "$STATE_FILE"
expect_fails "app validation failure cleanup" run_app_build "$APP_KEEP"
assert_file_equals "$APP_KEEP/keep.txt" "keep-sibling" "app validation failure cleanup"
assert_file_equals "$APP_KEEP/.icon-work.preexisting/sentinel.txt" "keep-work" "app validation failure cleanup"
[ ! -e "$APP_KEEP/MyPowerTools.app" ] || fail "app validation failure left partial bundle"
assert_no_new_work_dirs "$APP_KEEP" ".icon-work." "$APP_KEEP/.icon-work.preexisting"

# Fresh output root removed cleanly when validation fails.
APP_FRESH_FAIL="$TMP_ROOT/app-fresh-fail"
expect_fails "app fresh failure cleanup" run_app_build "$APP_FRESH_FAIL"
[ ! -e "$APP_FRESH_FAIL" ] || fail "app fresh failure left output root behind"

printf 'ok' > "$VALIDATE_MODE_FILE"
run_app_build "$APP_KEEP" >/dev/null
assert_file_equals "$APP_KEEP/keep.txt" "keep-sibling" "app keep after success"
assert_file_equals "$APP_KEEP/.icon-work.preexisting/sentinel.txt" "keep-work" "app pre-existing work after success"
[ -f "$APP_KEEP/MyPowerTools.app/Contents/MacOS/MyPowerTools" ] || fail "app keep build missing executable"
assert_no_new_work_dirs "$APP_KEEP" ".icon-work." "$APP_KEEP/.icon-work.preexisting"

# --- Installer bundle checks ---

# 10. Pre-existing installer bundle directory with sentinel survives.
INST_EXISTING="$TMP_ROOT/inst-existing"
mkdir -p "$INST_EXISTING/MyPowerTools Installer.app/Contents"
printf 'keep-inst-dir' > "$INST_EXISTING/MyPowerTools Installer.app/Contents/sentinel.txt"
expect_fails "installer existing bundle dir" run_installer_build "$INST_EXISTING"
assert_file_equals "$INST_EXISTING/MyPowerTools Installer.app/Contents/sentinel.txt" "keep-inst-dir" "installer existing bundle dir"
assert_no_new_work_dirs "$INST_EXISTING" ".installer-icon-work."

# 11. Pre-existing file / Finder-alias collision at installer bundle path survives.
INST_FILE="$TMP_ROOT/inst-file-collision"
mkdir -p "$INST_FILE"
printf 'keep-inst-file' > "$INST_FILE/MyPowerTools Installer.app"
expect_fails "installer file collision" run_installer_build "$INST_FILE"
assert_file_equals "$INST_FILE/MyPowerTools Installer.app" "keep-inst-file" "installer file collision"
assert_no_new_work_dirs "$INST_FILE" ".installer-icon-work."

# 12. Pre-existing symlink and dangling symlink at installer bundle path are rejected.
INST_SYMLINK="$TMP_ROOT/inst-symlink-collision"
INST_SYMLINK_TARGET="$TMP_ROOT/inst-symlink-target"
mkdir -p "$INST_SYMLINK" "$INST_SYMLINK_TARGET"
printf 'keep-inst-target' > "$INST_SYMLINK_TARGET/sentinel.txt"
ln -s "$INST_SYMLINK_TARGET" "$INST_SYMLINK/MyPowerTools Installer.app"
expect_fails "installer symlink collision" run_installer_build "$INST_SYMLINK"
[ -L "$INST_SYMLINK/MyPowerTools Installer.app" ] || fail "installer symlink removed"
assert_file_equals "$INST_SYMLINK_TARGET/sentinel.txt" "keep-inst-target" "installer symlink collision"
assert_no_new_work_dirs "$INST_SYMLINK" ".installer-icon-work."

INST_DANGLING="$TMP_ROOT/inst-dangling-collision"
mkdir -p "$INST_DANGLING"
ln -s "$TMP_ROOT/does-not-exist-inst" "$INST_DANGLING/MyPowerTools Installer.app"
expect_fails "installer dangling symlink collision" run_installer_build "$INST_DANGLING"
[ -L "$INST_DANGLING/MyPowerTools Installer.app" ] || fail "installer dangling symlink removed"
assert_no_new_work_dirs "$INST_DANGLING" ".installer-icon-work."

# 13. Symlink and file output roots are rejected for installer script.
INST_OUT_REAL="$TMP_ROOT/inst-out-real"
INST_OUT_LINK="$TMP_ROOT/inst-out-link"
mkdir -p "$INST_OUT_REAL"
printf 'keep-inst-out' > "$INST_OUT_REAL/sentinel.txt"
ln -s "$INST_OUT_REAL" "$INST_OUT_LINK"
expect_fails "installer symlink output root" run_installer_build "$INST_OUT_LINK"
expect_fails "installer symlink output root trailing slash" run_installer_build "$INST_OUT_LINK/"
expect_fails "installer symlink output root trailing dot" run_installer_build "$INST_OUT_LINK/."
[ -L "$INST_OUT_LINK" ] || fail "installer symlink output root removed"
assert_file_equals "$INST_OUT_REAL/sentinel.txt" "keep-inst-out" "installer symlink output root"
[ ! -e "$INST_OUT_REAL/MyPowerTools Installer.app" ] || fail "installer symlink output root modified"
assert_no_new_work_dirs "$INST_OUT_REAL" ".installer-icon-work."

INST_OUT_FILE="$TMP_ROOT/inst-out-file"
printf 'keep-inst-out-file' > "$INST_OUT_FILE"
expect_fails "installer file output root" run_installer_build "$INST_OUT_FILE"
assert_file_equals "$INST_OUT_FILE" "keep-inst-out-file" "installer file output root"

# 14. Archive zip / sha256 collisions (file and symlink) are refused without erasing.
INST_ARCH_ZIP="$TMP_ROOT/inst-arch-zip"
mkdir -p "$INST_ARCH_ZIP"
printf 'keep-zip' > "$INST_ARCH_ZIP/MyPowerTools-Installer-macos13-arm64.zip"
expect_fails "installer existing zip" run_installer_build "$INST_ARCH_ZIP" --archive
assert_file_equals "$INST_ARCH_ZIP/MyPowerTools-Installer-macos13-arm64.zip" "keep-zip" "installer existing zip"
[ ! -e "$INST_ARCH_ZIP/MyPowerTools Installer.app" ] || fail "installer existing zip created bundle"
assert_no_new_work_dirs "$INST_ARCH_ZIP" ".installer-icon-work."

INST_ARCH_SHA="$TMP_ROOT/inst-arch-sha"
mkdir -p "$INST_ARCH_SHA"
ln -s "$TMP_ROOT/does-not-exist-sha" "$INST_ARCH_SHA/MyPowerTools-Installer-macos13-arm64.zip.sha256"
expect_fails "installer symlink sha256" run_installer_build "$INST_ARCH_SHA" --archive
[ -L "$INST_ARCH_SHA/MyPowerTools-Installer-macos13-arm64.zip.sha256" ] || fail "installer symlink sha256 removed"
[ ! -e "$INST_ARCH_SHA/MyPowerTools Installer.app" ] || fail "installer symlink sha256 created bundle"
assert_no_new_work_dirs "$INST_ARCH_SHA" ".installer-icon-work."

# 15. Fresh installer output root succeeds with spaces, stages in unique temp dir, and cleans up.
INST_FRESH="$TMP_ROOT/fresh installer out/nested"
: > "$STATE_FILE"
run_installer_build "$INST_FRESH" >/dev/null
[ -f "$INST_FRESH/MyPowerTools Installer.app/Contents/MacOS/mpt-installer-mac" ] || fail "installer fresh build missing executable"
grep -q '<string>0.3.27</string>' "$INST_FRESH/MyPowerTools Installer.app/Contents/Info.plist" || fail "installer fresh build version not stamped"
STAGED_INST="$(cat "$STATE_FILE")"
case "$STAGED_INST" in
  "$INST_FRESH"/.installer-icon-work.*/MyPowerTools\ Installer.app) ;;
  *) fail "installer fresh build did not stage inside unique temp dir: $STAGED_INST" ;;
esac
[ ! -e "$(dirname "$STAGED_INST")" ] || fail "installer fresh build temp dir leaked"
assert_no_new_work_dirs "$INST_FRESH" ".installer-icon-work."

# 16. Installer validation failure preserves unrelated sentinels and pre-existing temp dir.
INST_KEEP="$TMP_ROOT/inst-keep"
mkdir -p "$INST_KEEP/.installer-icon-work.preexisting"
printf 'keep-inst-sibling' > "$INST_KEEP/keep.txt"
printf 'keep-inst-work' > "$INST_KEEP/.installer-icon-work.preexisting/sentinel.txt"
printf 'fail' > "$VALIDATE_MODE_FILE"
expect_fails "installer validation failure cleanup" run_installer_build "$INST_KEEP"
assert_file_equals "$INST_KEEP/keep.txt" "keep-inst-sibling" "installer validation failure cleanup"
assert_file_equals "$INST_KEEP/.installer-icon-work.preexisting/sentinel.txt" "keep-inst-work" "installer validation failure cleanup"
[ ! -e "$INST_KEEP/MyPowerTools Installer.app" ] || fail "installer validation failure left partial bundle"
assert_no_new_work_dirs "$INST_KEEP" ".installer-icon-work." "$INST_KEEP/.installer-icon-work.preexisting"

printf 'test macos_staging_preserves_existing_output ... ok\n'
