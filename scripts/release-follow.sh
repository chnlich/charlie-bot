#!/usr/bin/env bash
# Follow main: switch the live server to each new version of main as soon as its checks are green, and stop with a
# clear reason when something is wrong.
#
#   scripts/release-follow.sh --min-gap MINUTES [--exclude-from SHA] [--dry-run]
#
# A manager session holds it with `charliebot session trigger --cmd`, for at most 7 days. It holds no state of its
# own: every pass reads main, the check results and the live release again. --min-gap starts at most one switch per
# MINUTES minutes, counted from the start of the newest switch that stopped a server; 0 means no limit, and it is the
# default. --exclude-from SHA skips SHA and every commit that holds it, green or not; the commit must be known and the
# flag is given once.
# --dry-run prints what one pass would do and exits 0; it reads main in a temporary clone and writes no release
# logs.
#
# Target, each pass: the newest commit on origin/main, newer than the live release and not excluded, whose check
# runs pass the rule scripts/release.sh applies, read without its waits (release_checks below). A commit with red
# or unfinished checks is passed over, never a stop. Some commit between the live release and the target must change a
# shipped file; its title does not count. A release ships rust/ (the CI build; not tests/ directories, tests.rs or the
# script-tests crate, which leave the program the same), scripts/systemd/ (the units scripts/release.sh installs),
# the SERVED_TREES and SERVED_PROMPT_DIRS markdown that scripts/release.sh lists,
# and the EMBEDDED files below that no served tree covers — every file the release build embeds from outside
# rust/, which the release_follow script test keeps this list complete against.
#
# It installs and switches with the target's own scripts/release.sh and scripts/switch-server.sh, from a clean clone
# pinned at the target, with no override flag.
#
# The caller gate of the release entry points (scripts/release/executor.sh) runs once at the start and again inside
# every release.sh and switch-server.sh the follower starts. The follower keeps CHARLIEBOT_RUN_TOKEN in the
# environment it passes to them for its whole life — it never unsets, blanks or replaces it — because a signed run
# token still reads GET /api/sessions/{id}/runs after its run ended, which is all the check needs, so the follower
# may outlive the turn that registered it. A refusal at the start check exits 3 with the refusal's text; with no
# token at all the check passes, as it does for a person at a terminal. The follower never works around a refusal,
# and scripts/switch/back-run.sh keeps its own rule.
#
# It waits, and looks again each poll, while:
#   - the 5-minute load (/proc/loadavg) is LOAD_MAX (80) or more, or disk pressure (/proc/pressure/io, some avg60)
#     is IO_MAX (25) or more, or a live voice conversation is open: the live server's log (server-latest.log) has
#     more `talk_relay_opened` than `talk_relay_closed` events (scripts/switch/talk-open.sh). A server that logs
#     neither cannot show one;
#   - the profile backup of this home runs, as a live restic process of its `backup` or its `forget --prune` step
#     (scripts/switch/backup-alive.sh): a busy host that holds only the switch, so the target still installs;
#   - it is 11:10Z to 11:50Z;
#   - the 5-minute render-error window of the previous switch is still open and the min-gap holds nothing: the next
#     target is already chosen and installed; only its switch waits;
#   - the filesystem of the releases directory has under DISK_MIN_GIB (12) GiB free: before an install and before
#     a switch;
#   - the min-gap since the newest switch has not passed: nothing installs until it has, so the commits that land
#     during it give one install, of the newest target;
#   - an install failed for a reason that may clear: the host release lock is held, the clean checkout cannot be
#     built, release.sh refused because a gh read or its git fetch failed, or its download stage hit a network error.
# The switch preflight owns improve-loop takeover. Before a switch the follower notes the running improve loops
# and reads each one after it: a loop `interrupted` by the restart, or `running` under a process other than the
# new server's, is a failed check.
#
# A switch that refuses because the root disk stayed busy, a voice call is open or the backup runs is a busy host, not a
# failure. That holds only when switch-server.sh exits 1, the old release is still current and answers, and the switch's
# own log lines say that it refused before any stop. For a voice call the last line is
# `preflight failed: a voice call is open`, and the next pass waits while the call runs; for the backup it is
# `preflight failed: the backup of this home is running`, and the switch waits while the backup runs. For the disk, the lines say
# that its disk wait ran out, and the last line must report the preflight gate's `the root disk read stayed
# above ...` or the `disk check failed before the stop` of the final sample or of a prewarm still cut after its
# repeated passes. Older releases wrote `preflight passed`
# before that final sample, so host_refusal accepts the refusal with or without that earlier line.
# The old release's version read gets up to 60 s to answer, since a busy disk can hold it past the usual 5 s.
# The follower then waits, reads main again and takes the newest target. The refused switch's run time counts in BUSY_S,
# and a quiet host between two refusals does not restart that count. It counts as no switch for --min-gap, and no
# check after a switch runs for it. Every other exit 1, 2 or 3 stops the follower.
#
# Waits come in four kinds. Planned waits — the min-gap, the daily window and the render window — count toward
# no limit and never move another count. A busy host or an open voice conversation exits 5 after BUSY_S (6 h) in
# one stretch, and prints one line with the reason once the stretch passes 30 minutes. Everything else — the host
# release lock, free disk space, install failures that may clear, installs each overtaken by a newer target before
# their switch — exits 5 after WAIT_S (30 min) of such waiting in one stretch; a switch, or no target, ends the
# stretch. Reads that keep failing count toward a stretch of their own, under the same WAIT_S: a pass whose reads
# all succeed ends it, so short failures scattered over hours never add up to a stop.
#
# Follower git and gh reads have 60 s to finish and 5 s to terminate. A read that keeps failing for WAIT_S exits
# 5, naming the read; a short failure preserves the wait of a target already selected. The live release not being
# on main exits 5 at once; having no newer green commit is the normal idle state and never ends the program.
#
# Stop conditions and their sources:
#   - exit 3, the new version did not go live: scripts/release.sh or scripts/switch-server.sh exit status 1, 2 or
#     3 (the two refusals and the install failures that may clear, above, excepted), a caller refusal, or a commit in
#     live..target with a message line that starts `Rollback-step: ` (the refusal names the commit and the required
#     step). A change that needs no step carries no such line; a step text that begins with the word `none`, in any
#     letter case, counts as no step, and the log names its commit once per target;
#   - exit 4, missing switch log, unexpected failure while the target serves, or a recorded run died during the
#     switch (switch-server.sh exit 4). Its readback, scripts/switch/readback.sh, proves every recorded run was
#     taken over before it exits 0. Exit 5 is also 4: the new release serves and a check failed. A switch of an
#     older release can still exit 6, 7 or 8 with its target serving, which the serving check reports as exit 4.
#   - exit 4, no server answered: it starts no server that is down — before a switch, and at the start, with or
#     without CHARLIEBOT_REPO_ROOT;
#   - exit 4, after a switch: missing times, or the interval from the switch log's `stopping the old server` to
#     the new log's first `http_request` is over 30 s — over 15 s is printed and the program goes on. The first
#     `GET /api/sessions/` failed (the follower's own not 200, or the new log's first one neither 200
#     nor 304), the longest session list the new log times (check_switch) took over 20 s — over
#     10 s is printed and the program goes on — no list is timed, the list is empty, or the new log holds a
#     `phase=render_error` line whose forwarded_for is not `-` (`-` is a browser on this host) within 5 minutes.
#     An improve loop the restart interrupted, or left `running` under another process, is a failed check too.
#     A failed post-switch check stops the program before any further switch.
# Other exits: 0 dry run or SIGINT/SIGTERM, taken between two switches (a release or switch in flight finishes
# first). 2 usage or a missing tool, script, authentication, configuration, access key, repository or writable
# work/log path; 5 a missing or off-main live release, reads that keep failing for 30 min, a busy host or voice
# hold of 6 h, or an everything-else wait of 30 min.
# It prints the switch's list of settings this host lacks (scripts/switch/missing-settings.sh).
# The follower pauses no scheduled task. A second follower waits on $CHARLIEBOT_HOME/run/release-follow.lock.
# The last output line says what happened, with the commit and the log path.
#
# GitHub requests: one `gh run list` call per pass, at most 60 an hour at the default 60 s poll, plus the reads
# release_checks makes for a commit whose ci.yml run is green — normally just the newest — and the ones release.sh
# makes for a release.
#
# Environment: CHARLIEBOT_HOME, CHARLIEBOT_RELEASES_DIR, CHARLIEBOT_LOG_DIR and CHARLIEBOT_RELEASE_LOG_DIR as
# scripts/home-paths.sh names them. CHARLIEBOT_REPO_ROOT is the runtime clone; unset, it is the working directory of
# the process that listens on the server's port. CHARLIEBOT_RELEASE_FOLLOW_POLL_S (60), _WAIT_S (1800), _BUSY_S
# (21600), _BUSY_NOTE_S (1800), _RENDER_S (300), _LOAD_MAX (80), _IO_MAX (25), _DISK_MIN_GIB (12), _QUIET_START and
# _QUIET_END (HHMM) set the cadence and bounds.
set -uo pipefail
umask 077
export GIT_OPTIONAL_LOCKS=0

