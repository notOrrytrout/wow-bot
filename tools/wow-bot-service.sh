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
CONFIG_ARGS=()
SERVICE_BIN_DIR="$TMP_ROOT/bin-$(id -u)"
SERVICE_SUPERVISOR="$SERVICE_BIN_DIR/wow-bot-supervisor"
SERVICE_WORKER="$SERVICE_BIN_DIR/wow-bot-worker"
CONSOLE_LOG="$TMP_LOGS/supervisor-console.log"
READY_MARKER="$DATA/state/supervisor-ready"
STAGED_BINARIES=""

mkdir -p "$LOGS" "$TMP_LOGS" "$SERVICE_DIR"
chmod 700 "$TMP_ROOT" "$TMP_LOGS" "$SERVICE_DIR"
export TMPDIR="$TMP_ROOT"

service_files() {
  (cd "$ROOT" && cargo run --quiet --locked -p wowctl -- service-files "$@")
}

prepare_service() {
  stage_binaries || return 1
  # Validate the exact configuration and roster used by launchd, and finish
  # generating the job before unloading an existing service.
  local staged_plist="$STAGED_BINARIES/supervisor.plist"
  if ! service_files plist --plist-path "$staged_plist" --root "$ROOT" \
    --supervisor "$SERVICE_SUPERVISOR" --worker "$SERVICE_WORKER" \
    --data "$DATA" --console-log "$CONSOLE_LOG" --label "$LABEL" "${CONFIG_ARGS[@]}" \
    || ! /usr/bin/plutil -lint -- "$staged_plist"; then
    cleanup_staged_binaries
    return 1
  fi
}

loaded() {
  launchctl print "$DOMAIN/$LABEL" >/dev/null 2>&1
}

cleanup_staged_binaries() {
  if [[ -n "$STAGED_BINARIES" ]]; then
    rm -rf -- "$STAGED_BINARIES"
    STAGED_BINARIES=""
  fi
}
trap cleanup_staged_binaries EXIT

stage_binaries() {
  mkdir -p "$SERVICE_BIN_DIR" || return 1
  # Stage on the destination filesystem. Never change the running pair while
  # Cargo builds or while its two reported executable files are validated.
  STAGED_BINARIES="$(mktemp -d "$SERVICE_BIN_DIR/.install-XXXXXX")" || return 1
  local artifacts="$STAGED_BINARIES/cargo-artifacts.jsonl"
  if ! (cd "$ROOT" && cargo build --locked --message-format=json-render-diagnostics -p wow-bot-supervisor -p wow-bot-worker) >"$artifacts"; then
    cleanup_staged_binaries
    return 1
  fi
  if ! service_files stage --artifacts "$artifacts" --staging "$STAGED_BINARIES"; then
    cleanup_staged_binaries
    return 1
  fi
}

install_staged_binaries() {
  mv -f -- "$STAGED_BINARIES/wow-bot-supervisor" "$SERVICE_SUPERVISOR"
  mv -f -- "$STAGED_BINARIES/wow-bot-worker" "$SERVICE_WORKER"
  cleanup_staged_binaries
}

start_service() {
  if loaded && running; then
    report_startup_state
    print "wow-bot service is already running."
    status_service
    return
  fi
  if [[ -z "$STAGED_BINARIES" ]]; then
    prepare_service || return 1
  fi
  if loaded; then
    print "Removing the loaded wow-bot service that is not running."
    launchctl bootout "$DOMAIN/$LABEL"
  fi
  mv -f -- "$STAGED_BINARIES/supervisor.plist" "$PLIST"
  cp "$PLIST" "$BOOTSTRAP_PLIST"
  install_staged_binaries
  rm -f -- "$READY_MARKER"
  launchctl bootstrap "$DOMAIN" "$BOOTSTRAP_PLIST"
  # Bootstrap acceptance and worker readiness are separate evidence. Do not
  # stop a running service simply because readiness has not been observed yet.
  print "Submitted wow-bot service launch."
  report_startup_state
  status_service || true
}

stop_service() {
  if loaded; then
    launchctl bootout "$DOMAIN/$LABEL"
    print "Stopped wow-bot service."
  else
    print "wow-bot service is not loaded."
  fi
}

restart_service() {
  # Stage both binaries and validate the launch job before interrupting the
  # working service. Reuse this exact job in start_service.
  prepare_service || return 1
  stop_service
  if loaded; then
    print -u2 "Service is still loaded; restart deferred until launchctl confirms unload."
    return 1
  fi
  start_service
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

report_startup_state() {
  local pid ready_pid
  if pid="$(running_pid)" && [[ -f "$READY_MARKER" ]] \
      && IFS= read -r ready_pid < "$READY_MARKER" && [[ "$ready_pid" == "$pid" ]]; then
    print "Supervisor readiness observed."
  else
    print "Supervisor readiness is pending. Check status for current evidence."
  fi
}

usage() {
  print -u2 "usage: $0 {start|restart} [--config path] | {stop|status}"
  exit 2
}

ACTION="${1:-status}"
if (( $# > 0 )); then shift; fi
if (( $# > 0 )); then
  [[ "$ACTION" == start || "$ACTION" == restart ]] || usage
  (( $# == 2 )) && [[ "$1" == --config && -n "$2" ]] || usage
  # Resolve an explicit relative path from the caller's working directory;
  # launchd will use a different working directory when loading the job.
  config_path="$2"
  [[ "$config_path" == /* ]] || config_path="$(pwd -P)/$config_path"
  CONFIG_ARGS=(--service-config "$config_path")
fi

case "$ACTION" in
  start) start_service ;;
  stop) stop_service ;;
  restart) restart_service ;;
  status) status_service ;;
  *) usage ;;
esac
