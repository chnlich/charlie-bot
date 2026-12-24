#!/usr/bin/env bash
# Tells the operator, by Slack direct message, that the CharlieBot server stopped unexpectedly and is not
# running, with the stop's time and the command that starts it by hand. A user's own crontab runs it once a
# minute from the runtime clone; one run reads the server's state and sends at most one message. It starts,
# stops and signals nothing, runs no tmux or systemctl verb that changes state, and takes no lock that a
# starting server, a switch or a release could be refused by: the home's writer lock and the host release
# lock are read through /proc/locks, never with flock. Run it in the host's initial PID namespace, as cron does:
# inside another one /proc/locks leaves out a lock whose taking process has exited, such as a switch's.
#
# Turn it on with this crontab line, with <clone> replaced by the runtime clone and <slack user id> by the
# operator's Slack user id. The line does nothing while the clone does not hold this script. Comment the
# line out to turn everything off.
#   * * * * * if [ -x <clone>/scripts/server-down-alert.sh ]; then <clone>/scripts/server-down-alert.sh <slack user id>; fi
#
# A run sends the message when all of this holds, on two looks GAP_S seconds apart:
# - No process holds the home's writer lock on either look, so a short restart sends nothing and a launcher
#   that hangs without a server is still reported. While a process holds it a run reads no log content,
#   since it runs each minute beside a serving server whose log can be large. The port and the config
#   are not read.
# - The newest server log whose launch the home's writer fence did not refuse does not end its launch
#   with the launcher's rc=0 exit line (a Ctrl-C stop), and does not carry this script's mark for the
#   stop. A refused launch leaves a log of its own, known by the server's own refusal line and not by
#   rc=3 alone; the checks, the mark and the stop time all name the judged log. With no server log at
#   all a run sends nothing.
# - No live process other than release.sh holds the host release lock: a switch holds it while it stops
#   the old server, so a stop in a switch sends nothing, while release.sh holds it while the old server
#   serves, so a stop under it is still reported.
# - The host has been up for at least MIN_UP_S seconds, so a boot sends nothing.
# The last three are read on the second look too. Two runs never overlap into two messages: a run that
# finds every reason to send takes a flock on the log directory for its two looks and its post.
#
# The message is one English direct message with the user's mention: that the server stopped
# unexpectedly and is not running, the time of the stop — the judged log's last write, which the
# launcher's exit line is — shown in the zone the script runs in, with the zone's name, and a
# paste-safe command that starts it, offered for the case the server is still down — after a dead
# user manager the next login starts it through the boot unit. A `TZ=<zone>` before the script in
# the crontab line chooses the zone shown. The command creates the charliebot tmux session or a
# window in it and types the launcher into the pane it made only, so it never types into a pane
# that already exists, and the pane's shell outlives the server as scripts/switch-server.sh needs.
# It is no boot-unit start, which does nothing while the tmux session exists. The post goes
# through `charliebot slack request --token bot` of the current release and also goes out when
# config.yaml does not parse, since the post needs no config read.
#
# After a post that succeeds the script appends its mark line to the judged log, so one stop gets
# one message; the next start writes a new log. A failed post writes no mark, so the next minute tries
# again; the failure goes to stderr and to server-down-alert.log beside the server logs only when its
# reason changes or for the first failure of a stop. No state file, no config key, no option beyond the
# one argument.
#
# Known limit: a Ctrl-C during the launcher's checks, before the server runs, writes no exit line, so the
# state of the log before it decides.
#
# Each CHARLIEBOT_SERVER_DOWN_ALERT_* variable replaces one value below; the tests shorten them.
set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
. "$SCRIPT_DIR/home-paths.sh"
. "$SCRIPT_DIR/release/lock.sh"

HOME_DIR="$CHARLIEBOT_PROFILE_HOME"
export CHARLIEBOT_HOME="$HOME_DIR"
RELEASES_DIR="${CHARLIEBOT_RELEASES_DIR:-$CHARLIEBOT_RELEASES_HOME}"
LOG_DIR="${CHARLIEBOT_LOG_DIR:-$CHARLIEBOT_SERVER_LOG_HOME}"
CURRENT="$RELEASES_DIR/current"
BIN="$CURRENT/charliebot"
ALERT_LOG="$LOG_DIR/server-down-alert.log"
WRITER_LOCK="$HOME_DIR/state/home_writer.lock"
GAP_S="${CHARLIEBOT_SERVER_DOWN_ALERT_GAP_S:-45}"
MIN_UP_S="${CHARLIEBOT_SERVER_DOWN_ALERT_MIN_UP_S:-300}"
UPTIME_FILE="${CHARLIEBOT_SERVER_DOWN_ALERT_UPTIME_FILE:-/proc/uptime}"
SELF_LOCK_FD=""
OPERATOR=""
POST_ERROR=""
POST_RC=0