# The program is two processes, because bash 5.2 drops a signal whose trap runs while it parses a $(...). The first
# one holds the pid a trigger watches: it traps the stop signals, runs no substitution after that, and ends with the
# exit code of the worker. The worker is a second copy of this script in its own session. A stop signal ends the
# marker, a tail that also ends when the first process dies; the worker stops once the marker is gone. The worker's own
# trap does nothing: it only keeps a signal sent to both processes (pkill -f) from ending the worker mid-switch.
if [ -z "${RELEASE_FOLLOW_STOP_MARKER:-}" ]; then
  for tool in setsid tail; do
    command -v "$tool" > /dev/null 2>&1 || { echo "release-follow: $tool is not on PATH" >&2; exit 2; }
  done
  tail --pid=$$ -s 0.1 -f /dev/null < /dev/null > /dev/null 2>&1 &
  marker=$!
  trap 'stopped=1; kill "$marker" 2> /dev/null' TERM INT
  RELEASE_FOLLOW_STOP_MARKER=$marker setsid "$BASH" "${BASH_SOURCE[0]}" "$@" &
  worker=$!
  while :; do
    stopped=0
    wait "$worker"
    rc=$?
    (( stopped )) || break
  done
  kill "$marker" 2> /dev/null
  exit "$rc"
fi
STOP_MARKER=$RELEASE_FOLLOW_STOP_MARKER
unset RELEASE_FOLLOW_STOP_MARKER
trap : TERM

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
. "$SCRIPT_DIR/home-paths.sh"
# The caller gate of the release entry points.
. "$SCRIPT_DIR/release/executor.sh" || exit 2
# The required-check names and verdict rule of the release gate; release_checks below reads the same check runs
# without the gate's waits.
. "$SCRIPT_DIR/release/required-checks.sh" || exit 2
. "$SCRIPT_DIR/release/ci-run.sh" || exit 2
declare -F ci_run_gate required_checks_gate > /dev/null \
  || { echo "release-follow: cannot load release gates from $SCRIPT_DIR/release" >&2; exit 2; }
. "$SCRIPT_DIR/switch/talk-open.sh" || exit 2
. "$SCRIPT_DIR/switch/backup-alive.sh" || exit 2

usage() {
  echo "usage: release-follow.sh [--min-gap MINUTES] [--exclude-from SHA] [--dry-run]" >&2
  exit 2
}

MIN_GAP_MIN=0
DRY_RUN=0
EXCLUDE=""
EXCLUDE_SET=0
while [ $# -gt 0 ]; do
  case "$1" in
    --min-gap) [[ ${2:-} =~ ^[0-9]+$ ]] || usage; MIN_GAP_MIN=$((10#$2)); shift 2 ;;
    --exclude-from)
      [[ ${2:-} =~ ^[0-9a-fA-F]{4,40}$ ]] || usage
      [ "$EXCLUDE_SET" = 0 ] || usage
      EXCLUDE=$2 EXCLUDE_SET=1
      shift 2 ;;
    --dry-run) DRY_RUN=1; shift ;;
    *) usage ;;
  esac
done

for tool in git jq curl flock timeout gh ss df pgrep; do
  command -v "$tool" > /dev/null 2>&1 || { echo "release-follow: $tool is not on PATH" >&2; exit 2; }
done
git() { timeout -k 5 60 git "$@"; }
gh() { timeout -k 5 60 gh "$@"; }
gh api / --silent > /dev/null 2>&1 || { echo "release-follow: gh is not authenticated" >&2; exit 2; }

HOME_DIR="$CHARLIEBOT_PROFILE_HOME"
RELEASES_DIR="${CHARLIEBOT_RELEASES_DIR:-$CHARLIEBOT_RELEASES_HOME}"
LOG_DIR="${CHARLIEBOT_LOG_DIR:-$CHARLIEBOT_SERVER_LOG_HOME}"
RELEASE_LOG_DIR="${CHARLIEBOT_RELEASE_LOG_DIR:-$CHARLIEBOT_RELEASE_LOG_HOME}"
export CHARLIEBOT_HOME="$HOME_DIR" CHARLIEBOT_RELEASES_DIR="$RELEASES_DIR" CHARLIEBOT_LOG_DIR="$LOG_DIR" \
  CHARLIEBOT_RELEASE_LOG_DIR="$RELEASE_LOG_DIR"

