#!/usr/bin/env bash
# CharlieBot server launcher — writes server logs under the profile home (logs/server), through scripts/log-writer.sh,
# so they persist on disk.
# Runs in the foreground, Ctrl-C to stop. When the boot unit (scripts/systemd/charliebot-boot.service) is enabled, it
# types this launcher into a tmux pane at boot. Where a crontab runs scripts/auto-return.sh, an unexpected stop is
# undone; a stop that ends in the exit line "server exited rc=0" is deliberate and stays. Ctrl-C leaves that line at any
# moment: before the server runs, and also when the server ends on the signal with another status.
# The current link in the release root selects the Rust release; without it the launcher refuses to start.
#
# Each server start has a timestamp-and-PID scope so earlier runs can keep their processes.
# A launch from the host release root (CHARLIEBOT_RELEASES_HOME) is the production server: it runs as charliebot-prod,
# the link that scripts/release.sh installs beside charliebot-server, and its scope takes the same name. A match on the
# default name charliebot-server (pgrep -f, pkill -f, a scope glob) then reaches trial and test servers and never the
# production one. A launch from any other release root, as the launcher and switch tests and the release lab make,
# keeps the default name.
# Before starting, the launcher checks the agents' slice against its unit file; a missing slice or a memory limit,
# CPUWeight or IOWeight that differs stops the start visibly. --preflight checks the slice and creates a trial scope
# without writing a server log. --preflight --installed-units DIR checks the CPUWeight against the installed unit file
# in DIR instead, for a switch that checks before it installs this tree's units.
set -uo pipefail

# Resolve repo root from the script location — no absolute paths (shared repo).
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
. "$SCRIPT_DIR/home-paths.sh"
UNIT_DIR="$SCRIPT_DIR/systemd"
# The directory --installed-units names. Empty compares CPUWeight with UNIT_DIR instead.
INSTALLED_UNIT_DIR=""

# Server and trial scopes use the same slice and swap limit so both starts test the server's resource settings.
run_in_scope() {
  local unit_name="$1"
  shift
  "$SCRIPT_DIR/systemd-user.sh" systemd-run --scope --unit="$unit_name" --slice=charliebot.slice \
    -p MemorySwapMax=0 -- "$@"
}

# One setting's value from a unit file: the last assignment wins in systemd, so the last
# assignment printed here is the effective one; a missing key reads as infinity, the value
# systemd reports for an unset limit.
_unit_setting() {
  local file="$1" key="$2" value=""
  while IFS='=' read -r name raw || [ -n "$name" ]; do
    if [ "$name" = "$key" ]; then
      value="$raw"
    fi
  done < "$file"
  printf '%s' "${value:-infinity}"
}

# Host memory in kB, as /proc/meminfo reports it.
_memtotal_kb() {
  awk '/^MemTotal:/ { print $2; found = 1; exit } END { exit !found }' /proc/meminfo
}

# A systemd percentage of host memory in bytes. systemd rounds down to a whole 4096-byte page:
# floor(MemTotal pages * percent / 100) * 4096, where a page is MemTotal kB / 4.
_percent_bytes() {
  local percent="$1" memtotal_kb="$2"
  printf '%s' "$(( (memtotal_kb / 4) * percent / 100 * 4096 ))"
}

# A systemd size (34G, 8M, 80%, 0, infinity) in bytes, the form `systemctl show` reports.
_systemd_bytes() {
  local value="$1" number unit
  case "$value" in
    infinity|max)
      printf 'infinity'
      return 0
      ;;
    *%)
      if ! number="$(_memtotal_kb)"; then
        echo "preflight: cannot read MemTotal from /proc/meminfo for '$value'" >&2
        return 1
      fi
      _percent_bytes "${value%\%}" "$number"
      return 0
      ;;
  esac
  number="${value%[KMGTPE]}"
  unit="${value:${#number}}"
  case "$unit" in
    "") ;;
    K) number=$((number * 1024)) ;;
    M) number=$((number * 1024 * 1024)) ;;
    G) number=$((number * 1024 * 1024 * 1024)) ;;
    T) number=$((number * 1024 * 1024 * 1024 * 1024)) ;;
    P) number=$((number * 1024 * 1024 * 1024 * 1024 * 1024)) ;;
    E) number=$((number * 1024 * 1024 * 1024 * 1024 * 1024 * 1024)) ;;
    *)
      echo "preflight: unsupported size unit in '$value'" >&2
      return 1
      ;;
  esac
  printf '%s' "$number"
}

