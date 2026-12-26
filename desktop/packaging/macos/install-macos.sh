#!/usr/bin/env bash
set -euo pipefail

# Transactional user-space installer for MyPowerTools.app (macOS 13+ Rust edition).
#
# - User opt-in LaunchAgent lifecycle: fresh installs do NOT enable com.mypowertools.runner
#   unless --enable-launch-agent is passed. Upgrades preserve an existing opt-in agent
#   (and update it to mpt-core --data-root <DATA_ROOT>), or disable it with --disable-launch-agent.
# - Legacy com.mypowertools.servicemanager is backed up verbatim, booted out, and removed
#   when ServiceUnits/runner-hosted is present, and restored verbatim on rollback.
# - User data under --data-root stays strictly outside .app and is preserved across upgrades.
# - Failed swaps restore the timestamped backup bundle and saved plists; double failures
#   preserve staging and write ota-state/ROLLBACK-FAILED.txt.

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"

SOURCE_APP=""
APPLICATIONS_ROOT="${HOME:-}/Applications"
DATA_ROOT="${HOME:-}/Library/Application Support/MyPowerTools"
LAUNCH_AGENTS_ROOT="${HOME:-}/Library/LaunchAgents"
LOGS_ROOT="${HOME:-}/Library/Logs/MyPowerTools"
TMP_BASE="${TMPDIR:-/tmp}"
SOCKET_PATH="${TMP_BASE%/}/mypowertools.runner.hostcontrol.sock"
SKIP_LAUNCH_AGENTS="0"
ENABLE_LAUNCH_AGENT="0"
DISABLE_LAUNCH_AGENT="0"
HEADLESS_AGENT="0"
NO_LAUNCH_SERVICES="0"
NO_RELAUNCH="0"
VERIFY_SIGNATURE="1"
DRY_RUN="0"
HEALTH_TIMEOUT_SECS="90"

usage() {
  cat <<'EOF'
Usage: install-macos.sh --source-app <MyPowerTools.app> [options]
  --source-app <path>          Source MyPowerTools.app bundle (required)
  --applications-root <dir>    Destination dir (default: ~/Applications)
  --data-root <dir>            User data dir kept outside bundle (default: ~/Library/Application Support/MyPowerTools)
  --launch-agents-root <dir>   LaunchAgents dir override (default: ~/Library/LaunchAgents)
  --logs-root <dir>            Logs dir override (default: ~/Library/Logs/MyPowerTools)
  --socket-path <path>         HostControl socket override for health check
  --enable-launch-agent        Opt in to installing/loading com.mypowertools.runner LaunchAgent
  --disable-launch-agent       Explicitly opt out and remove com.mypowertools.runner LaunchAgent
  --headless-agent             Pass --headless to mpt-core when enabling LaunchAgent
  --skip-launch-agents         Do not inspect, modify, or bootstrap LaunchAgents
  --no-launch-services         Skip lsregister registration (isolated staging tests)
  --skip-signature-verify      Skip codesign --verify (unsigned local staging only)
  --no-relaunch                Do not open MyPowerTools.app after install
  --health-timeout <secs>      Seconds to wait for Runner HostControl socket (default: 90)
  --dry-run                    Print install plan without modifying system state
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    --source-app) SOURCE_APP="$2"; shift 2 ;;
    --applications-root) APPLICATIONS_ROOT="$2"; shift 2 ;;
    --data-root) DATA_ROOT="$2"; shift 2 ;;
    --launch-agents-root) LAUNCH_AGENTS_ROOT="$2"; shift 2 ;;
    --logs-root) LOGS_ROOT="$2"; shift 2 ;;
    --socket-path) SOCKET_PATH="$2"; shift 2 ;;
    --enable-launch-agent) ENABLE_LAUNCH_AGENT="1"; shift ;;
    --disable-launch-agent) DISABLE_LAUNCH_AGENT="1"; shift ;;
    --headless-agent) HEADLESS_AGENT="1"; shift ;;
    --skip-launch-agents) SKIP_LAUNCH_AGENTS="1"; shift ;;
    --no-launch-services) NO_LAUNCH_SERVICES="1"; shift ;;
    --skip-signature-verify) VERIFY_SIGNATURE="0"; shift ;;
    --no-relaunch) NO_RELAUNCH="1"; shift ;;
    --health-timeout) HEALTH_TIMEOUT_SECS="$2"; shift 2 ;;
    --dry-run) DRY_RUN="1"; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "Unknown option: $1" >&2; usage >&2; exit 2 ;;
  esac
