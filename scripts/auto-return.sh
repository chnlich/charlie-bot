#!/usr/bin/env bash
# Brings the CharlieBot server back after an unexpected stop and tells the operator how long it was down. A user's own
# crontab runs it once a minute, from the runtime clone; one run handles one stop from its detection to its message.
#
# Turn it on with this crontab line, with <clone> replaced by the runtime clone. The line does nothing while the clone
# does not hold this script. Comment the line out to turn everything off.
#   * * * * * if [ -x <clone>/scripts/auto-return.sh ]; then <clone>/scripts/auto-return.sh; fi
#
# Stopping the server by hand stays possible: Ctrl-C in the server's pane keeps it stopped, at any moment of the
# launcher. The script kills nothing and signals nothing.
#
# The server is down when the home's port has no listener with a visible process, no server holds the home's writer lock
# and no launcher of this home runs. A down server stays down when the newest server log ends in the launcher's rc=0
# exit line or carries this script's "gave up" line, when the host release lock is held by anything but a live
# release.sh, or while the user manager or charliebot-boot.service is starting. Both log marks end with the next start,
# which writes a new log. A `current` release whose commit differs from the clone's HEAD (a switch that ended half way)
# is reported once and not started.
#
# A start goes through charliebot-boot.service, so the tmux server stays under the user manager. An inactive user manager
# is started with `loginctl enable-linger` first. One stop gets at most MAX_STARTS starts, and so does one hour, counted
# from the "auto-return: start" marks in the server logs.
#
# Lines of its actions go to auto-return.log in the server log directory. A run that finds nothing to do writes none.
# Each CHARLIEBOT_AUTO_RETURN_*_S variable replaces one wait below; the tests shorten them.
set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
. "$SCRIPT_DIR/release/lock.sh"

HOME_DIR="$CHARLIEBOT_PROFILE_HOME"
export CHARLIEBOT_HOME="$HOME_DIR"
RELEASES_DIR="${CHARLIEBOT_RELEASES_DIR:-$CHARLIEBOT_RELEASES_HOME}"
LOG_DIR="${CHARLIEBOT_LOG_DIR:-$CHARLIEBOT_SERVER_LOG_HOME}"
CURRENT="$RELEASES_DIR/current"
BIN="$CURRENT/charliebot"
ACTION_LOG="$LOG_DIR/auto-return.log"
BOOT_UNIT=charliebot-boot.service
USER_UNIT="user@$(id -u).service"
MAX_STARTS=3
MANAGER_WAIT_S="${CHARLIEBOT_AUTO_RETURN_MANAGER_WAIT_S:-60}"
LAUNCH_WAIT_S="${CHARLIEBOT_AUTO_RETURN_LAUNCH_WAIT_S:-30}"
READY_WAIT_S="${CHARLIEBOT_AUTO_RETURN_READY_WAIT_S:-900}"
RECOVERY_WAIT_S="${CHARLIEBOT_AUTO_RETURN_RECOVERY_WAIT_S:-180}"
OUTCOME_WAIT_S="${CHARLIEBOT_AUTO_RETURN_OUTCOME_WAIT_S:-30}"
POST_RETRY_S="${CHARLIEBOT_AUTO_RETURN_POST_RETRY_S:-10}"
# cron sets neither variable: the user bus and the default tmux socket are found from them.
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
unset TMUX
SELF_LOCK_FD=""

now() { date '+%Y-%m-%d %H:%M:%S.%3N'; }
say() { echo "$(now) auto-return: $*" >> "$ACTION_LOG"; }
helper() { "$BIN" switch-helper "$@"; }
user_systemctl() { "$SCRIPT_DIR/systemd-user.sh" systemctl "$@"; }

# unlocked COMMAND...: runs a command that may leave processes behind, without the descriptors of this run's two locks,
# so that no such process keeps a lock after this script ends.
unlocked() {
  (
    [ -z "$SELF_LOCK_FD" ] || exec {SELF_LOCK_FD}<&-
    [ -z "${RELEASE_LOCK_FD:-}" ] || exec {RELEASE_LOCK_FD}>&-
    exec "$@"
  )
}

# The newest server log, by the launch second in its name; empty when there is none.
newest_log() {
  local log newest=""
  for log in "$LOG_DIR"/server_[0-9]*.log; do
    [ -e "$log" ] && newest="$log"
  done
  printf '%s' "$newest"
}

listening() { ss -Hltnp "sport = :$PORT" | grep -q 'pid='; }

