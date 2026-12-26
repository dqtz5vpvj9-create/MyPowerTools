#!/usr/bin/env bash
set -euo pipefail

# Uninstalls MyPowerTools.app and owned LaunchAgents while preserving user settings by default.
# Ownership checks prevent an isolated/staging uninstall from removing another install's agents.

APPLICATIONS_ROOT="${HOME:-}/Applications"
DATA_ROOT="${HOME:-}/Library/Application Support/MyPowerTools"
LAUNCH_AGENTS_ROOT="${HOME:-}/Library/LaunchAgents"
LOGS_ROOT="${HOME:-}/Library/Logs/MyPowerTools"
TMP_BASE="${TMPDIR:-/tmp}"
SOCKET_PATH="${TMP_BASE%/}/mypowertools.runner.hostcontrol.sock"
REMOVE_DATA="0"
REMOVE_BACKUPS="0"
FORCE="0"
DRY_RUN="0"

usage() {
  cat <<'EOF'
Usage: uninstall-macos.sh [options]
  --applications-root <dir>   Install parent dir (default: ~/Applications)
  --data-root <dir>           User data dir (default: ~/Library/Application Support/MyPowerTools)
  --launch-agents-root <dir>  LaunchAgents dir override (default: ~/Library/LaunchAgents)
  --logs-root <dir>           Logs dir override (default: ~/Library/Logs/MyPowerTools)
  --socket-path <path>        HostControl socket path override
  --remove-data               Delete user settings and logs (kept by default)
  --remove-backups            Delete MyPowerTools.backup.*.app sibling backups
  --force                     Allow removing non-MyPowerTools* custom leaf names or foreign agents
  --dry-run                   Print actions without deleting anything
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --applications-root) APPLICATIONS_ROOT="$2"; shift 2 ;;
    --data-root) DATA_ROOT="$2"; shift 2 ;;
    --launch-agents-root) LAUNCH_AGENTS_ROOT="$2"; shift 2 ;;
    --logs-root) LOGS_ROOT="$2"; shift 2 ;;
    --socket-path) SOCKET_PATH="$2"; shift 2 ;;
    --remove-data) REMOVE_DATA="1"; shift ;;
    --remove-backups) REMOVE_BACKUPS="1"; shift ;;
    --force) FORCE="1"; shift ;;
    --dry-run) DRY_RUN="1"; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

INSTALLED_APP="${APPLICATIONS_ROOT%/}/MyPowerTools.app"

assert_safe_target() {
  local target="$1"
  local leaf
  if [ "$target" = "/" ] || [ "$target" = "${HOME:-}" ]; then
    echo "Refusing to remove protected path: $target" >&2
    exit 1
  fi
  leaf="$(basename "$target")"
  case "$leaf" in
    MyPowerTools*) ;;
    *)
      if [ "$FORCE" != "1" ]; then
        echo "Refusing to remove '$target' (leaf does not start with MyPowerTools). Pass --force for custom paths." >&2
        exit 1
      fi
      ;;
  esac
}

remove_target() {
  local target="$1"
  local bypass_leaf="${2:-0}"
  [ -e "$target" ] || [ -L "$target" ] || return 0
  if [ "$bypass_leaf" != "1" ]; then
    assert_safe_target "$target"
  fi
  if [ "$DRY_RUN" = "1" ]; then
    printf 'DRY-RUN: would remove %s\n' "$target"
  else
    rm -rf "$target"
    printf 'Removed %s\n' "$target"
  fi
}

plist_belongs_to_app() {
  local plist="$1"
  [ -f "$plist" ] || return 1
  python3 - "$plist" "$INSTALLED_APP" <<'PY'
import plistlib, sys
plist_path, app = sys.argv[1], sys.argv[2].rstrip("/") + "/"
try:
    with open(plist_path, "rb") as fh:
        data = plistlib.load(fh)
except Exception:
    sys.exit(1)
args = data.get("ProgramArguments") or []
if isinstance(args, list) and args and isinstance(args[0], str) and args[0].startswith(app):
    sys.exit(0)
sys.exit(1)
PY
}

USER_ID="0"
if [ "$DRY_RUN" != "1" ]; then
  if [ "$(uname -s)" != "Darwin" ]; then
    echo "uninstall-macos.sh must run on macOS (use --dry-run to preview)." >&2
    exit 1
  fi
  USER_ID="$(/usr/bin/id -u)"
fi

handle_agent_plist() {
  local plist="$1"
  local label="$2"
  if [ -f "$plist" ] && [ "$FORCE" != "1" ] && ! plist_belongs_to_app "$plist"; then
    printf 'Skipping LaunchAgent %s (belongs to another installation).\n' "$label"
    return 0
  fi
  if [ "$DRY_RUN" = "1" ]; then
    printf 'DRY-RUN: would bootout gui/%s/%s\n' "$USER_ID" "$label"
  else
    /bin/launchctl bootout "gui/$USER_ID/$label" >/dev/null 2>&1 || true
  fi
  remove_target "$plist" "1"
}

for label in com.mypowertools.runner com.mypowertools.servicemanager; do
  handle_agent_plist "$LAUNCH_AGENTS_ROOT/$label.plist" "$label"
done

if [ -d "$LAUNCH_AGENTS_ROOT" ]; then
  while IFS= read -r plist; do
    [ -n "$plist" ] || continue
    label="$(basename "$plist" .plist)"
    handle_agent_plist "$plist" "$label"
  done < <(find "$LAUNCH_AGENTS_ROOT" -maxdepth 1 -type f -name 'com.mypowertools.autostart.*.plist' | sort)
fi

LSREGISTER="/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister"
if [ -d "$INSTALLED_APP" ] && [ -x "$LSREGISTER" ]; then
  for bundle in \
    "$INSTALLED_APP/Contents/MacOS/Helpers/MyPowerTools Runner.app" \
    "$INSTALLED_APP/Contents/MacOS/Helpers/MyPowerTools Web.app" \
    "$INSTALLED_APP/Contents/MacOS/Helpers/MyPowerTools Shell.app" \
    "$INSTALLED_APP/Contents/MacOS/Helpers/MyPowerTools ServiceManager.app" \
    "$INSTALLED_APP/Contents/MacOS/Helpers/MyPowerTools Remote Notifications.app" \
    "$INSTALLED_APP"; do
    [ -d "$bundle" ] || continue
    if [ "$DRY_RUN" = "1" ]; then
      printf 'DRY-RUN: would unregister %s\n' "$bundle"
    else
      "$LSREGISTER" -u "$bundle" >/dev/null 2>&1 || true
    fi
  done
fi

remove_target "$INSTALLED_APP"

if [ "$REMOVE_BACKUPS" = "1" ] && [ -d "$APPLICATIONS_ROOT" ]; then
  while IFS= read -r backup; do
    [ -n "$backup" ] || continue
    remove_target "$backup"
  done < <(find "$APPLICATIONS_ROOT" -maxdepth 1 -type d -name 'MyPowerTools.backup.*.app' | sort)
fi

remove_target "$SOCKET_PATH" "1"

if [ "$REMOVE_DATA" = "1" ]; then
  remove_target "$DATA_ROOT"
  remove_target "$LOGS_ROOT"
else
  printf 'Kept user data at %s (pass --remove-data to delete it).\n' "$DATA_ROOT"
fi