done

if [ "$ENABLE_LAUNCH_AGENT" = "1" ] && [ "$DISABLE_LAUNCH_AGENT" = "1" ]; then
  echo "Pass either --enable-launch-agent or --disable-launch-agent, not both." >&2
  exit 2
fi

if [ -z "$SOURCE_APP" ] || [ ! -d "$SOURCE_APP" ]; then
  echo "Source app bundle does not exist: $SOURCE_APP" >&2
  exit 1
fi

TARGET_APP="${APPLICATIONS_ROOT%/}/MyPowerTools.app"
LOCK_FILE="${APPLICATIONS_ROOT%/}/.mypowertools-install.lock"
STATE_ROOT="${DATA_ROOT%/}/ota-state"
LSREGISTER="/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister"
RUNNER_LABEL="com.mypowertools.runner"
LEGACY_SM_LABEL="com.mypowertools.servicemanager"
AGENT_LABELS=("$LEGACY_SM_LABEL" "$RUNNER_LABEL")

# Safety: refuse DataRoot inside target bundle (case-insensitive boundary check).
python3 - "$TARGET_APP" "$DATA_ROOT" <<'PY'
import sys
app = sys.argv[1].replace("\\", "/").rstrip("/")
data = sys.argv[2].replace("\\", "/").rstrip("/")
if data.lower() == app.lower() or data.lower().startswith(app.lower() + "/"):
    raise SystemExit("DataRoot cannot be inside the application bundle.")
PY

AGENT_POLICY="opt-in-preserve-existing"
if [ "$SKIP_LAUNCH_AGENTS" = "1" ]; then
  AGENT_POLICY="skipped"
elif [ "$ENABLE_LAUNCH_AGENT" = "1" ]; then
  AGENT_POLICY="enable"
elif [ "$DISABLE_LAUNCH_AGENT" = "1" ]; then
  AGENT_POLICY="disable"
fi

if [ "$DRY_RUN" = "1" ]; then
  printf 'DRY-RUN install plan:\n'
  printf '  source:        %s\n' "$SOURCE_APP"
  printf '  target:        %s\n' "$TARGET_APP"
  printf '  data_root:     %s (preserved)\n' "$DATA_ROOT"
  printf '  launch_agents: %s (policy=%s, headless=%s)\n' "$LAUNCH_AGENTS_ROOT" "$AGENT_POLICY" "$HEADLESS_AGENT"
  printf '  logs_root:     %s\n' "$LOGS_ROOT"
  printf '  socket_path:   %s\n' "$SOCKET_PATH"
  printf '  verify_sig:    %s\n' "$VERIFY_SIGNATURE"
  printf '  relaunch:      %s\n' "$([ "$NO_RELAUNCH" = "1" ] && echo no || echo yes)"
  exit 0
fi

if [ "$(uname -s)" != "Darwin" ]; then
  echo "MyPowerTools macOS installation must run on macOS (use --dry-run to inspect the plan)." >&2
  exit 1
fi

USER_ID="$(/usr/bin/id -u)"
if [ "$USER_ID" = "0" ]; then
  echo "Run the macOS user installer as the signed-in user, without sudo." >&2
  exit 1
fi

# Reject symbolic links or plain files at protected destinations.
if [ -L "$TARGET_APP" ] || [ -L "$LOCK_FILE" ]; then
  echo "Refusing to replace a symbolic link: $TARGET_APP or $LOCK_FILE" >&2
  exit 1
fi
if [ -e "$TARGET_APP" ] && [ ! -d "$TARGET_APP" ]; then
  echo "Destination exists and is not a directory: $TARGET_APP" >&2
  exit 1