# A server holds an exclusive flock on the home's writer lock while it lives. /proc/locks shows the holder, so this
# read takes no lock that a starting server could be refused by.
server_alive() {
  local file="$HOME_DIR/state/home_writer.lock" major minor inode id
  [ -e "$file" ] || return 1
  read -r major minor inode < <(stat -L -c '%Hd %Ld %i' "$file") || return 1
  printf -v id '%02x:%02x:%s' "$major" "$minor" "$inode"
  awk -v id="$id" '$2 == "FLOCK" && $6 == id { found = 1 } END { exit !found }' /proc/locks
}

# A start-server.sh run of this home, in any pane or outside tmux. A --preflight run starts no server.
launcher_running() {
  local pid entry home user_home
  local -a argv
  for pid in $(pgrep -u "$(id -u)" -f 'start-server\.sh'); do
    mapfile -d '' -t argv < "/proc/$pid/cmdline" 2> /dev/null || continue
    [[ "${argv[0]:-}" =~ (^|/)bash$ && "${argv[1]:-}" =~ (^|/)start-server\.sh$ ]] || continue
    [ "${argv[2]:-}" != --preflight ] || continue
    home="" user_home=""
    while IFS= read -r -d '' entry; do
      case "$entry" in
        CHARLIEBOT_HOME=*) home="${entry#*=}" ;;
        HOME=*) user_home="${entry#*=}" ;;
      esac
    done 2> /dev/null < "/proc/$pid/environ"
    [ "${home:-$user_home/.charliebot}" -ef "$HOME_DIR" ] && return 0
  done
  return 1
}

down() { ! listening && ! server_alive && ! launcher_running; }

# The launcher's exit line with rc=0 is the last exit line of a deliberate stop.
stopped_on_purpose() {
  local line
  line="$(grep -a '^[0-9-]* [0-9:.]* launcher: server exited rc=' "$1" | tail -n 1)"
  [[ "$line" =~ rc=0$ ]]
}

gave_up() { grep -aq '^[0-9-]* [0-9:.]* auto-return: gave up' "$1"; }

manager_state() { systemctl show "$USER_UNIT" -p ActiveState --value 2> /dev/null; }

manager_starting() {
  case "$(manager_state)" in
    activating | reloading | deactivating) return 0 ;;
    active)
      case "$(user_systemctl is-system-running 2> /dev/null)" in
        initializing | starting) return 0 ;;
      esac
      [ "$(user_systemctl show "$BOOT_UNIT" -p ActiveState --value 2> /dev/null)" = activating ]
      ;;
    *) return 1 ;;
  esac
}

# The reasons to leave a down server alone that hold before and after the lock is taken.
stay_out() {
  local log
  log="$(newest_log)"
  [ -z "$log" ] || stopped_on_purpose "$log" || gave_up "$log" || manager_starting
}

release_holds_lock() {
  local line pid
  [ -r "$RELEASE_LOCK_RECORD" ] || return 1
  IFS= read -r line < "$RELEASE_LOCK_RECORD" || return 1
  [[ "$line" =~ ^script=release\.sh\ .*\ pid=([0-9]+)\  ]] || return 1
  pid="${BASH_REMATCH[1]}"
  [ -d "/proc/$pid" ]
}

# Takes the host release lock, so no switch begins during the start. A live release.sh holds it while the old server
# serves and changes nothing that a start reads, so the start goes on without it. Fails for any other holder.
take_release_lock() {
  [ "$RELEASE_LOCK_MINE" = 1 ] && return 0
  release_lock_take auto-return.sh "$SHA" 2> /dev/null || release_holds_lock
}

recent_starts() {
  local since
  since="$(date -d '1 hour ago' '+%Y-%m-%d %H:%M:%S.%3N')"
  cat "$LOG_DIR"/server_[0-9]*.log 2> /dev/null \
    | awk -v since="$since" '/^[0-9-]+ [0-9:.]+ auto-return: start / && $1 " " $2 >= since { n++ } END { print n + 0 }'
}

# The time the server of LOG stopped: its exit line's, else the last write of a log whose launcher wrote none.
stop_time() {
  local line
  line="$(grep -a '^[0-9-]* [0-9:.]* launcher: server exited rc=' "$1" | tail -n 1)"
  if [ -n "$line" ]; then
    date -d "${line%% launcher:*}" +%s
  else
    stat -c %Y "$1"
  fi
}

clock() { date -d "@$1" '+%Y-%m-%d %H:%M:%S %Z'; }

# Slack reads &, < and > as markup, so text from a log or a command is escaped before it joins a message.
slack_text() { printf '%s' "$1" | sed 's/&/\&amp;/g; s/</\&lt;/g; s/>/\&gt;/g'; }

json_string() {
  local text
  text="$(printf '%s' "$1" | tr '\t\n' '  ' | tr -d '\000-\037')"
  text="${text//\\/\\\\}"
  printf '"%s"' "${text//\"/\\\"}"
}