# The CPUWeight the installed agents slice declares, read from the directory --installed-units named. A missing file or
# weight stops the check: the installed copy is what the live slice must carry.
_installed_cpu_weight() {
  local unit="$1" file="$INSTALLED_UNIT_DIR/$1" raw
  if [ ! -f "$file" ]; then
    echo "preflight: $unit has no installed unit file at $file" >&2
    return 1
  fi
  raw="$(_unit_setting "$file" CPUWeight)"
  if ! [[ "$raw" =~ ^[0-9]+$ ]]; then
    echo "preflight: installed unit file $file has no CPUWeight" >&2
    return 1
  fi
  printf '%s' "$raw"
}

# Assert the agents' slice is active and carries exactly its unit file's limits. Prints every
# difference and returns non-zero on any; a missing limit must stop the start, not be inferred.
preflight_slices() {
  local rc=0 unit file shown active key expected actual raw want
  for unit in charliebot-agents.slice; do
    file="$UNIT_DIR/$unit"
    if [ ! -f "$file" ]; then
      echo "preflight: $unit has no unit file at $file" >&2
      rc=1
      continue
    fi
    if ! shown="$(
      "$SCRIPT_DIR/systemd-user.sh" systemctl show "$unit" \
        -p ActiveState -p MemoryMax -p MemorySwapMax -p CPUWeight -p IOWeight
    )"; then
      echo "preflight: systemctl --user show $unit failed" >&2
      rc=1
      continue
    fi
    active="$(printf '%s\n' "$shown" | sed -n 's/^ActiveState=//p')"
    if [ "$active" != "active" ]; then
      echo "preflight: $unit is '${active:-unknown}', expected 'active' (run scripts/setup.sh)" >&2
      rc=1
    fi
    for key in MemoryMax MemorySwapMax; do
      raw="$(_unit_setting "$file" "$key")"
      if [ "$raw" = infinity ]; then
        echo "preflight: $unit unit file has no finite $key" >&2
        rc=1
        continue
      fi
      if [ "$key" = MemorySwapMax ] && [ "$raw" != 0 ]; then
        echo "preflight: $unit unit file has $key='$raw', expected 0" >&2
        rc=1
        continue
      fi
      if ! expected="$(_systemd_bytes "$raw")"; then
        rc=1
        continue
      fi
      actual="$(printf '%s\n' "$shown" | sed -n "s/^$key=//p")"
      if [ "$actual" != "$expected" ]; then
        echo "preflight: $unit $key is '${actual:-missing}', unit file says '$raw' ($expected bytes)" >&2
        rc=1
      fi
    done
    # The weights compare as the memory limits do, except the unit file must declare them: a missing
    # weight is what keeps its controller out of the slice's cgroup.controllers, so it must stop the
    # start, not be inferred. The shown value is the manager's configured value, which it reports even
    # while the controller cannot reach the slice (io below the user manager, for one). With --installed-units,
    # CPUWeight is compared with the installed file instead of this tree's: the switch checks before it installs
    # this tree's units.
    for key in CPUWeight IOWeight; do
      raw="$(_unit_setting "$file" "$key")"
      if ! [[ "$raw" =~ ^[0-9]+$ ]]; then
        echo "preflight: $unit unit file has no $key" >&2
        rc=1
        continue
      fi
      want="$raw"
      if [ "$key" = CPUWeight ] && [ -n "$INSTALLED_UNIT_DIR" ]; then
        if ! want="$(_installed_cpu_weight "$unit")"; then
          rc=1
          continue
        fi
      fi
      actual="$(printf '%s\n' "$shown" | sed -n "s/^$key=//p")"
      if [ "$actual" != "$want" ]; then
        echo "preflight: $unit $key is '${actual:-missing}', unit file says '$want';" \
          "bring the installed units to scripts/systemd with scripts/setup.sh" >&2
        rc=1
      fi
    done
  done
  return "$rc"
}

# Appends one exit line to the server log and the console.
write_exit_line() {
  local line
  line="$(date '+%Y-%m-%d %H:%M:%S.%3N') launcher: server exited rc=$1"
  echo "$line" >> "$LOG"
  echo "$line"
}

# A Ctrl-C before the server runs ends the launch here, with the exit line of a deliberate stop. The log gets its launch
# line first when the signal came before it: the switch's check refuses a server log without one.
on_interrupt() {
  INTERRUPTED=1
  [ "$SERVER_STARTED" = 0 ] || return 0
  mkdir -p "$LOG_DIR"
  [ -s "$LOG" ] \
    || echo "$(date '+%Y-%m-%d %H:%M:%S.%3N') launcher: implementation=rust release=${RELEASE_SHA:-}" >> "$LOG"
  write_exit_line 0
  exit 130
}