fi

mkdir -p "$APPLICATIONS_ROOT" "$DATA_ROOT" "$STATE_ROOT"

# Stage and validate before stopping existing processes.
RUN_ID="$$.$(date +%Y%m%d%H%M%S)"
STAGE_ROOT="${APPLICATIONS_ROOT%/}/.mypowertools-install.$RUN_ID"
STAGED_APP="$STAGE_ROOT/MyPowerTools.app"
BACKUP_APP="${APPLICATIONS_ROOT%/}/MyPowerTools.backup.$(date +%Y%m%d%H%M%S).$RUN_ID.app"
PLIST_BACKUP_DIR="$STATE_ROOT/plist-backup.$RUN_ID"
INSTALLED_RELEASE_PATH="$STATE_ROOT/installed-release.json"
INSTALLED_RELEASE_BACKUP=""
PRESERVE_STAGE="0"

cleanup() {
  if [ "$PRESERVE_STAGE" != "1" ]; then
    rm -rf "$STAGE_ROOT"
  fi
  rm -rf "$PLIST_BACKUP_DIR"
}
trap cleanup EXIT

mkdir -p "$STAGE_ROOT"
chmod 700 "$STAGE_ROOT"
touch "$LOCK_FILE"
chmod 600 "$LOCK_FILE"

/usr/bin/ditto "$SOURCE_APP" "$STAGED_APP"
VALIDATE_ARGS=(--app "$STAGED_APP")
if [ "$VERIFY_SIGNATURE" = "1" ]; then
  VALIDATE_ARGS+=(--verify-signature)
fi
"$SCRIPT_DIR/validate-bundle.sh" "${VALIDATE_ARGS[@]}"

STAGED_VERSION="$(python3 - "$STAGED_APP/Contents/Info.plist" <<'PY'
import plistlib, sys
with open(sys.argv[1], "rb") as fh:
    print(plistlib.load(fh).get("CFBundleShortVersionString", ""))
PY
)"
ACTUAL_LIPO="$(/usr/bin/lipo -archs "$STAGED_APP/Contents/MacOS/MyPowerTools" 2>/dev/null || echo "")"
case "$ACTUAL_LIPO" in
  arm64) FEED_PLATFORM="macos13-arm64" ;;
  x86_64) FEED_PLATFORM="macos13-x64" ;;
  *) FEED_PLATFORM="macos13-$(uname -m | sed 's/x86_64/x64/')" ;;
esac

HAD_INSTALL="0"
if [ -d "$TARGET_APP" ]; then
  HAD_INSTALL="1"
fi

LOADED_LABELS=()
RUNNER_EXISTED="0"
RUNNER_LOADED="0"
mkdir -p "$PLIST_BACKUP_DIR"

if [ -f "$INSTALLED_RELEASE_PATH" ]; then
  INSTALLED_RELEASE_BACKUP="$PLIST_BACKUP_DIR/installed-release.json"
  cp "$INSTALLED_RELEASE_PATH" "$INSTALLED_RELEASE_BACKUP"
fi

if [ "$SKIP_LAUNCH_AGENTS" != "1" ]; then
  mkdir -p "$LAUNCH_AGENTS_ROOT" "$LOGS_ROOT"
  for label in "${AGENT_LABELS[@]}"; do
    plist="$LAUNCH_AGENTS_ROOT/$label.plist"
    if [ -L "$plist" ]; then
      echo "Refusing to replace a symbolic-link LaunchAgent: $plist" >&2
      exit 1
    fi
    is_loaded="0"
    if /bin/launchctl print "gui/$USER_ID/$label" >/dev/null 2>&1; then
      is_loaded="1"
      LOADED_LABELS+=("$label")
    fi
    if [ "$is_loaded" = "1" ] && [ ! -f "$plist" ]; then
      echo "Cannot safely replace loaded LaunchAgent without plist: $label" >&2
      exit 1
    fi
    if [ -f "$plist" ]; then
      program="$(/usr/bin/plutil -extract ProgramArguments.0 raw -o - "$plist")"
      case "$program" in
        "${TARGET_APP%/}/"*) ;;
        *)
          echo "LaunchAgent $label belongs to another installation ($program). Use --skip-launch-agents for isolated installs." >&2
          exit 1
          ;;
      esac
      cp "$plist" "$PLIST_BACKUP_DIR/$label.plist"
      if [ "$label" = "$RUNNER_LABEL" ]; then
        RUNNER_EXISTED="1"
        RUNNER_LOADED="$is_loaded"
      fi
    fi
  done