POLL_S="${CHARLIEBOT_RELEASE_FOLLOW_POLL_S:-60}"
OTHER_BUDGET_S="${CHARLIEBOT_RELEASE_FOLLOW_WAIT_S:-1800}"
BUSY_BUDGET_S="${CHARLIEBOT_RELEASE_FOLLOW_BUSY_S:-21600}"
BUSY_NOTE_S="${CHARLIEBOT_RELEASE_FOLLOW_BUSY_NOTE_S:-1800}"
RENDER_WINDOW_S="${CHARLIEBOT_RELEASE_FOLLOW_RENDER_S:-300}"
LOAD_MAX="${CHARLIEBOT_RELEASE_FOLLOW_LOAD_MAX:-80}"
IO_MAX="${CHARLIEBOT_RELEASE_FOLLOW_IO_MAX:-25}"
DISK_MIN_GIB="${CHARLIEBOT_RELEASE_FOLLOW_DISK_MIN_GIB:-12}"
QUIET_START="${CHARLIEBOT_RELEASE_FOLLOW_QUIET_START:-1110}"
QUIET_END="${CHARLIEBOT_RELEASE_FOLLOW_QUIET_END:-1150}"
SWITCH_TIMEOUT_S=3600
RELEASE_TIMEOUT_S=7200

# The served trees of the release, read from the one list scripts/release.sh defines.
served_list() { sed -n "s/^readonly $1=(\(.*\))\$/\1/p" "$SCRIPT_DIR/release.sh"; }
read -ra SERVED <<< "$(served_list SERVED_TREES)"
read -ra PROMPT_DIRS <<< "$(served_list SERVED_PROMPT_DIRS)"
[ "${#SERVED[@]}" -gt 0 ] && [ "${#PROMPT_DIRS[@]}" -gt 0 ] \
  || { echo "release-follow: scripts/release.sh names no served trees" >&2; exit 2; }
# The files the release build embeds from outside rust/ that no served tree or prompt dir covers: production
# include_str!/include_bytes! calls and build.rs reads. The release_follow script test
# every_embedded_file_is_shipped keeps this list complete.
EMBEDDED=(dev/check-skills-host-leak.sh dev/leak-patterns.sh dev/improve/member_kinds.txt dev/window-sizes.json)
PROMPT_MD=("${PROMPT_DIRS[@]/#/:(glob)}")
PROMPT_MD=("${PROMPT_MD[@]/%//**/*.md}")
SHIPPED=(rust/ scripts/systemd/ "${SERVED[@]/%//}" "${PROMPT_MD[@]}" "${EMBEDDED[@]}")
# Test-only paths under rust/. *_tests.rs is not one: tasks/src/commit_tests.rs is production code.
SHIPPED+=(':(exclude,glob)rust/**/tests/**' ':(exclude,glob)rust/**/tests.rs' ':(exclude)rust/crates/app/script-tests/')

FOLLOW_LOG=""
if [ "$DRY_RUN" = 0 ]; then
  mkdir -p "$RELEASE_LOG_DIR" || { echo "release-follow: cannot create $RELEASE_LOG_DIR" >&2; exit 2; }
  FOLLOW_LOG="$RELEASE_LOG_DIR/release-follow-$(date -u +%Y%m%d_%H%M%S)-$$.log"
fi
say() {
  local line
  line="$(date -u +%Y-%m-%dT%H:%M:%SZ) release-follow: $*"
  echo "$line"
  [ -z "$FOLLOW_LOG" ] || printf '%s\n' "$line" >> "$FOLLOW_LOG"
}
# finish CODE SENTENCE: the last output line, with the log path: it wakes a manager who has read nothing else.
finish() {
  local code=$1
  shift
  if [ "$code" = 3 ] && [ -n "${POST_TARGET:-}" ]; then
    set -- "$*; checks of live release $POST_TARGET were not finished"
  fi
  say "$*${FOLLOW_LOG:+; log $FOLLOW_LOG}"
  exit "$code"
}
# one_line FILE: the file's last lines on one line, for a last output line.
one_line() { tail -n 3 "$1" | tr '\n' ' '; }

WORK=""
KEY_HOLD=""
trap '[ -z "$WORK" ] || rm -rf -- "$WORK"; [ -z "$KEY_HOLD" ] || rm -rf -- "$KEY_HOLD"' EXIT

# guarded ARGS...: runs the command in its own session and waits for it to end.
guarded() {
  setsid "$@" 9>&- &
  local pid=$! rc=0
  wait "$pid"
  rc=$?
  # A signal to the worker ends a wait early.
  while kill -0 "$pid" 2> /dev/null; do
    wait "$pid"
    rc=$?
  done
  return "$rc"
}

stop_requested() { ! kill -0 "$STOP_MARKER" 2> /dev/null; }

# pause SECONDS: a sleep that a stop signal ends early.
pause() {
  # A zero poll interval skips the wait. GNU timeout would disable the deadline.
  [[ "$1" =~ ^(0+([.]0*)?|[.]0+)$ ]] && return 0
  timeout "$1" tail --pid="$STOP_MARKER" -s 0.1 -f /dev/null || :
}

exit_on_term() {
  stop_requested || return 0
  finish 0 "stopped by SIGTERM; live $(live_sha)${POST_TARGET:+, post-switch checks of $POST_TARGET not finished}"
}

# ---- the live release, the server and the runtime clone -------------------------------------------------------------

live_sha() {
  local link
  link=$(readlink -f "$RELEASES_DIR/current") && [ -d "$link" ] || { echo unknown; return 1; }
  basename "$link"
}

live_helper() { "$RELEASES_DIR/current/charliebot" switch-helper home-helper "$@"; }

# api PATH OUTFILE TIMEOUT_S: GET from the live server with the key; prints the HTTP status. API_EXEC=exec makes a
# backgrounded call's pid curl's own.
api() {
  ${API_EXEC:-} curl -sS -m "$3" -o "$2" -w '%{http_code}' \
    -H @<(printf 'Authorization: Bearer %s\n' "$(cat "$KEY_HOLD/key")") "http://127.0.0.1:$PORT$1" 2> /dev/null
}

server_answers() {
  [ "$(api /api/internal/version /dev/null "${1:-5}")" = 200 ]
}

# A busy disk can delay even the version response. Leave room for a slow request after the usual probe.
wait_for_old_server() {
  local deadline=$((SECONDS + 60)) remaining probe
  server_answers && return 0
  while (( (remaining = deadline - SECONDS) > 0 )); do
    API_EXEC=exec api /api/internal/version /dev/null "$remaining" > "$WORK/version.code" 9>&- &
    probe=$!
    while kill -0 "$probe" 2> /dev/null; do
      ! stop_requested || kill "$probe" 2> /dev/null
      exit_on_term
      pause 0.2
    done
    [ "$(cat "$WORK/version.code")" != 200 ] || return 0
    exit_on_term
    (( SECONDS < deadline )) && pause 1
  done
  return 1
}