main() {
  TS="$(date +%Y%m%d_%H%M%S)"

  if [ "${1:-}" = "--preflight" ]; then
    if ! preflight_slices; then
      exit 1
    fi
    PREFLIGHT_SCOPE_NAME="charliebot-preflight-${TS}-$$"
    if ! run_in_scope "$PREFLIGHT_SCOPE_NAME" true; then
      echo "launcher: systemd scope preflight failed for $PREFLIGHT_SCOPE_NAME" >&2
      exit 1
    fi
    exit 0
  fi

  cd "$REPO_ROOT"

  # Tests drive the real launcher through these variables; the defaults stay the
  # live log directory and release root.
  LOG_DIR="${CHARLIEBOT_LOG_DIR:-$CHARLIEBOT_SERVER_LOG_HOME}"
  RELEASES_DIR="${CHARLIEBOT_RELEASES_DIR:-$CHARLIEBOT_RELEASES_HOME}"
  CURRENT="$RELEASES_DIR/current"
  LOG="$LOG_DIR/server_${TS}.log"
  INTERRUPTED=0
  SERVER_STARTED=0
  trap on_interrupt INT

  # -e or -L: a dangling current still counts as a release, so a broken release fails at --check-config.
  if [ ! -e "$CURRENT" ] && [ ! -L "$CURRENT" ]; then
    echo "launcher: no release at $CURRENT; select a verified release with scripts/switch-server.sh rust <sha>" >&2
    exit 1
  fi
  "$SCRIPT_DIR/server-log-retention.sh" "$LOG_DIR" || exit 1
  mkdir -p "$LOG_DIR"
  if [ "$RELEASES_DIR" -ef "$CHARLIEBOT_RELEASES_HOME" ]; then
    SERVER_NAME=charliebot-prod
  else
    SERVER_NAME=charliebot-server
  fi
  SERVER="$CURRENT/$SERVER_NAME"
  SERVER_SCOPE_NAME="${SERVER_NAME}-${TS}-$$"
  ln -sfn "$LOG" "$LOG_DIR/server-latest.log"   # stable pointer to the newest log
  RELEASE_SHA="$(basename "$(readlink -f "$CURRENT")")"
  echo "$(date '+%Y-%m-%d %H:%M:%S.%3N') launcher: implementation=rust release=${RELEASE_SHA}" | tee -a "$LOG"

  echo "CharlieBot server starting (repo: $REPO_ROOT)"
  echo "  log    -> $LOG"
  echo "  latest -> $LOG_DIR/server-latest.log"
  echo "  scope  -> $SERVER_SCOPE_NAME"

  if ! preflight_slices; then
    echo "launcher: the agents' slice does not match scripts/systemd/; not starting the server" >&2
    exit 1
  fi

  # The log writer keeps console output and appends each line to the log, and it survives a failed append (see
  # log-writer.sh). It ignores SIGINT, so it records the server's shutdown lines and ends on EOF when the server exits.
  # PIPESTATUS preserves the real exit code.
  # The release reads its configuration root from this variable. --check-config validates the home without taking its
  # writer lock or starting the server; a failure stops here with the binary's error and the rollback.
  export CHARLIEBOT_REPO_ROOT="$REPO_ROOT"
  "$SERVER" --check-config
  CHECK_RC=$?
  if [ "$CHECK_RC" -ne 0 ]; then
    echo "launcher: --check-config failed (rc=${CHECK_RC}); roll back with: scripts/switch-server.sh rust <previous-sha>"
    exit "$CHECK_RC"
  fi
  SERVER_STARTED=1
  run_in_scope "$SERVER_SCOPE_NAME" "$SERVER" 2>&1 | "$SCRIPT_DIR/log-writer.sh" "$LOG"
  SERVER_RC="${PIPESTATUS[0]}"
  write_exit_line "$SERVER_RC"
  # A server that a Ctrl-C reaches before its signal handler is in place ends on the signal.
  if [ "$INTERRUPTED" = 1 ] && [ "$SERVER_RC" -ne 0 ]; then
    write_exit_line 0
  fi
  exit "$SERVER_RC"
}

# Sourcing the script exposes preflight_slices to the tests without starting anything.
if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  usage() {
    echo "usage: start-server.sh [--preflight [--installed-units DIR]]" >&2
    exit 1
  }
  case "$#" in
    0) main ;;
    1)
      [ "$1" = "--preflight" ] || usage
      main "$1"
      ;;
    3)
      [ "$1" = "--preflight" ] && [ "$2" = "--installed-units" ] || usage
      [ -d "$3" ] || {
        echo "start-server.sh: --installed-units $3 is not a directory" >&2
        exit 1
      }
      INSTALLED_UNIT_DIR="$3"
      main "$1"
      ;;
    *) usage ;;
  esac
fi