fi

# Decide effective user opt-in LaunchAgent action.
RUNNER_ACTION="keep-disabled"
RUNNER_SHOULD_START="0"
if [ "$SKIP_LAUNCH_AGENTS" != "1" ]; then
  if [ "$DISABLE_LAUNCH_AGENT" = "1" ]; then
    RUNNER_ACTION="disable"
  elif [ "$ENABLE_LAUNCH_AGENT" = "1" ]; then
    RUNNER_ACTION="enable"
    RUNNER_SHOULD_START="1"
  elif [ "$HAD_INSTALL" = "1" ] && [ "$RUNNER_EXISTED" = "1" ]; then
    RUNNER_ACTION="preserve"
    if [ "$RUNNER_LOADED" = "1" ]; then
      RUNNER_SHOULD_START="1"
    fi
  fi
fi

list_bundle_pids() {
  local prefix="${TARGET_APP%/}/"
  /bin/ps -ww -u "$USER_ID" -o pid=,comm= | awk -v pfx="$prefix" -v self="$$" '
    {
      line = $0
      sub(/^[[:space:]]+/, "", line)
      sp = index(line, " ")
      if (sp == 0) next
      pid = substr(line, 1, sp - 1) + 0
      cmd = substr(line, sp + 1)
      sub(/^[[:space:]]+/, "", cmd)
      if (pid > 1 && pid != self && index(cmd, pfx) == 1) print pid
    }
  '
}

stop_bundle_processes() {
  local pids
  for signal in -TERM -KILL; do
    pids="$(list_bundle_pids)"
    [ -z "$pids" ] && return 0
    for pid in $pids; do
      /bin/kill "$signal" "$pid" >/dev/null 2>&1 || true
    done
    local waited=0
    while [ "$waited" -lt 50 ]; do
      sleep 0.1
      waited=$((waited + 1))
      pids="$(list_bundle_pids)"
      [ -z "$pids" ] && return 0
    done
  done
  return 1
}

register_bundles() {
  [ "$NO_LAUNCH_SERVICES" = "1" ] && return 0
  [ -x "$LSREGISTER" ] || return 0
  "$LSREGISTER" -f "$TARGET_APP" >/dev/null 2>&1 || true
  if [ -d "$TARGET_APP/Contents/MacOS/Helpers" ]; then
    while IFS= read -r helper; do
      [ -n "$helper" ] || continue
      "$LSREGISTER" -f "$helper" >/dev/null 2>&1 || true
    done < <(find "$TARGET_APP/Contents/MacOS/Helpers" -maxdepth 1 -type d -name '*.app' | sort)
  fi
}

wait_for_health() {
  local print_out
  print_out="$(/bin/launchctl print "gui/$USER_ID/$RUNNER_LABEL" 2>/dev/null || true)"
  if ! printf '%s\n' "$print_out" | python3 - "$TARGET_APP" <<'PY'
import sys
target_prefix = sys.argv[1].rstrip("/") + "/"
lines = [line.strip() for line in sys.stdin]
program = None
for line in lines:
    if line.startswith("program = "):
        val = line[len("program = "):].strip()
        if val:
            program = val
            break
if program is None:
    for idx, line in enumerate(lines):
        if line.startswith("arguments = {") and idx + 1 < len(lines):
            nxt = lines[idx + 1]
            if nxt and nxt != "}":
                program = nxt
                break
if not program or not program.startswith(target_prefix):
    sys.stderr.write(f"Runner LaunchAgent program is not inside {target_prefix}: {program!r}\n")
    sys.exit(1)
PY
  then
    return 1
  fi

  python3 - "$SOCKET_PATH" "$HEALTH_TIMEOUT_SECS" <<'PY'
import os, socket, sys, time
sock_path = sys.argv[1]
deadline = time.monotonic() + float(sys.argv[2])
last_err = "socket file has not appeared"
while time.monotonic() < deadline:
    if os.path.exists(sock_path):
        s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        s.settimeout(3.0)
        try:
            s.connect(sock_path)
            s.close()
            sys.exit(0)
        except OSError as exc:
            last_err = str(exc)
            s.close()
    time.sleep(0.5)
print(last_err, file=sys.stderr)
sys.exit(1)
PY
}

