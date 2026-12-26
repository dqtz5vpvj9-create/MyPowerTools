#!/usr/bin/env bash
set -euo pipefail

# User opt-in LaunchAgent lifecycle manager for MyPowerTools (macOS 13+ Rust edition).
#
# Manages ONLY com.mypowertools.runner pointing at:
#   <app>/Contents/MacOS/mpt-core --data-root <data_root> [--headless]
#
# Note: mpt-core hosts both HostControl and ServiceManager gRPC servers in one process
# and accepts only --data-root, --endpoint, --service-endpoint, and --headless (--no-tray).
# Legacy --modules / --deploy-root flags and com.mypowertools.servicemanager agents are
# never generated. Supports --dry-run and --no-load for isolated staging verification.

ACTION="${1:-}"
if [ -n "$ACTION" ]; then
  shift
fi

APP_BUNDLE="${HOME:-}/Applications/MyPowerTools.app"
DATA_ROOT="${HOME:-}/Library/Application Support/MyPowerTools"
LAUNCH_AGENTS_ROOT="${HOME:-}/Library/LaunchAgents"
LOGS_ROOT="${HOME:-}/Library/Logs/MyPowerTools"
HEADLESS="0"
FORCE="0"
NO_LOAD="0"
JSON_OUT="0"
DRY_RUN="0"

RUNNER_LABEL="com.mypowertools.runner"

usage() {
  cat <<'EOF'
Usage: manage-launch-agent.sh <status|enable|disable|restart> [options]
  --app <path>                 MyPowerTools.app path (default: ~/Applications/MyPowerTools.app)
  --data-root <dir>            User data dir kept outside bundle (default: ~/Library/Application Support/MyPowerTools)
  --launch-agents-root <dir>   LaunchAgents dir override (default: ~/Library/LaunchAgents)
  --logs-root <dir>            Logs dir override (default: ~/Library/Logs/MyPowerTools)
  --headless                   Pass --headless (--no-tray) to mpt-core
  --force                      Allow disabling a plist pointing outside --app
  --no-load                    Manage plist file only; do not invoke launchctl
  --json                       Print JSON status payload
  --dry-run                    Print actions and plist XML without modifying disk or launchd
EOF
}

case "$ACTION" in
  status|enable|disable|restart) ;;
  -h|--help|"") usage; exit $([ -n "$ACTION" ] && echo 0 || echo 2) ;;
  *) echo "Unknown action: $ACTION" >&2; usage >&2; exit 2 ;;
esac

while [ $# -gt 0 ]; do
  case "$1" in
    --app) APP_BUNDLE="$2"; shift 2 ;;
    --data-root) DATA_ROOT="$2"; shift 2 ;;
    --launch-agents-root) LAUNCH_AGENTS_ROOT="$2"; shift 2 ;;
    --logs-root) LOGS_ROOT="$2"; shift 2 ;;
    --headless) HEADLESS="1"; shift ;;
    --force) FORCE="1"; shift ;;
    --no-load) NO_LOAD="1"; shift ;;
    --json) JSON_OUT="1"; shift ;;
    --dry-run) DRY_RUN="1"; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

APP_TRIM="${APP_BUNDLE%/}"
DATA_TRIM="${DATA_ROOT%/}"
AGENTS_TRIM="${LAUNCH_AGENTS_ROOT%/}"
LOGS_TRIM="${LOGS_ROOT%/}"
PLIST_PATH="$AGENTS_TRIM/$RUNNER_LABEL.plist"
CORE_EXE="$APP_TRIM/Contents/MacOS/mpt-core"

# Safety: reject DataRoot inside the app bundle (case-insensitive boundary check).
python3 - "$APP_TRIM" "$DATA_TRIM" <<'PY'
import sys
app = sys.argv[1].replace("\\", "/").rstrip("/")
data = sys.argv[2].replace("\\", "/").rstrip("/")
if data.lower() == app.lower() or data.lower().startswith(app.lower() + "/"):
    raise SystemExit("DataRoot cannot be inside the application bundle.")
PY

if [ "$DRY_RUN" != "1" ] && [ "$NO_LOAD" != "1" ]; then
  if [ "$(uname -s)" != "Darwin" ]; then
    echo "Live LaunchAgent operations require macOS (use --dry-run or --no-load for staging)." >&2
    exit 1
  fi
  USER_ID="$(/usr/bin/id -u)"
  if [ "$USER_ID" = "0" ]; then
    echo "Manage user LaunchAgents as the signed-in user, without sudo." >&2
    exit 1
  fi