now() { date '+%Y-%m-%d %H:%M:%S.%3N'; }

clock() { date -d "@$1" '+%Y-%m-%d %H:%M:%S %Z'; }

# judged_log: the newest server log whose launch the home's writer fence did not refuse, by the
# launch second in its name; empty when there is none or when every log is a refused launch's. A
# refused launch's log carries the server's own refusal line; the launcher's rc=3 exit alone marks
# nothing, since a startup failure that is no refusal ends rc=3 too.
judged_log() {
  local logs=() log i
  for log in "$LOG_DIR"/server_[0-9]*.log; do
    [ -e "$log" ] && logs+=("$log")
  done
  for ((i = ${#logs[@]} - 1; i >= 0; i--)); do
    if ! grep -aq 'server_startup_refused_home_writer_fence' "${logs[$i]}"; then
      printf '%s' "${logs[$i]}"
      return 0
    fi
  done
}

# lock_held FILE: a process holds an flock on FILE. /proc/locks names the holder's device and inode, so this
# read takes no lock that a starting server, a switch or a release could be refused by.
lock_held() {
  local file=$1 major minor inode id
  [ -e "$file" ] || return 1
  read -r major minor inode < <(stat -L -c '%Hd %Ld %i' "$file") || return 1
  printf -v id '%02x:%02x:%s' "$major" "$minor" "$inode"
  awk -v id="$id" '$2 == "FLOCK" && $6 == id { found = 1 } END { exit !found }' /proc/locks
}

# writer_lock_free: no process holds the home's writer lock, which a live server holds for its lifetime.
writer_lock_free() { ! lock_held "$WRITER_LOCK"; }

# release_lock_free: the host release lock is free, or its live holder is release.sh. A switch holds the
# lock while it stops the old server, so its hold means a stop is under way; release.sh holds it while the
# old server serves, so a stop under it is still unexpected. A held lock whose record is missing, names
# another script or a dead pid stays out: the holder cannot be proven to be release.sh.
release_lock_free() {
  lock_held "$RELEASE_LOCK_FILE" || return 0
  local line
  IFS= read -r line < "$RELEASE_LOCK_RECORD" 2> /dev/null || return 1
  [[ "$line" =~ ^script=release\.sh\ .*\ pid=([0-9]+)\  ]] || return 1
  [ -d "/proc/${BASH_REMATCH[1]}" ]
}

# host_up: the host has been up at least MIN_UP_S seconds, so a boot sends nothing.
host_up() {
  local up
  up="$(awk '{ print int($1) }' "$UPTIME_FILE" 2> /dev/null)" || return 1
  [ "${up:-0}" -ge "$MIN_UP_S" ]
}

# stopped_on_purpose LOG: the log's last launcher exit line is rc=0, the mark of a Ctrl-C stop.
stopped_on_purpose() {
  local line
  line="$(grep -a '^[0-9-]* [0-9:.]* launcher: server exited rc=' "$1" | tail -n 1)"
  [[ "$line" =~ rc=0$ ]]
}

# marked LOG: the log carries this script's mark for a stop it already reported.
marked() { grep -aq 'server-down-alert: sent' "$1"; }

# down: every reason to send holds. The writer lock is read before any log content: while a process
# holds it a run reads no log, since it runs each minute beside a serving server whose log can be
# large. The judged log must exist and pass the stop checks; the release lock and the uptime are read
# again on the second look through this same call. DOWN_LOG holds the log the checks judged, so the
# mark and the stop time name that launch even if a newer refused log appears.
DOWN_LOG=""
down() {
  writer_lock_free || return 1
  DOWN_LOG="$(judged_log)"
  [ -n "$DOWN_LOG" ] || return 1
  stopped_on_purpose "$DOWN_LOG" && return 1
  marked "$DOWN_LOG" && return 1
  release_lock_free || return 1
  host_up
}

# stop_time LOG: the epoch of the stop — the log's last write, which the launcher's exit line is.
# The exit line's time names no zone, so the write's instant is the stop's whatever zone each side runs in.
stop_time() {
  stat -c %Y "$1"
}

# dq TEXT / sq TEXT: TEXT as one shell word inside double or single quotes, for the paths the start command
# and the pane's launch line carry.
dq() {
  local text=$1
  text="${text//\\/\\\\}"
  text="${text//\"/\\\"}"
  text="${text//\$/\\$}"
  text="${text//\`/\\\`}"
  printf '"%s"' "$text"
}

sq() { local text=${1//\'/\'\\\'\'}; printf "'%s'" "$text"; }

# Slack reads &, < and > as markup, so text from a log or a command is escaped before it joins a message.
slack_text() { printf '%s' "$1" | sed 's/&/\&amp;/g; s/</\&lt;/g; s/>/\&gt;/g'; }

# json_string TEXT: TEXT as one JSON string, its newlines and tabs kept as escapes.
json_string() {
  local text
  text="$(printf '%s' "$1" | tr -d '\000-\010\013\014\016-\037')"
  text="${text//\\/\\\\}"
  text="${text//\"/\\\"}"
  text="${text//$'\n'/\\n}"
  text="${text//$'\t'/\\t}"
  printf '"%s"' "$text"
}

# The paste-safe way to start the server by hand: a new charliebot session, or a window in the one that a
# stopped server left, whose pane gets the launcher typed into it. The pane's shell outlives the server.
start_command() {
  local launch
  launch="cd $(dq "$REPO_ROOT") && env CHARLIEBOT_HOME=$(dq "$HOME_DIR") \
CHARLIEBOT_RELEASES_DIR=$(dq "$RELEASES_DIR") CHARLIEBOT_LOG_DIR=$(dq "$LOG_DIR") \
./scripts/start-server.sh"
  printf "p=\$(tmux new-session -d -P -F '#{pane_id}' -s charliebot -c %s 2>/dev/null || \
tmux new-window -d -P -F '#{pane_id}' -t '=charliebot:' -c %s) && \
tmux send-keys -t \"\$p\" C-u %s Enter" "$(sq "$REPO_ROOT")" "$(sq "$REPO_ROOT")" "$(sq "$launch")"
}

# alert_text STOPPED_EPOCH: the message body, before the mention and the Slack escaping.
alert_text() {
  printf 'CharlieBot server stopped unexpectedly at %s and is not running.\n\nIf it is still down, paste this into a shell:\n\n```\n%s\n```' "$(clock "$1")" "$(start_command)"
}

# post TEXT: one direct message from the bot to the operator, with a mention. POST_ERROR and POST_RC hold the
# failure's stderr and exit code.
post() {
  POST_ERROR=""
  POST_RC=0
  POST_ERROR="$("$BIN" slack request --token bot POST https://slack.com/api/chat.postMessage \
    --json "{\"channel\":\"$OPERATOR\",\"text\":$(json_string "<@$OPERATOR> $(slack_text "$1")")}" \
    2>&1 > /dev/null)"
  POST_RC=$?
}

# log_failure LOGNAME REASON: one line in the alert log beside the server logs, only when REASON differs from
# the last logged one or the stop (LOGNAME) is new.
log_failure() {
  local key="post failed for $1: $2" last
  last="$(tail -n 1 "$ALERT_LOG" 2> /dev/null)"
  [ "${last#*server-down-alert: }" = "$key" ] && return 0
  echo "$(now) server-down-alert: $key" >> "$ALERT_LOG"
}

main() {
  [ "$#" -eq 1 ] || {
    echo "usage: server-down-alert.sh <slack user id>" >&2
    exit 2
  }
  OPERATOR=$1
  command -v flock > /dev/null 2>&1 || {
    echo "server-down-alert: flock is on PATH for the run lock" >&2
    exit 1
  }
  down || return 0
  # One run at a time, also while a release.sh holds the release lock. The lock is on the log directory itself.
  exec {SELF_LOCK_FD}< "$LOG_DIR"
  flock -n "$SELF_LOCK_FD" || return 0
  sleep "$GAP_S"
  down || return 0
  local stopped reason
  stopped="$(stop_time "$DOWN_LOG")"
  post "$(alert_text "$stopped")"
  if [ "$POST_RC" = 0 ]; then
    echo "$(now) server-down-alert: sent" >> "$DOWN_LOG"
    return 0
  fi
  reason="$(printf '%s' "$POST_ERROR" | head -n 1 | tr -s '[:space:]' ' ' | cut -c1-200)"
  [ -n "$reason" ] || reason="no error text"
  echo "server-down-alert: the Slack post failed (rc=$POST_RC): $reason" >&2
  log_failure "$(basename "$DOWN_LOG")" "rc=$POST_RC: $reason"
}

main "$@"
