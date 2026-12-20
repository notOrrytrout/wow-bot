#!/bin/zsh
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
DATA="$ROOT/wow-bot-data"
LOGS="$DATA/logs"
TMP_ROOT="$ROOT/tmp"
TMP_LOGS="$TMP_ROOT/logs"
SERVICE_DIR="$TMP_ROOT/service"
PLIST="$SERVICE_DIR/com.wowbot.supervisor.plist"
BOOTSTRAP_PLIST="$SERVICE_DIR/com.wowbot.supervisor.$(id -u).plist"
LABEL="com.wowbot.supervisor"
DOMAIN="gui/$(id -u)"
CONFIG="$(cd "$ROOT/.." && pwd)/config.toml"
SERVICE_BIN_DIR="$TMP_ROOT/bin-$(id -u)"
SERVICE_SUPERVISOR="$SERVICE_BIN_DIR/wow-bot-supervisor"
SERVICE_WORKER="$SERVICE_BIN_DIR/wow-bot-worker"
CONSOLE_LOG="$TMP_LOGS/supervisor-console.log"

mkdir -p "$LOGS" "$TMP_LOGS" "$SERVICE_DIR"
chmod 700 "$TMP_ROOT" "$TMP_LOGS" "$SERVICE_DIR"
export TMPDIR="$TMP_ROOT"

write_plist() {
  /usr/bin/python3 - "$PLIST" "$ROOT" "$SERVICE_SUPERVISOR" "$SERVICE_WORKER" "$DATA" "$CONSOLE_LOG" "$LABEL" "$CONFIG" <<'PY'
import os
import plistlib
import sys

path, root, supervisor, worker, data, console_log, label, config = sys.argv[1:]
job = {
    "Label": label,
    "ProgramArguments": [supervisor, "--worker-bin", worker, "--config", config],
    "WorkingDirectory": root,
    "EnvironmentVariables": {
        "RUST_LOG": "info",
        "WOW_BOT_HOME": data,
        "TMPDIR": os.path.dirname(os.path.dirname(console_log)),
        "PATH": "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin",
    },
    "KeepAlive": True,
    "RunAtLoad": True,
    "ThrottleInterval": 10,
    "ProcessType": "Background",
    "StandardOutPath": console_log,
    "StandardErrorPath": console_log,
}
with open(path, "wb") as output:
    plistlib.dump(job, output)
PY
}

loaded() {
  launchctl print "$DOMAIN/$LABEL" >/dev/null 2>&1
}

install_binaries() {
  local artifacts
  artifacts="$(mktemp "$SERVICE_DIR/cargo-artifacts.XXXXXX")"
  if ! (cd "$ROOT" && cargo build --locked --message-format=json-render-diagnostics -p wow-bot-supervisor -p wow-bot-worker) >"$artifacts"; then
    rm -f "$artifacts"
    return 1
  fi
  mkdir -p "$SERVICE_BIN_DIR"
  if /usr/bin/python3 - "$artifacts" "$SERVICE_BIN_DIR" <<'PY'
import json
import os
from pathlib import Path
import shutil
import sys
import tempfile

artifact_file, install_dir = map(Path, sys.argv[1:])
expected = {"wow-bot-supervisor", "wow-bot-worker"}
binaries = {}
with artifact_file.open() as stream:
    for line in stream:
        try:
            artifact = json.loads(line)
        except json.JSONDecodeError:
            continue
        target = artifact.get("target", {})
        name = target.get("name")
        executable = artifact.get("executable")
        if (artifact.get("reason") == "compiler-artifact" and name in expected
                and "bin" in target.get("kind", []) and executable):
            binaries[name] = Path(executable)

if set(binaries) != expected or not all(path.is_file() for path in binaries.values()):
    sys.exit("Cargo did not report both wow-bot executables")

with tempfile.TemporaryDirectory(prefix=".install-", dir=install_dir) as staging:
    stage = Path(staging)
    for name, binary in binaries.items():
        shutil.copy2(binary, stage / name)
    for name in sorted(expected):
        os.replace(stage / name, install_dir / name)
PY
  then
    rm -f "$artifacts"
  else
    rm -f "$artifacts"
    return 1
  fi
}

start_service() {
  if loaded; then
    if running; then
      print "wow-bot service is already running."
      status_service
      return
    fi
    print "Removing the loaded wow-bot service that is not running."
    launchctl bootout "$DOMAIN/$LABEL"
  fi
  install_binaries
  write_plist
  cp "$PLIST" "$BOOTSTRAP_PLIST"
  launchctl bootstrap "$DOMAIN" "$BOOTSTRAP_PLIST"
  if ! wait_for_startup; then
    # KeepAlive would otherwise retry indefinitely after reporting failure.
    if loaded && ! launchctl bootout "$DOMAIN/$LABEL"; then
      print -u2 "Failed to unload the unsuccessful wow-bot launch."
    fi
    return 1
  fi
  print "Started wow-bot as a background service."
  status_service
}

stop_service() {
  if loaded; then
    launchctl bootout "$DOMAIN/$LABEL"
    print "Stopped wow-bot service."
  else
    print "wow-bot service is not loaded."
  fi
}

status_service() {
  if ! loaded; then
    print "wow-bot service is stopped."
    return 1
  fi
  local details pid worker_count
  details="$(launchctl print "$DOMAIN/$LABEL")"
  print "$details" | sed -n '1,18p'
  pid="$(print "$details" | awk '/^[[:space:]]*pid = / {print $3; exit}')"
  if [[ -z "$pid" ]]; then
    print -u2 "wow-bot service is loaded but not running."
    print "$details" | awk '/state =|last exit code =|last terminating signal =/ && ++n <= 4' >&2
    print -u2 "console log: $CONSOLE_LOG"
    [[ ! -f "$CONSOLE_LOG" ]] || tail -n 30 "$CONSOLE_LOG" >&2
    return 1
  fi
  worker_count="$( (pgrep -P "$pid" -f 'wow-bot-worker' || true) | wc -l | tr -d ' ')"
  print "worker processes: $worker_count"
  print "runtime log: $LOGS/wow-bot.log"
  print "console log: $CONSOLE_LOG"
}

running_pid() {
  launchctl print "$DOMAIN/$LABEL" 2>/dev/null | awk '
    /^[[:space:]]*pid = [0-9]+[[:space:]]*$/ && !pid { pid=$3 }
    END { if (pid) print pid; else exit 1 }
  '
}

running() {
  running_pid >/dev/null
}

wait_for_startup() {
  local attempt first second
  for attempt in {1..20}; do
    if first="$(running_pid)"; then
      sleep 2
      if second="$(running_pid)" && [[ "$first" == "$second" ]]; then
        return 0
      fi
    fi
    sleep 0.5
  done
  print -u2 "wow-bot supervisor did not stay running; launchd status and console output follow."
  status_service || true
  return 1
}

case "${1:-status}" in
  start) start_service ;;
  stop) stop_service ;;
  restart) stop_service; sleep 2; start_service ;;
  status) status_service ;;
  *) print -u2 "usage: $0 {start|stop|restart|status}"; exit 2 ;;
esac