# post TEXT: one direct message from the bot to the operator, with a mention. A home without Slack only logs.
post() {
  local operator attempt error
  operator="$(helper home-helper operator "$HOME_DIR")" || operator=""
  if [ -z "$operator" ]; then
    say "no Slack operator; message not sent: $1"
    return 0
  fi
  for attempt in 1 2 3; do
    if error="$("$BIN" slack request --token bot POST https://slack.com/api/chat.postMessage \
      --json "{\"channel\":\"$operator\",\"text\":$(json_string "<@$operator> $1")}" 2>&1 > /dev/null)"; then
      say "sent the message"
      return 0
    fi
    [ "$attempt" = 3 ] || sleep "$POST_RETRY_S"
  done
  say "the Slack message failed 3 times: ${error//$'\n'/ }; message: $1"
}

# give_up LOG TEXT: marks LOG, so later runs stay out until a new start writes a new log, and reports once.
give_up() {
  echo "$(now) auto-return: gave up" >> "$1"
  say "gave up: $2"
  post "CharlieBot server stopped at $(clock "$STOPPED"). $2 It stays down until someone starts it."
}

# The runs that were live before the start: `session<TAB>run` lines.
live_runs_before() {
  local scan
  scan="$(helper home-helper scan "$HOME_DIR" "$REPO_ROOT" "rust $SHA" "$SHA")" || {
    say "cannot scan the live runs"
    return 0
  }
  awk -F'\t' '$1 == "live" { print $2 "\t" $3 }' <<< "$scan"
}

# The output of the start under way: what the newest server log holds beyond mark_log. A launch within the same second
# as the one before appends to that log.
mark_log() {
  MARKED_LOG="$(newest_log)"
  MARKED_LINES="$(wc -l < "$MARKED_LOG")"
}

new_output() {
  local log
  log="$(newest_log)"
  if [ "$log" = "$MARKED_LOG" ]; then
    tail -n "+$((MARKED_LINES + 1))" "$log"
  else
    cat "$log"
  fi
}

launched() { helper launch-has <(new_output) "$@"; }

# run_outcome SESSION RUN: the run's recorded outcome, waited for up to OUTCOME_WAIT_S; empty when none comes.
run_outcome() {
  local end=$((SECONDS + OUTCOME_WAIT_S)) outcome
  while :; do
    outcome="$(helper home-helper outcome "$HOME_DIR" "$1" "$2")" || return 1
    if [ -n "$outcome" ] || [ "$SECONDS" -ge "$end" ]; then
      printf '%s' "$outcome"
      return 0
    fi
    sleep 1
  done
}

# runs_not_continued BEFORE: the session of each run that the started server did not carry on: a run live before the
# start, or one the server drained because its process had ended, that was neither re-attached nor relaunched and did
# not end in success. These are the readback rules of the switch.
runs_not_continued() {
  local end=$((SECONDS + RECOVERY_WAIT_S)) session run
  until launched task_tree_recovery_done || [ "$SECONDS" -ge "$end" ]; do
    sleep 1
  done
  {
    printf '%s\n' "$1"
    new_output | sed -n 's/.* task_recovery_drained .*session_id=\([^ ]*\) run_id=\([^ ]*\).*/\1\t\2/p'
  } | awk 'NF && !seen[$0]++' | while IFS=$'\t' read -r session run; do
    launched task_recovery_resume "run_id=$run" && continue
    launched worker_spawned "thread=$run" && continue
    [ "$(run_outcome "$session" "$run")" = success ] || printf '%s\n' "$session"
  done
}

report_return() {
  local before=$1 answered=$2 sessions count url links="" session
  sessions="$(runs_not_continued "$before")"
  count="$(grep -c . <<< "$sessions")"
  url="$("$BIN" config get server.public_url 2> /dev/null)" || url=""
  for session in $(awk '!seen[$0]++' <<< "$sessions" | head -n 3); do
    if [ -n "$url" ]; then
      links+=" <${url%/}/?session=$session|${session:0:8}>"
    else
      links+=" $session"
    fi
  done
  post "CharlieBot server stopped at $(clock "$STOPPED") and answered again at $(clock "$answered"): down \
$((answered - STOPPED)) s. Runs that did not continue: $count${links:+ (${links# })}."
}

ready() { listening && launched server_ready; }

# wait_ready: fails once no launcher and no server of the start is left, or when nothing appears in time.
wait_ready() {
  local start=$SECONDS seen=0
  until ready; do
    if launcher_running || server_alive; then
      seen=1
    elif [ "$seen" = 1 ] || [ "$((SECONDS - start))" -ge "$LAUNCH_WAIT_S" ]; then
      return 1
    fi
    [ "$((SECONDS - start))" -lt "$READY_WAIT_S" ] || return 1
    sleep 0.2
  done
}