else
  USER_ID="0"
  if [ "$(uname -s)" = "Darwin" ]; then
    USER_ID="$(/usr/bin/id -u)"
  fi
fi

if [ -L "$PLIST_PATH" ]; then
  echo "Refusing to operate on a symbolic-link LaunchAgent plist: $PLIST_PATH" >&2
  exit 1
fi
if [ -L "$APP_TRIM" ]; then
  echo "Refusing to operate on a symbolic-link app bundle: $APP_TRIM" >&2
  exit 1
fi

read_plist_program() {
  local path="$1"
  [ -f "$path" ] || return 0
  python3 - "$path" <<'PY'
import plistlib, sys
with open(sys.argv[1], "rb") as fh:
    data = plistlib.load(fh)
args = data.get("ProgramArguments") or []
if isinstance(args, list) and args and isinstance(args[0], str):
    print(args[0])
PY
}

is_inside_app() {
  local candidate="$1"
  local prefix="${APP_TRIM}/"
  case "$candidate" in
    "$prefix"*) return 0 ;;
    *) return 1 ;;
  esac
}

is_loaded() {
  [ "$NO_LOAD" = "1" ] && return 1
  [ "$(uname -s)" = "Darwin" ] || return 1
  /bin/launchctl print "gui/$USER_ID/$RUNNER_LABEL" >/dev/null 2>&1
}

render_plist() {
  python3 - "$RUNNER_LABEL" "$CORE_EXE" "$DATA_TRIM" "$APP_TRIM/Contents/MacOS" "$LOGS_TRIM" "$HEADLESS" <<'PY'
import plistlib, sys
from xml.sax.saxutils import escape

label, exe, data_root, workdir, logs_root, headless = sys.argv[1:7]
args = [exe, "--data-root", data_root]
if headless == "1":
    args.append("--headless")
args_xml = "".join(f"<string>{escape(a)}</string>" for a in args)
logs_trim = logs_root.rstrip("/")
plist = "\n".join([
    '<?xml version="1.0" encoding="UTF-8"?>',
    '<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">',
    '<plist version="1.0">',
    '<dict>',
    f'  <key>Label</key><string>{escape(label)}</string>',
    f'  <key>ProgramArguments</key><array>{args_xml}</array>',
    f'  <key>WorkingDirectory</key><string>{escape(workdir)}</string>',
    '  <key>RunAtLoad</key><true/>',
    '  <key>KeepAlive</key><true/>',
    '  <key>ProcessType</key><string>Background</string>',
    f'  <key>StandardOutPath</key><string>{escape(logs_trim + "/" + label + ".log")}</string>',
    f'  <key>StandardErrorPath</key><string>{escape(logs_trim + "/" + label + ".error.log")}</string>',
    '</dict>',
    '</plist>',
])
# Validate structure strictly with stdlib plistlib before returning.
parsed = plistlib.loads(plist.encode("utf-8"))
if parsed.get("ProgramArguments") != args:
    raise SystemExit("Generated LaunchAgent plist failed round-trip check.")
print(plist)
PY
}

emit_status() {
  local exists="false"
  local loaded="false"
  local owned="false"
  local program=""
  if [ -f "$PLIST_PATH" ]; then
    exists="true"
    program="$(read_plist_program "$PLIST_PATH")"
    if [ -n "$program" ] && is_inside_app "$program"; then
      owned="true"
    fi
  fi
  if is_loaded; then
    loaded="true"
  fi
  if [ "$JSON_OUT" = "1" ]; then
    python3 - "$RUNNER_LABEL" "$PLIST_PATH" "$exists" "$loaded" "$owned" "$program" "$APP_TRIM" <<'PY'
import json, sys
label, plist_path, exists, loaded, owned, program, app_path = sys.argv[1:8]
print(json.dumps({
    "label": label,
    "plistPath": plist_path,
    "enabled": exists == "true",
    "loaded": loaded == "true",
    "belongsToApp": owned == "true",
    "program": program or None,
    "appBundle": app_path,
}, indent=2))
PY
  else
    printf 'label=%s enabled=%s loaded=%s belongsToApp=%s plist=%s program=%s\n' \
      "$RUNNER_LABEL" "$exists" "$loaded" "$owned" "$PLIST_PATH" "${program:-<none>}"
  fi
}