find_runtime() {
  if [ -n "${CHARLIEBOT_REPO_ROOT:-}" ]; then
    cd "$CHARLIEBOT_REPO_ROOT" && pwd
    return
  fi
  local pid
  pid=$(ss -Hltnp "sport = :$PORT" | grep -o 'pid=[0-9]*' | head -n 1 | cut -d= -f2)
  [ -n "$pid" ] && git -C "$(readlink "/proc/$pid/cwd")" rev-parse --show-toplevel 2> /dev/null
}

# ---- the target ----------------------------------------------------------------------------------------------------

# green_commits: the commits of main whose ci.yml run succeeded, one per line. That run holds every job of a push.
# A commit from before the workflows merged had its integration jobs in a run of its own; required_checks_gate asks
# for each of their names on the commit, so it refuses a red or missing one and release_checks passes over a pending one.
green_commits() {
  local ci
  ci=$(cd "$RUNTIME" && gh run list --workflow ci.yml --branch main --limit 100 \
    --json headSha,status,conclusion,event,createdAt) || return 1
  jq -r <<< "$ci" '
    map(select((.event == "push" or .event == "workflow_dispatch") and .conclusion != "cancelled"))
    | group_by(.headSha)
    | map(sort_by(.createdAt) | last | select(.status == "completed" and .conclusion == "success") | .headSha)[]'
}

# A pending release gate sleeps before reading again. End only this subshell at that point so the
# follower can try the next commit, leaving both gates and their normal release waits intact.
release_checks() (
  sleep() { exit 1; }
  ci_run_gate "$REPO_SLUG" "$1" >/dev/null || exit $?
  required_checks_gate "$REPO_SLUG" "$1" >/dev/null
)

read_failed() {
  READ_FAIL=$1
  WHY="$1 failed"
}

# select_target: sets TARGET (empty when none), WHY (the reason), READ_FAIL (the failing read, empty when the reads
# worked) and FATAL (a stop reason, empty when the pass may go on). The newest commit that passes release_checks
# decides: every older passing commit's range is a part of its range. A commit that holds EXCLUDE_SHA is skipped,
# green or not.
select_target() {
  TARGET=""; WHY=""; READ_FAIL=""; FATAL=""
  ROLLBACK="" NONE_STEPS=""
  local live green sha commits paths messages excluded
  local -A EXCLUDED=()
  if [ "$DRY_RUN" = 0 ]; then
    git -C "$RUNTIME" fetch --quiet origin || { read_failed "git fetch origin"; return; }
  fi
  live=$(live_sha) || { FATAL="no live release under $RELEASES_DIR"; WHY=$FATAL; return; }
  git -C "$RUNTIME" merge-base --is-ancestor "$live" origin/main 2> /dev/null
  case $? in
    0) ;;
    124|137) read_failed "git merge-base"; return ;;
    *) FATAL="live release $live is not on main"; WHY=$FATAL; return ;;
  esac
  commits=$(git -C "$RUNTIME" rev-list "$live..origin/main") || { read_failed "git rev-list"; return; }
  green=$(green_commits) || { READ_FAIL="gh run list"; WHY="gh could not read the check runs"; return; }
  if [ -n "$EXCLUDE_SHA" ]; then
    # The commits that hold the excluded one are its descendants on the way to the tip: the ancestry path between
    # them, plus the excluded commit itself.
    excluded=$(git -C "$RUNTIME" rev-list --ancestry-path "$EXCLUDE_SHA..origin/main") \
      || { read_failed "git rev-list --ancestry-path"; return; }
    while IFS= read -r sha; do
      [ -n "$sha" ] && EXCLUDED[$sha]=1
    done <<< "$excluded"
    EXCLUDED[$EXCLUDE_SHA]=1
  fi
  WHY="no commit newer than $live passes the release checks and changes a shipped file"
  while read -r sha; do
    [ -n "$sha" ] && [ -z "${EXCLUDED[$sha]:-}" ] || continue
    grep -qx "$sha" <<< "$green" || continue
    release_checks "$sha"
    case $? in
      0) ;;
      3) read_failed "git or gh release checks of $sha"; return ;;
      *) continue ;;
    esac
    paths=$(git -C "$RUNTIME" log --format= --name-only --no-renames "$live..$sha" -- "${SHIPPED[@]}") \
      || { read_failed "git log of shipped files"; return; }
    if [ -z "$paths" ]; then
      WHY="newest passing $sha changes no shipped file"
      return
    fi
    # The whole body, not git's trailers: a squash merge puts more paragraphs after the step.
    messages=$(git -C "$RUNTIME" log --format='%x01%H%n%B' "$live..$sha") \
      || { read_failed "git log Rollback-step"; return; }
    # Two lines: the commits whose step is the word `none`, then the newest real step.
    { read -r NONE_STEPS; IFS= read -r ROLLBACK; } <<< "$(awk '
      function end_step(    text) {
        text = tolower(substr(step, length(commit) + 2))
        sub(/^[ \t]+/, "", text)
        if (text !~ /^none([^a-z0-9_]|$)/) { if (!real) real = step }
        else if (!seen[commit]++) none = none " " commit
        step = ""
      }
      step && /^[ \t]+[^ \t]/ { sub(/^[ \t]+/, " "); step = step $0; next }  # a wrapped step
      step { end_step() }
      /^\001/ { commit = substr($0, 2) }
      /^Rollback-step: / { step = commit " " substr($0, 16) }
      END { if (step) end_step(); print substr(none, 2); print real }' <<< "$messages")"
    TARGET=$sha
    return
  done <<< "$commits"
}

# ---- wait conditions ------------------------------------------------------------------------------------------------

# host_holds: one line per host condition that holds a switch.
host_holds() {
  local load io
  load=$(cut -d' ' -f2 /proc/loadavg)
  [ "${load%.*}" -lt "$LOAD_MAX" ] || echo "host busy: load $load"
  io=$(sed -nE 's/^some .*avg60=([0-9]+).*/\1/p' /proc/pressure/io)
  [ "${io:-0}" -lt "$IO_MAX" ] || echo "host busy: disk pressure $io"
  ! talk_call_open "$LOG_DIR/server-latest.log" || echo "a live voice conversation is open"
}

# disk_hold: prints the hold reason and returns 0 while the releases directory's filesystem is under DISK_MIN_GIB
# free.
disk_hold() {
  local avail
  avail=$(df -kP "$RELEASES_DIR" 2> /dev/null | awk 'NR == 2 {print $4}')
  if [[ ! $avail =~ ^[0-9]+$ ]]; then
    echo "cannot read the free space of $RELEASES_DIR"
    return 0
  fi
  (( avail < DISK_MIN_GIB * 1048576 )) || return 1
  echo "free disk space under ${DISK_MIN_GIB} GiB on $RELEASES_DIR ($(awk -v k="$avail" 'BEGIN {printf "%.1f", k / 1048576}') GiB free)"
}