write_installed_release() {
  python3 - "$INSTALLED_RELEASE_PATH" "$STAGED_VERSION" "$TARGET_APP" "$DATA_ROOT" "$FEED_PLATFORM" <<'PY'
import datetime, json, os, sys
out_path, version, install_dir, data_root, platform = sys.argv[1:6]
prev_channel = "local"
if os.path.isfile(out_path):
    try:
        with open(out_path, "r", encoding="utf-8-sig") as fh:
            prev = json.load(fh)
        ch = prev.get("channel")
        if isinstance(ch, str) and ch.strip():
            prev_channel = ch.strip()
    except Exception:
        pass
doc = {
    "schemaVersion": 1,
    "product": "MyPowerTools",
    "version": version,
    "channel": prev_channel,
    "installedAt": datetime.datetime.now(datetime.timezone.utc).isoformat().replace("+00:00", "Z"),
    "installDir": install_dir,
    "dataRoot": data_root,
    "repository": "https://github.com/dqtz5vpvj9-create/MyPowerTools",
    "manifestPath": "installed-files.manifest.json",
    "manifestSha256": "",
    "packageKind": "full",
    "distributionMode": "full",
    "runtimeIdentifier": platform,
    "runtime": "rust",
    "minOsVersion": "13.0",
}
tmp = f"{out_path}.{os.getpid()}.tmp"
with open(tmp, "w", encoding="utf-8") as fh:
    json.dump(doc, fh, indent=2)
    fh.write("\n")
os.replace(tmp, out_path)
PY
}

OLD_MOVED="0"
NEW_MOVED="0"
ACTIVATION_STARTED="0"

rollback() {
  local reason="$1"
  local rb_err=""
  if [ "$ACTIVATION_STARTED" = "1" ] && [ "$SKIP_LAUNCH_AGENTS" != "1" ]; then
    for label in "${AGENT_LABELS[@]}"; do
      /bin/launchctl bootout "gui/$USER_ID/$label" >/dev/null 2>&1 || true
    done
    stop_bundle_processes || rb_err="failed to stop processes"
  fi
  if [ "$NEW_MOVED" = "1" ]; then
    mv "$TARGET_APP" "$STAGED_APP" || rb_err="failed to move new bundle back"
  fi
  if [ "$OLD_MOVED" = "1" ]; then
    mv "$BACKUP_APP" "$TARGET_APP" || rb_err="failed to restore backup bundle"
  fi
  if [ -n "$INSTALLED_RELEASE_BACKUP" ] && [ -f "$INSTALLED_RELEASE_BACKUP" ]; then
    cp "$INSTALLED_RELEASE_BACKUP" "$INSTALLED_RELEASE_PATH" || rb_err="failed to restore installed-release.json"
  elif [ "$HAD_INSTALL" = "0" ]; then
    rm -f "$INSTALLED_RELEASE_PATH"
  fi
  if [ "$SKIP_LAUNCH_AGENTS" != "1" ]; then
    for label in "${AGENT_LABELS[@]}"; do
      if [ -f "$PLIST_BACKUP_DIR/$label.plist" ]; then
        cp "$PLIST_BACKUP_DIR/$label.plist" "$LAUNCH_AGENTS_ROOT/$label.plist" || rb_err="failed to restore $label plist"
      else
        rm -f "$LAUNCH_AGENTS_ROOT/$label.plist"
      fi
    done
    [ -d "$TARGET_APP" ] && register_bundles
    for label in "${LOADED_LABELS[@]+"${LOADED_LABELS[@]}"}"; do
      if [ -n "$label" ] && [ -f "$LAUNCH_AGENTS_ROOT/$label.plist" ]; then
        /bin/launchctl bootstrap "gui/$USER_ID" "$LAUNCH_AGENTS_ROOT/$label.plist" || rb_err="failed to restart $label"
      fi
    done
  fi
  if [ -n "$rb_err" ]; then
    PRESERVE_STAGE="1"
    printf 'macOS install failed at %s.\nerror=%s\nrollback=%s\nrecovery: backup=%s; staged=%s; target=%s\n' \
      "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$reason" "$rb_err" "$BACKUP_APP" "$STAGED_APP" "$TARGET_APP" \
      > "$STATE_ROOT/ROLLBACK-FAILED.txt"
    echo "Install failed and rollback incomplete: $rb_err" >&2
  else
    echo "Install failed and previous bundle was restored: $reason" >&2
  fi
  exit 1
}