# start_server: one start. On failure START_ERROR holds one line that says why.
start_server() {
  local end error
  START_ERROR=""
  if [ "$(manager_state)" != active ]; then
    say "the user manager is not active; enabling lingering"
    unlocked loginctl enable-linger "$(id -un)" || {
      START_ERROR="loginctl enable-linger failed"
      return 1
    }
    end=$((SECONDS + MANAGER_WAIT_S))
    until [ "$(manager_state)" = active ]; do
      [ "$SECONDS" -lt "$end" ] || {
        START_ERROR="the user manager did not return (a login session was open at the kill)"
        return 1
      }
      sleep 0.2
    done
    # The manager's own start runs the enabled boot unit, which returns once it has typed the launcher into a pane, so
    # an active unit is a start under way although no launcher may run yet.
    end=$((SECONDS + MANAGER_WAIT_S))
    while manager_starting && [ "$SECONDS" -lt "$end" ]; do sleep 0.2; done
    if [ "$(user_systemctl show "$BOOT_UNIT" -p ActiveState --value 2> /dev/null)" = active ] \
      || launcher_running || server_alive || listening; then
      wait_ready && return 0
      START_ERROR="$(last_error)"
      return 1
    fi
  fi
  say "restarting $BOOT_UNIT"
  if ! error="$(unlocked "$SCRIPT_DIR/systemd-user.sh" systemctl restart "$BOOT_UNIT" 2>&1)"; then
    # The unit's own output names what refused the start; systemctl's error only says that the job failed.
    START_ERROR="$(journalctl --user -u "$BOOT_UNIT" -n 20 -o cat 2> /dev/null \
      | grep -v "^Starting \|^Failed \|$BOOT_UNIT" | grep . | tail -n 1)"
    START_ERROR="${START_ERROR:-${error//$'\n'/ }}"
    return 1
  fi
  wait_ready && return 0
  START_ERROR="$(last_error)"
  return 1
}

# The last line that the failed start added to the server log beside the marks of this script and the exit line.
last_error() {
  local line
  line="$(new_output | grep -av ' auto-return: \| launcher: server exited rc=' | grep . | tail -n 1)"
  printf '%s' "${line:-no server answered and the start wrote no error}"
}

main() {
  local log before failed=0 head

  [ -x "$BIN" ] || {
    echo "auto-return: no charliebot at $BIN" >&2
    exit 1
  }
  PORT="$(helper home-helper config "$HOME_DIR")" || exit 1
  down || return 0
  stay_out && return 0
  [ -n "$(newest_log)" ] || return 0

  # One run at a time, also while a release.sh holds the release lock. The lock is on the log directory itself.
  exec {SELF_LOCK_FD}< "$LOG_DIR"
  flock -n "$SELF_LOCK_FD" || return 0
  SHA="$(sed -n 's/^commit=//p' "$CURRENT/release.log" 2> /dev/null)"
  SHA="${SHA:-$(basename "$(readlink -f "$CURRENT")")}"
  take_release_lock || return 0
  trap release_lock_release EXIT
  down || return 0
  stay_out && return 0
  log="$(newest_log)"
  STOPPED="$(stop_time "$log")"
  say "the server is down since $(clock "$STOPPED")"

  head="$(git -C "$REPO_ROOT" rev-parse HEAD)" || return 1
  if [ "$head" != "$SHA" ]; then
    give_up "$log" "Not started: the current release is $SHA but the clone is at $head (a switch ended half way)."
    return 0
  fi

  before="$(live_runs_before)"
  while :; do
    log="$(newest_log)"
    if [ "$failed" -ge "$MAX_STARTS" ]; then
      give_up "$log" "$failed starts failed. Last error: $(slack_text "$START_ERROR")."
      return 0
    fi
    if [ "$(recent_starts)" -ge "$MAX_STARTS" ]; then
      give_up "$log" "Not started again: $MAX_STARTS automatic starts within one hour${START_ERROR:+. Last error: $(slack_text "$START_ERROR")}."
      return 0
    fi
    echo "$(now) auto-return: start $((failed + 1))" >> "$log"
    mark_log
    start_server && break
    failed=$((failed + 1))
    say "start $failed failed: $START_ERROR"
    if ! down; then
      say "a server or launcher is still there; leaving it"
      return 0
    fi
    if stay_out; then
      say "stopped on purpose or a start is under way; leaving it"
      return 0
    fi
    take_release_lock || {
      say "the release lock is taken; leaving it"
      return 0
    }
  done
  local answered
  answered="$(date +%s)"
  say "the server answers again"
  report_return "$before" "$answered"
}

START_ERROR=""
main