in_quiet_window() {
  local now
  now=$((10#$(date -u +%H%M)))
  [ "$now" -ge "$((10#$QUIET_START))" ] && [ "$now" -lt "$((10#$QUIET_END))" ]
}

installed() { [ -f "$RELEASES_DIR/$1/charliebot-server" ]; }

gap_remaining() {
  local newest began
  (( MIN_GAP_MIN )) || return
  # A switch that stopped no server, such as a refused one, starts no gap.
  newest=$(find "$LOG_DIR" -maxdepth 1 -name 'switch_*.log' -exec grep -al ' switch: stopping the old server' {} + \
    | sed 's|.*/||' | sort | tail -n 1)
  if [[ $newest =~ ^switch_([0-9]{8})_([0-9]{2})([0-9]{2})([0-9]{2})\.log$ ]]; then
    began=$(date -d "${BASH_REMATCH[1]} ${BASH_REMATCH[2]}:${BASH_REMATCH[3]}:${BASH_REMATCH[4]}" +%s)
    echo $((began + MIN_GAP_MIN * 60 - $(date +%s)))
  fi
}

# ---- release and switch ---------------------------------------------------------------------------------------------

# make_checkout TARGET: a clean clone whose origin/main is TARGET, so the target's release.sh, which wants HEAD at
# origin/main, installs a target that is behind the tip.
make_checkout() {
  local dir="$WORK/checkout-$1"
  [ -d "$dir" ] && { echo "$dir"; return 0; }
  # A failure leaves no directory: the next call would take a partial one for a whole checkout.
  git clone --quiet --no-checkout "$RUNTIME" "$dir" \
    && git -C "$dir" remote set-url origin "$ORIGIN_URL" \
    && git -C "$dir" config remote.origin.fetch '+refs/heads/main:refs/remotes/origin/followed-main' \
    && git -C "$dir" fetch --quiet origin \
    && git -C "$dir" update-ref refs/remotes/origin/main "$1" \
    && git -C "$dir" checkout --quiet --detach "$1" \
    && echo "$dir" \
    || { rm -rf -- "$dir"; return 1; }
}

# in_checkout DIR TIMEOUT_S SCRIPT ARGS...: runs the checkout's script.
in_checkout() {
  local dir=$1 limit=$2
  shift 2
  guarded bash -c 'cd "$1" && shift && exec timeout "$@"' _ "$dir" "$limit" "$@"
}

lock_held() { grep -q 'host release lock .* is held' "$1"; }

# transient_release_failure RC OUTFILE: whether a failed release.sh may pass on a later try. Exit 2 is a preflight
# refusal, which may pass when it reports a failed gh read or git fetch. Exit 1 may pass when the download stage failed
# and its log names a network error. Every other refusal and failure stays.
transient_release_failure() {
  local log
  case $1 in
    2)
      grep -qE '^release: preflight refused: (gh failed while reading|gh could not read|gh or git could not read|git fetch origin failed)' "$2" ;;
    1)
      log=$(sed -n 's/^release: stage download failed: //p' "$2")
      [ -n "$log" ] && grep -qiE 'network is unreachable|could not resolve host|error connecting to|connection (reset|refused|closed)|timed out|timeout|HTTP 50[234]' "$log" ;;
    *) return 1 ;;
  esac
}

# install_release TARGET: 0 installed, 1 a failure that may clear, named in INSTALL_WAIT.
install_release() {
  local dir out="$WORK/release.out" rc=0
  dir=$(make_checkout "$1") || { INSTALL_WAIT="cannot build a clean checkout of $1"; return 1; }
  # A pass can be long: a follower told to stop, or whose first process is gone, starts nothing more.
  exit_on_term
  say "installing release $1"
  in_checkout "$dir" "$RELEASE_TIMEOUT_S" scripts/release.sh "$1" > "$out" 2>&1 || rc=$?
  cat "$out" >> "$FOLLOW_LOG"
  [ "$rc" != 0 ] || return 0
  if lock_held "$out"; then
    INSTALL_WAIT="the host release lock is held"
  elif transient_release_failure "$rc" "$out"; then
    INSTALL_WAIT="release.sh exited $rc: $(one_line "$out")"
  else
    finish 3 "release.sh of $1 exited $rc: $(one_line "$out")"
  fi
  return 1
}

# host_refusal: prints what refused when the switch log shows a refusal that waiting cures, made before any stop: an
# open voice call, a running backup, or a root disk that stayed busy (from the disk check before the stop or from the preflight's disk
# gate). Only lines with the switch's own stamp and prefix are read, so text that another tool prints into the log
# cannot pass for it.
host_refusal() {
  local lines last
  [ -f "$SWITCH_LOG" ] || return 1
  lines=$(grep -aE '^[0-9]{4}-[0-9]{2}-[0-9]{2} [0-9:.]+ switch: ' "$SWITCH_LOG") || return 1
  ! grep -q ' switch: stopping the old server' <<< "$lines" || return 1
  last=$(tail -n 1 <<< "$lines")
  if [[ $last == *" switch: preflight failed: $TALK_CALL_REFUSAL" ]]; then
    echo "$TALK_CALL_REFUSAL"
  elif [[ $last == *" switch: preflight failed: $BACKUP_REFUSAL" ]]; then
    echo "$BACKUP_REFUSAL"
  elif { [[ $last == *" switch: preflight failed: disk check failed before the stop" ]] \
    || [[ $last == *" switch: preflight failed: the root disk read stayed above "* \
      && $last == *" MB/s within "*"s; the heaviest readers are the lines above" ]]; } \
    && grep -q ' switch: the root disk stayed busy for ' <<< "$lines"; then
    echo "the root disk stayed busy"
  else
    return 1
  fi
}

# say_missing_settings: the settings this host lacks, as the switch logged them (scripts/switch/missing-settings.sh),
# each line once.
say_missing_settings() {
  local line
  [ -f "$SWITCH_LOG" ] || return 0
  while IFS= read -r line; do
    say "$line"
  done < <(sed -n 's/^.* switch: \(missing settings: \)/\1/p' "$SWITCH_LOG" | awk '!seen[$0]++')
}