case "$ACTION" in
  status)
    emit_status
    ;;
  enable)
    if [ ! -f "$CORE_EXE" ]; then
      echo "Missing mpt-core executable: $CORE_EXE" >&2
      exit 1
    fi
    if [ -f "$PLIST_PATH" ]; then
      EXISTING_PROG="$(read_plist_program "$PLIST_PATH")"
      if [ -n "$EXISTING_PROG" ] && ! is_inside_app "$EXISTING_PROG"; then
        echo "LaunchAgent $RUNNER_LABEL belongs to another installation ($EXISTING_PROG)." >&2
        exit 1
      fi
    fi
    PLIST_XML="$(render_plist)"
    if [ "$DRY_RUN" = "1" ]; then
      printf 'DRY-RUN: would write %s\n' "$PLIST_PATH"
      printf 'DRY-RUN: would ensure logs dir %s\n' "$LOGS_TRIM"
      if [ "$NO_LOAD" != "1" ]; then
        printf 'DRY-RUN: would bootout gui/%s/%s and bootstrap %s\n' "$USER_ID" "$RUNNER_LABEL" "$PLIST_PATH"
      fi
      printf '%s\n' "$PLIST_XML"
      exit 0
    fi
    mkdir -p "$AGENTS_TRIM" "$LOGS_TRIM"
    TMP_PLIST="$PLIST_PATH.$$.$(date +%Y%m%d%H%M%S).tmp"
    trap '[ -n "${TMP_PLIST:-}" ] && rm -f "$TMP_PLIST"' EXIT
    printf '%s\n' "$PLIST_XML" > "$TMP_PLIST"
    chmod 644 "$TMP_PLIST"
    if [ "$(uname -s)" = "Darwin" ]; then
      /usr/bin/plutil -lint "$TMP_PLIST" >/dev/null
    fi
    mv "$TMP_PLIST" "$PLIST_PATH"
    TMP_PLIST=""
    if [ "$NO_LOAD" != "1" ]; then
      /bin/launchctl bootout "gui/$USER_ID/$RUNNER_LABEL" >/dev/null 2>&1 || true
      /bin/launchctl bootstrap "gui/$USER_ID" "$PLIST_PATH"
    fi
    emit_status
    ;;
  disable)
    if [ -f "$PLIST_PATH" ] && [ "$FORCE" != "1" ]; then
      EXISTING_PROG="$(read_plist_program "$PLIST_PATH")"
      if [ -n "$EXISTING_PROG" ] && ! is_inside_app "$EXISTING_PROG"; then
        echo "Refusing to remove LaunchAgent belonging to another installation ($EXISTING_PROG). Pass --force to override." >&2
        exit 1
      fi
    fi
    if [ "$DRY_RUN" = "1" ]; then
      if [ "$NO_LOAD" != "1" ]; then
        printf 'DRY-RUN: would bootout gui/%s/%s\n' "$USER_ID" "$RUNNER_LABEL"
      fi
      printf 'DRY-RUN: would remove %s (keeping %s intact)\n' "$PLIST_PATH" "$DATA_TRIM"
      exit 0
    fi
    if [ "$NO_LOAD" != "1" ]; then
      /bin/launchctl bootout "gui/$USER_ID/$RUNNER_LABEL" >/dev/null 2>&1 || true
    fi
    if [ -f "$PLIST_PATH" ]; then
      rm -f "$PLIST_PATH"
    fi
    emit_status
    ;;
  restart)
    if [ ! -f "$PLIST_PATH" ]; then
      echo "LaunchAgent $RUNNER_LABEL is not enabled (opt in with 'enable' first)." >&2
      exit 1
    fi
    EXISTING_PROG="$(read_plist_program "$PLIST_PATH")"
    if [ -n "$EXISTING_PROG" ] && ! is_inside_app "$EXISTING_PROG"; then
      echo "LaunchAgent $RUNNER_LABEL belongs to another installation ($EXISTING_PROG)." >&2
      exit 1
    fi
    if [ "$DRY_RUN" = "1" ]; then
      printf 'DRY-RUN: would restart gui/%s/%s from %s\n' "$USER_ID" "$RUNNER_LABEL" "$PLIST_PATH"
      exit 0
    fi
    if [ "$NO_LOAD" != "1" ]; then
      /bin/launchctl bootout "gui/$USER_ID/$RUNNER_LABEL" >/dev/null 2>&1 || true
      /bin/launchctl bootstrap "gui/$USER_ID" "$PLIST_PATH"
    fi
    emit_status
    ;;
esac