if [ "$SKIP_LAUNCH_AGENTS" != "1" ]; then
  for label in "${LOADED_LABELS[@]+"${LOADED_LABELS[@]}"}"; do
    [ -n "$label" ] || continue
    /bin/launchctl bootout "gui/$USER_ID/$label" >/dev/null 2>&1 || true
  done
fi
stop_bundle_processes || { echo "Could not stop existing MyPowerTools processes." >&2; exit 1; }

if [ -d "$TARGET_APP" ]; then
  mv "$TARGET_APP" "$BACKUP_APP"
  OLD_MOVED="1"
fi
mv "$STAGED_APP" "$TARGET_APP" || rollback "failed to move staged bundle into place"
NEW_MOVED="1"
ACTIVATION_STARTED="1"

register_bundles
MAC_ROOT="$TARGET_APP/Contents/MacOS"

if [ "$SKIP_LAUNCH_AGENTS" != "1" ]; then
  # Always retire legacy com.mypowertools.servicemanager once runner-hosted marker is present
  # (backed up verbatim above and restored verbatim on rollback).
  if [ -f "$MAC_ROOT/ServiceUnits/runner-hosted" ]; then
    rm -f "$LAUNCH_AGENTS_ROOT/$LEGACY_SM_LABEL.plist"
  fi

  case "$RUNNER_ACTION" in
    enable|preserve)
      AGENT_ARGS=(
        enable
        --app "$TARGET_APP"
        --data-root "$DATA_ROOT"
        --launch-agents-root "$LAUNCH_AGENTS_ROOT"
        --logs-root "$LOGS_ROOT"
        --no-load
      )
      if [ "$HEADLESS_AGENT" = "1" ]; then
        AGENT_ARGS+=(--headless)
      fi
      "$SCRIPT_DIR/manage-launch-agent.sh" "${AGENT_ARGS[@]}" || rollback "failed to write Runner LaunchAgent plist"
      if [ "$RUNNER_SHOULD_START" = "1" ]; then
        /bin/launchctl bootout "gui/$USER_ID/$RUNNER_LABEL" >/dev/null 2>&1 || true
        /bin/launchctl bootstrap "gui/$USER_ID" "$LAUNCH_AGENTS_ROOT/$RUNNER_LABEL.plist" || rollback "failed to activate Runner LaunchAgent"
        wait_for_health || rollback "Runner HostControl socket health check timed out"
      fi
      ;;
    disable)
      rm -f "$LAUNCH_AGENTS_ROOT/$RUNNER_LABEL.plist"
      ;;
    keep-disabled)
      ;;
  esac
fi

write_installed_release || rollback "failed to record installed-release.json"

if [ "$OLD_MOVED" = "1" ]; then
  rm -rf "$BACKUP_APP"
fi

if [ "$NO_RELAUNCH" != "1" ]; then
  /usr/bin/open "$TARGET_APP" >/dev/null 2>&1 || true
fi

printf '%s\n' "$TARGET_APP"