# switch_to TARGET: 0 switched and POST_TARGET set, 1 the host release lock is held, 2 refused for a busy host, named in REFUSAL.
switch_to() {
  local dir out="$WORK/switch.out" rc=0 before
  before=$(live_sha)
  dir=$(make_checkout "$1") || finish 3 "cannot build a clean checkout of $1"
  exit_on_term
  say "switching the live server to $1"
  in_checkout "$dir" "$SWITCH_TIMEOUT_S" scripts/switch-server.sh rust "$1" > "$out" 2>&1 || rc=$?
  cat "$out" >> "$FOLLOW_LOG"
  SWITCH_LOG=$(sed -n 's/^switch log: //p' "$out" | head -n 1)
  say_missing_settings
  case "$rc" in
    0) ;;
    4 | 5)
      finish 4 "the switch to $1 exited $rc: the new release serves and a check failed; switch log $SWITCH_LOG" ;;
    *)
      [ "$rc" = 1 ] && lock_held "$out" && return 1
      if [ "$rc" = 1 ] && [ "$(live_sha)" = "$before" ] && REFUSAL=$(host_refusal) && wait_for_old_server; then
        rm -rf -- "$dir"
        return 2
      fi
      if [ "$rc" = 2 ] && grep -Fq "switched back: rust $before serves port " "$SWITCH_LOG"; then
        finish 3 "the switch to $1 switched back (exit 2): $before serves again; switch log $SWITCH_LOG"
      fi
      [ "$(live_sha)" != "$1" ] \
        || finish 4 "the switch to $1 exited $rc but $1 serves: $(one_line "$out")"
      finish 3 "the switch to $1 did not go live (exit $rc): $(one_line "$out")" ;;
  esac
  [ -f "$SWITCH_LOG" ] || finish 4 "the switch to $1 printed no switch log"
  POST_TARGET=$1
  POST_UNTIL=$(($(date +%s) + RENDER_WINDOW_S))
}

# ---- post-switch checks ---------------------------------------------------------------------------------------------

# millis STAMP [-u]: epoch milliseconds of a log stamp; the switch log is in local time, the server log in UTC.
millis() { date ${2:-} -d "$1" +%s%3N; }

# new_server_pids: the pids listening on the server's port, one per line.
new_server_pids() { ss -Hltnp "sport = :$PORT" 2> /dev/null | grep -o 'pid=[0-9]*' | cut -d= -f2 | sort -u; }

# loops_snapshot: one `session<TAB>loop` line per improve loop whose controller has not finished.
loops_snapshot() {
  local state rel sid lid status lock
  [ -d "$HOME_DIR/sessions" ] || return 0
  # A glob through the literal `loops` opens no other directory of a session; `find` opened them all.
  printf '%s\n' "$HOME_DIR"/sessions/*/loops/*/state.json | sort \
    | while IFS= read -r state; do
      rel=${state#"$HOME_DIR/sessions/"}
      sid=${rel%%/*}
      lid=$(basename "$(dirname "$state")")
      status=$(jq -r '.status // ""' "$state" 2> /dev/null)
      lock="$HOME_DIR/sessions/$sid/loops/active.lock"
      # A stopped loop that still holds the lock is finishing; the restart takes it over like a running one.
      if [ "$status" = running ] \
        || { [ "$status" = stopped ] && [ "$(cat "$lock" 2> /dev/null)" = "$lid" ]; }; then
        printf '%s\t%s\n' "$sid" "$lid"
      fi
    done
}

# check_loops: each loop the switch noted must show a clean end — not `interrupted`, and when still `running`,
# under the new server's pid.
check_loops() {
  [ -n "$LOOPS_BEFORE" ] || return 0
  local pids sid lid state status server_pid
  pids=$(new_server_pids)
  while IFS=$'\t' read -r sid lid; do
    [ -n "$sid" ] || continue
    state="$HOME_DIR/sessions/$sid/loops/$lid/state.json"
    [ -f "$state" ] || continue
    status=$(jq -r '.status // ""' "$state" 2> /dev/null)
    server_pid=$(jq -r '.server_pid // ""' "$state" 2> /dev/null)
    case "$status" in
      interrupted)
        finish 4 "improve loop $lid of session $sid was interrupted by the switch to $POST_TARGET" ;;
      running)
        [[ $server_pid =~ ^[0-9]+$ ]] && grep -qx "$server_pid" <<< "$pids" \
          || finish 4 "improve loop $lid of session $sid runs under server pid ${server_pid:-?}, not the new server's" ;;
    esac
  done <<< "$LOOPS_BEFORE"
}

# check_switch: the checks that run once, right after the switch.
check_switch() {
  local log stop first delta code line status="" took
  log=$(readlink -f "$LOG_DIR/server-latest.log")
  stop=$(grep -a 'stopping the old server' "$SWITCH_LOG" | tail -n 1)
  first=$(grep -a -m 1 ' http_request ' "$log")
  [ -n "$stop" ] && [ -n "$first" ] \
    || finish 4 "cannot time the restart of the switch to $POST_TARGET; switch log $SWITCH_LOG"
  delta=$(($(millis "${first:0:23}" -u) - $(millis "${stop:0:23}")))
  [ "$delta" -ge 0 ] && [ "$delta" -le 30000 ] \
    || finish 4 "after the switch to $POST_TARGET the server was away ${delta} ms, over 30 s"
  (( delta <= 15000 )) || say "after the switch to $POST_TARGET the server was away ${delta} ms, over 15 s"
  code=$(api /api/sessions/ "$WORK/sessions.json" 30)
  # The session list's time is the longest that either of two server lines names for a list in the new log:
  #   - `http_request` (server/src/request_log.rs), `duration_ms`: written when the response body has been sent or
  #     dropped. Its event exists only once the handler returned, so a caller that hangs up before that leaves none.
  #   - `slow_request` (session-api/src/slow_request.rs), `total_ms`: written by the blocking thread that did the
  #     list's work, when the wait for that thread plus the work took over 1 s, whether or not the caller still waits.
  # A hung-up list leaves neither line when that work took 1 s or less, had not started, panicked, or had not ended
  # when this check read the log.
  line=$(grep -a -m 1 'method=GET path=/api/sessions/ status=' "$log")
  if [ -n "$line" ]; then
    status=${line#* status=}
    status=${status%% *}
  fi
  took=$(LC_ALL=C sed -nE \
    -e 's#.* http_request +method=GET path=/api/sessions/ status=[0-9]+ duration_ms=([0-9]+).*#\1#p' \
    -e 's#.* slow_request +path=/api/sessions/ .*total_ms=([0-9]+).*#\1#p' "$log" | sort -n | tail -n 1)
  # 304 is a served list too: a browser that still holds the same list can be the new server's first caller.
  [ "$code" = 200 ] && [[ -z $line || $status == 200 || $status == 304 ]] && [ -n "$took" ] \
    || finish 4 "after the switch to $POST_TARGET the session list failed or cannot be timed (HTTP $code," \
      "first list line status ${status:-none}, ${took:-?} ms)"
  (( took <= 20000 )) || finish 4 "after the switch to $POST_TARGET the session list took ${took} ms, over 20 s"
  (( took <= 10000 )) || say "after the switch to $POST_TARGET the session list took ${took} ms, over 10 s"
  jq -e '.[0].id // empty' "$WORK/sessions.json" > /dev/null \
    || finish 4 "no session to check after the switch to $POST_TARGET"
  check_loops
  say "switch to $POST_TARGET: away ${delta} ms, session list ${took} ms"
}

# check_render_errors: exits on a remote browser's render error; 0 once the window has passed, 1 while it runs.
check_render_errors() {
  if grep -a 'phase=render_error' "$LOG_DIR/server-latest.log" | grep -av 'forwarded_for=-' > /dev/null; then
    finish 4 "a remote browser reported a render_error after the switch to $POST_TARGET"
  fi
  [ "$(date +%s)" -ge "$POST_UNTIL" ]
}

# ---- main ----------------------------------------------------------------------------------------------------------

PORT=$(live_helper config "$HOME_DIR") && [[ $PORT =~ ^[0-9]+$ ]] \
  || { echo "release-follow: the live release cannot read the server port from $HOME_DIR" >&2; exit 2; }
# A follower starts no server that is down. The public auth-status route answers only while one serves, so this
# check needs neither the runtime clone nor the access key and precedes both lookups.
[ "$(curl -sS -m 5 -o /dev/null -w '%{http_code}' "http://127.0.0.1:$PORT/api/auth/status" 2>/dev/null)" = 200 ] \
  || finish 4 "no server answered on port $PORT at start; the follower starts no server that is down"
RUNTIME=$(find_runtime) && [ -n "$RUNTIME" ] \
  || { echo "release-follow: cannot find the runtime clone; set CHARLIEBOT_REPO_ROOT" >&2; exit 2; }
ORIGIN_URL=$(git -C "$RUNTIME" remote get-url origin) || exit 2
export CHARLIEBOT_REPO_ROOT="$RUNTIME"
REPO_ROOT="$RUNTIME"
# A REST read, as release.sh's is.
REPO_SLUG=$(cd "$RUNTIME" && gh api 'repos/{owner}/{repo}' --jq .full_name 2>/dev/null) \
  || { echo "release-follow: cannot resolve the GitHub repository of $RUNTIME" >&2; exit 2; }
EXCLUDE_SHA=""
if [ -n "$EXCLUDE" ]; then
  # A commit pushed since the clone's last fetch is known too.
  [ "$DRY_RUN" = 1 ] || git -C "$RUNTIME" fetch --quiet origin
  EXCLUDE_SHA=$(git -C "$RUNTIME" rev-parse --verify "$EXCLUDE^{commit}" 2> /dev/null) \
    || { echo "release-follow: --exclude-from $EXCLUDE is not a commit of $RUNTIME" >&2; exit 2; }
fi

if [ "$DRY_RUN" = 1 ]; then
  WORK=$(mktemp -d "${TMPDIR:-/tmp}/charliebot-release-follow.XXXXXXXX") || exit 2
  common=$(git -C "$RUNTIME" rev-parse --path-format=absolute --git-common-dir) || exit 2
  git clone --quiet --no-checkout --single-branch --branch main --reference "$common" "$ORIGIN_URL" "$WORK/main" \
    || { echo "would wait: git could not read origin/main"; exit 0; }
  RUNTIME="$WORK/main"
  REPO_ROOT=$RUNTIME
  select_target
  echo "live release: $(live_sha)"
  if [ -n "$FATAL" ]; then
    echo "would stop: $FATAL"
    exit 0
  fi
  if [ -n "$READ_FAIL" ]; then
    echo "would wait: $WHY"
    exit 0
  fi
  if [ -z "$TARGET" ]; then
    echo "would not switch: $WHY"
    exit 0
  fi
  echo "target: $TARGET"
  holds=$(host_holds)
  ! in_quiet_window || holds+=$'\n'"the daily window $QUIET_START-$QUIET_END Z"
  [ -z "$ROLLBACK" ] || { echo "would stop: Rollback-step $ROLLBACK"; exit 0; }
  gap=$(gap_remaining)
  if (( gap > 0 )); then holds+=$'\n'"minimum gap before switching"; fi
  if disk_reason=$(disk_hold); then holds+=$'\n'"$disk_reason"; fi
  ! backup_alive "$HOME_DIR" || holds+=$'\n'"$BACKUP_REFUSAL"
  holds=$(grep . <<< "$holds" | paste -sd';' -)
  if [ -n "$holds" ]; then
    echo "would wait: $holds"
  elif installed "$TARGET"; then
    echo "would switch to $TARGET now"
  else
    echo "would install $TARGET, then run the switch preflight"
  fi
  exit 0
fi

# The caller gate runs once here, before anything can block; every release.sh and switch-server.sh the follower
# starts runs it again with the same CHARLIEBOT_RUN_TOKEN, which stays in the environment for the program's life.
# A refusal ends it with exit 3 and the refusal's text.
if ! caller_check=$(release_executor_check "$RELEASES_DIR/current/charliebot" "$HOME_DIR" 2>&1); then
  finish 3 "the caller check refused: $caller_check"
fi

# The lock comes before the work directory, so a parked follower holds no scratch space.
mkdir -p "$HOME_DIR/run" && exec 9> "$HOME_DIR/run/release-follow.lock" || exit 2
POST_TARGET=""
lock_notified=0
until flock -n 9; do
  exit_on_term
  if [ "$lock_notified" = 0 ]; then
    say "waiting for $HOME_DIR/run/release-follow.lock"
    lock_notified=1
  fi
  pause "$POLL_S"
done
WORK="$(mktemp -d "${TMPDIR:-/tmp}/charliebot-release-follow.XXXXXXXX")" || exit 2
# The key's file is in memory, apart from the work directory and its checkouts.
KEY_HOLD=$(mktemp -d /dev/shm/charliebot-key.XXXXXXXX) || exit 2
live_helper access-key "$HOME_DIR" "$KEY_HOLD/key" || finish 2 "cannot read the access key of $HOME_DIR"
say "started: min-gap $MIN_GAP_MIN min, runtime clone $RUNTIME, live $(live_sha)"

SWITCH_LOG=""
POST_UNTIL=0
CHECKED=0
# The waited time of the limited kinds of wait, and the kind the wait under way counts toward.
OTHER_MS=0
BUSY_MS=0
# Failing reads: consecutive failing passes only, so a pass whose reads succeed starts this count over.
READ_FAIL_MS=0
BUSY_NOTED=0
# 1 from a switch's busy-host refusal or a backup hold to the end of its stretch: BUSY_MS then survives a quiet host,
# which the install of a newer target during a backup sees.
REFUSED=0
CHARGE=""
MARK_MS=0
# The installed target that has not switched yet, and how long its install took.
PENDING=""
PENDING_MS=0
LOOPS_BEFORE=""
LAST_NOTE=""
# The targets whose passed-over `none` steps the log already names.
declare -A NONE_SAID=()
# note TEXT: says TEXT when it differs from the previous note.
note() {
  [ "$1" = "$LAST_NOTE" ] || say "$1"
  LAST_NOTE=$1
}

now_ms() { echo $((${EPOCHREALTIME//[!0-9]/} / 1000)); }

# charge: adds the time since the last limited wait began, the passes after it included, to that wait's count. Each
# wait calls it first, so a planned wait's own time reaches no count.
charge() {
  case $CHARGE in
    other) OTHER_MS=$((OTHER_MS + $(now_ms) - MARK_MS)) ;;
    read) READ_FAIL_MS=$((READ_FAIL_MS + $(now_ms) - MARK_MS)) ;;
    busy) BUSY_MS=$((BUSY_MS + $(now_ms) - MARK_MS)) ;;
  esac
  CHARGE=""
}

# end_stretch: a switch, or no target, ends every limited stretch.
end_stretch() {
  OTHER_MS=0 BUSY_MS=0 READ_FAIL_MS=0 BUSY_NOTED=0 REFUSED=0 CHARGE="" PENDING=""
}

# limited_pause KIND BUDGET_S REASON: exit 5 once the kind's budget is spent, else pause toward its end.
limited_pause() {
  local kind=$1 budget=$2 reason=$3 spent
  case $kind in
    other) spent=$OTHER_MS ;;
    read) spent=$READ_FAIL_MS ;;
    *) spent=$BUSY_MS ;;
  esac
  (( spent < budget * 1000 )) || finish 5 "waited $((spent / 1000)) s: $reason; live $(live_sha)"
  note "waiting: $reason"
  CHARGE=$kind
  MARK_MS=$(now_ms)
  pause "$(awk -v ms="$((budget * 1000 - spent))" -v poll="$POLL_S" \
    'BEGIN {limit = ms / 1000; print limit < poll ? limit : poll}')"
}

# other_wait REASON: the everything-else wait.
other_wait() { charge; limited_pause other "$OTHER_BUDGET_S" "$1"; }

# read_wait REASON: a read that keeps failing, under the everything-else budget but in a stretch of its own.
read_wait() { charge; limited_pause read "$OTHER_BUDGET_S" "$1"; }

# busy_wait REASON: a busy host or an open voice conversation, noted once past BUSY_NOTE_S.
busy_wait() {
  charge
  if (( BUSY_MS > BUSY_NOTE_S * 1000 && BUSY_NOTED == 0 )); then
    say "still waiting after $((BUSY_MS / 60000)) min: $1"
    BUSY_NOTED=1
  fi
  limited_pause busy "$BUSY_BUDGET_S" "target $TARGET waits on a busy host or open voice conversation: $1"
}

# planned_wait REASON [PAUSE_S]: a planned wait counts toward no limit.
planned_wait() {
  charge
  note "waiting: $1"
  pause "$(awk -v p="${2:-$POLL_S}" -v poll="$POLL_S" 'BEGIN {print p < poll ? p : poll}')"
}

while :; do
  exit_on_term
  # The previous switch's post-switch checks run over the passes its render-error window covers; only a failed one
  # stops the program, and the window's end frees the next switch — the next target's release is already installed.
  if [ -n "$POST_TARGET" ]; then
    [ "$CHECKED" = 1 ] || check_switch
    CHECKED=1
    if check_render_errors; then
      say "post-switch checks passed for $POST_TARGET"
      rm -rf -- "$WORK/checkout-$POST_TARGET"
      POST_TARGET=""
      POST_UNTIL=0
    fi
  fi
  select_target
  if [ -n "$FATAL" ]; then
    finish 5 "$FATAL"
  fi
  if [ -n "$READ_FAIL" ]; then
    read_wait "$READ_FAIL failed"
    continue
  fi
  # Every read of this pass succeeded: the read stretch ends, while a target's own waits keep theirs.
  READ_FAIL_MS=0
  [ "$CHARGE" != read ] || CHARGE=""
  if [ -z "$TARGET" ]; then
    end_stretch
    note "waiting: $WHY"
    pause "$POLL_S"
    continue
  fi
  if [ -n "$NONE_STEPS" ] && [ -z "${NONE_SAID[$TARGET]:-}" ]; then
    say "target $TARGET: passed over the Rollback-step \`none\` of $NONE_STEPS"
    NONE_SAID[$TARGET]=1
  fi
  [ -z "$ROLLBACK" ] || finish 3 "cannot switch to $TARGET: Rollback-step $ROLLBACK"
  # Planned waits come before the busy check, so their time never counts as a busy hold.
  if in_quiet_window; then
    planned_wait "target $TARGET waits: the daily window"
    continue
  fi
  # The min-gap also holds the install: a release installed now would be overtaken before the gap ends.
  planned="" gap=$(gap_remaining)
  if (( gap > 0 )); then
    planned="the min-gap"
  elif [ -n "$POST_TARGET" ] && installed "$TARGET"; then
    planned="the render-error window of $POST_TARGET" gap=$POLL_S
  fi
  if [ -n "$planned" ]; then
    server_answers || finish 4 "no server answered before the switch to $TARGET; live $(live_sha)"
    planned_wait "target $TARGET waits: $planned" "$gap"
    continue
  fi
  holds=$(host_holds)
  # The backup holds only the switch: an uninstalled target installs meanwhile. A target installed during the backup
  # had no chance to switch, so a newer one does not count it as overtaken.
  if installed "$TARGET" && backup_alive "$HOME_DIR"; then
    holds+=$'\n'"$BACKUP_REFUSAL"
    REFUSED=1 PENDING=""
  fi
  holds=$(grep . <<< "$holds" | paste -sd';' -)
  if [ -n "$holds" ]; then
    busy_wait "$holds"
    continue
  fi
  if (( REFUSED )); then
    charge
  else
    BUSY_MS=0
    BUSY_NOTED=0
    [ "$CHARGE" != busy ] || CHARGE=""
  fi
  server_answers || finish 4 "no server answered before the switch to $TARGET; live $(live_sha)"
  if disk_reason=$(disk_hold); then
    other_wait "target $TARGET waits: $disk_reason"
    continue
  fi
  if ! installed "$TARGET"; then
    if [ -n "$PENDING" ] && [ "$PENDING" != "$TARGET" ]; then
      charge
      OTHER_MS=$((OTHER_MS + PENDING_MS))
      PENDING=""
      (( OTHER_MS < OTHER_BUDGET_S * 1000 )) \
        || finish 5 "waited $((OTHER_MS / 1000)) s: installs each overtaken by a newer target; live $(live_sha)"
    fi
    began=$(now_ms)
    if install_release "$TARGET"; then
      PENDING=$TARGET PENDING_MS=$(($(now_ms) - began))
    else
      other_wait "target $TARGET waits: $INSTALL_WAIT"
    fi
    continue
  fi
  LOOPS_BEFORE=$(loops_snapshot)
  CHECKED=0
  charge
  began=$(now_ms)
  rc=0
  switch_to "$TARGET" || rc=$?
  case $rc in
    0) end_stretch ;;
    1) other_wait "target $TARGET waits: the host release lock is held" ;;
    2)
      # The install had its switch, so a newer target does not count it as overtaken.
      REFUSED=1 PENDING=""
      BUSY_MS=$((BUSY_MS + $(now_ms) - began))
      busy_wait "the switch refused, $REFUSAL and nothing was stopped; switch log $SWITCH_LOG" ;;
  esac
done
