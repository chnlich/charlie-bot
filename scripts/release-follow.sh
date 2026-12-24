#!/usr/bin/env bash
# Follow main: switch the live server to each new version of main as soon as its checks are green, and stop with a
# clear reason when something is wrong.
#
#   scripts/release-follow.sh --min-gap MINUTES [--dry-run]
#
# A manager session holds it with `charliebot session trigger --cmd`, for at most 7 days. It holds no state of its
# own: every pass reads main, the check results and the live release again. --min-gap starts at most one switch per
# MINUTES minutes, counted from the newest switch log; 0 means no limit, and it is the default. --dry-run prints
# what one pass would do and exits 0; it fetches origin in the runtime clone and changes nothing else.
#
# Target, each pass: the newest commit on origin/main, newer than the live release, whose check runs pass the rule
# scripts/release.sh applies, read without its waits (release_checks below). A commit with red or unfinished checks
# is passed over, never a stop. Some commit of type fix, feat or perf between the live release and the target must
# change a file a release ships: rust/ (the CI build), scripts/systemd/ (the units scripts/release.sh installs),
# the SERVED_TREES and SERVED_PROMPT_DIRS markdown that scripts/release.sh lists, and the EMBEDDED files below that
# no served tree covers — every file the release build embeds from outside rust/, which the release_follow script
# test keeps this list complete against.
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
#   - the 5-minute load (/proc/loadavg) is LOAD_MAX (50) or more, or disk pressure (/proc/pressure/io, some avg60) is
#     IO_MAX (25) or more;
#   - it is 11:10Z to 11:50Z;
#   - the target release's `charliebot switch-helper home-helper scan` prints a `block` line, which is the switch's
#     own refusal rule (an improve loop the target cannot take over). Read once the target is installed;
#   - a live voice conversation is open: the live server's log (server-latest.log) has more `talk_relay_opened` than
#     `talk_relay_closed` events. A server that logs neither cannot show one;
#   - the 5-minute render-error window of the previous switch is still open: the next target is already chosen and
#     installed; only its switch waits.
# Waiting WAIT_BUDGET_S (30 minutes) for a target, in one stretch and across read failures, exits 5. The daily
# window does not count.
#
# No wait is silent for ever. A git fetch or gh read that keeps failing for WAIT_BUDGET_S in one stretch exits 5
# naming the failing read, and a short failure does not reset the count of a target that is already waiting. The
# live release not being on main exits 5 at once; having no newer green commit is the normal idle state and never
# ends the program.
#
# Stop conditions and their sources:
#   - exit 3, the new version did not go live: scripts/release.sh or scripts/switch-server.sh exit status 1, 2 or 3,
#     or the start caller check refused;
#   - exit 4, a recorded run died during the switch: switch-server.sh exit 4 (its readback, scripts/switch/readback.sh,
#     proves every recorded run was taken over before it exits 0 or 8). Exits 5, 6 and 7 are also 4: the new release
#     serves and a check failed;
#   - exit 4, no server answered: it starts no server that is down — before a switch, and at the start, with or
#     without CHARLIEBOT_REPO_ROOT;
#   - exit 4, after a switch: the time from the switch log's `stopping the old server` to the new server log's first
#     `http_request` is over 15 s; the new log's first `GET /api/sessions/` took over 10 s; scripts/live-shot.mjs, on
#     the home page and one session page, fails to find the app or raises an uncaught script error; or the new log
#     holds a `phase=render_error` line whose forwarded_for is not `-` (`-` is a browser on this host) within 5
#     minutes. A failed post-switch check stops the program before any further switch.
# Other exits: 0 SIGTERM, taken between two switches (a release or switch in flight finishes first); 2 usage or a
# missing tool; 5 above, or the live release not on main. A switch that ends with a pending screenshot judge
# (switch-server.sh exit 8) is complete: the program prints the record's path and goes on. It pauses no scheduled
# task. A second follower waits on $CHARLIEBOT_HOME/run/release-follow.lock. The last output line says what
# happened, with the commit and the log path.
#
# GitHub requests: two `gh run list` calls per pass, at most 120 an hour at the default 60 s poll, plus the reads
# release_checks makes for a commit whose workflow runs are green — normally just the newest — and the ones
# release.sh makes for a release.
#
# Environment: CHARLIEBOT_HOME, CHARLIEBOT_RELEASES_DIR, CHARLIEBOT_LOG_DIR and CHARLIEBOT_RELEASE_LOG_DIR as
# scripts/home-paths.sh names them. CHARLIEBOT_REPO_ROOT is the runtime clone; unset, it is the working directory of
# the process that listens on the server's port. CHARLIEBOT_RELEASE_FOLLOW_POLL_S (60), _WAIT_S (1800), _RENDER_S
# (300), _LOAD_MAX, _IO_MAX, _QUIET_START and _QUIET_END (HHMM) set the cadence and bounds.
set -uo pipefail
umask 077
export GIT_OPTIONAL_LOCKS=0

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
. "$SCRIPT_DIR/home-paths.sh"
# The caller gate of the release entry points.
. "$SCRIPT_DIR/release/executor.sh" || exit 2
# The required-check names and verdict rule of the release gate; release_checks below reads the same check runs
# without the gate's waits.
. "$SCRIPT_DIR/release/required-checks.sh" || exit 2
declare -F judge_check_runs required_check_names > /dev/null \
  || { echo "release-follow: cannot load the required-check rule from $SCRIPT_DIR/release/required-checks.sh" >&2; exit 2; }

usage() {
  echo "usage: release-follow.sh [--min-gap MINUTES] [--dry-run]" >&2
  exit 2
}

MIN_GAP_MIN=0
DRY_RUN=0
while [ $# -gt 0 ]; do
  case "$1" in
    --min-gap) [[ ${2:-} =~ ^[0-9]+$ ]] || usage; MIN_GAP_MIN=$((10#$2)); shift 2 ;;
    --dry-run) DRY_RUN=1; shift ;;
    *) usage ;;
  esac
done

for tool in git jq curl flock setsid timeout gh ss node; do
  command -v "$tool" > /dev/null 2>&1 || { echo "release-follow: $tool is not on PATH" >&2; exit 2; }
done
gh auth status > /dev/null 2>&1 || { echo "release-follow: gh is not authenticated" >&2; exit 2; }

HOME_DIR="$CHARLIEBOT_PROFILE_HOME"
RELEASES_DIR="${CHARLIEBOT_RELEASES_DIR:-$CHARLIEBOT_RELEASES_HOME}"
LOG_DIR="${CHARLIEBOT_LOG_DIR:-$CHARLIEBOT_SERVER_LOG_HOME}"
RELEASE_LOG_DIR="${CHARLIEBOT_RELEASE_LOG_DIR:-$CHARLIEBOT_RELEASE_LOG_HOME}"
export CHARLIEBOT_HOME="$HOME_DIR" CHARLIEBOT_RELEASES_DIR="$RELEASES_DIR" CHARLIEBOT_LOG_DIR="$LOG_DIR" \
  CHARLIEBOT_RELEASE_LOG_DIR="$RELEASE_LOG_DIR"

POLL_S="${CHARLIEBOT_RELEASE_FOLLOW_POLL_S:-60}"
WAIT_BUDGET_S="${CHARLIEBOT_RELEASE_FOLLOW_WAIT_S:-1800}"
RENDER_WINDOW_S="${CHARLIEBOT_RELEASE_FOLLOW_RENDER_S:-300}"
LOAD_MAX="${CHARLIEBOT_RELEASE_FOLLOW_LOAD_MAX:-50}"
IO_MAX="${CHARLIEBOT_RELEASE_FOLLOW_IO_MAX:-25}"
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
SHIPPED=(rust/ scripts/systemd/ "${SERVED[@]/%//}" "${PROMPT_DIRS[@]/#/:(glob)}" "${EMBEDDED[@]}")
SHIPPED=("${SHIPPED[@]/%dev\/improve/dev\/improve/**/*.md}")
SHIPPED=("${SHIPPED[@]/%dev\/cron/dev\/cron/**/*.md}")

term_pending=0
trap 'term_pending=1' TERM INT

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
  say "$*${FOLLOW_LOG:+; log $FOLLOW_LOG}"
  exit "$code"
}
# one_line FILE: the file's last lines on one line, for a last output line.
one_line() { tail -n 3 "$1" | tr '\n' ' '; }

WORK=""
trap '[ -z "$WORK" ] || rm -rf -- "$WORK"' EXIT

# guarded ARGS...: runs the command in its own session and waits for it to end, so a SIGTERM sent to this program or
# its process group never stops a release or a switch.
guarded() {
  setsid "$@" 9>&- &
  local pid=$! rc=0
  wait "$pid"
  rc=$?
  while kill -0 "$pid" 2> /dev/null; do
    wait "$pid"
    rc=$?
  done
  return "$rc"
}

# pause SECONDS: a sleep that a trapped signal ends early.
pause() { sleep "$1" & wait $!; }

exit_on_term() {
  (( term_pending )) || return 0
  finish 0 "stopped by SIGTERM; live $(live_sha)${POST_TARGET:+, post-switch checks of $POST_TARGET not finished}"
}

# ---- the live release, the server and the runtime clone -------------------------------------------------------------

live_sha() {
  local link
  link=$(readlink -f "$RELEASES_DIR/current") && [ -d "$link" ] || { echo unknown; return 1; }
  basename "$link"
}

live_helper() { "$RELEASES_DIR/current/charliebot" switch-helper home-helper "$@"; }

# api PATH OUTFILE TIMEOUT_S: GET from the live server with the key; prints the HTTP status.
api() {
  curl -sS -m "$3" -o "$2" -w '%{http_code}' -H @<(printf 'Authorization: Bearer %s\n' "$(cat "$WORK/key")") \
    "http://127.0.0.1:$PORT$1" 2> /dev/null
}

server_answers() {
  [ "$(api /api/internal/version /dev/null 5)" = 200 ]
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

# green_commits: the commits of main whose CI and Integration both succeeded, one per line.
green_commits() {
  local ci integration
  ci=$(cd "$RUNTIME" && gh run list --workflow ci.yml --branch main --limit 100 \
    --json headSha,status,conclusion,event,createdAt) || return 1
  integration=$(cd "$RUNTIME" && gh run list --workflow integration.yml --branch main --limit 100 \
    --json headSha,status,conclusion,event,createdAt) || return 1
  jq -rn --argjson ci "$ci" --argjson integration "$integration" '
    def green: map(select((.event == "push" or .event == "workflow_dispatch") and .conclusion != "cancelled"))
      | group_by(.headSha)
      | map(sort_by(.createdAt) | last | select(.status == "completed" and .conclusion == "success") | .headSha);
    ($integration | green) as $i | ($ci | green)[] | select(. as $c | $i | index($c))'
}

# ships LIVE TARGET: some fix, feat or perf commit between them changes a shipped file.
ships() {
  local sha subject
  while IFS=$'\t' read -r sha subject; do
    [[ $subject =~ ^(fix|feat|perf)(\(|:|!) ]] || continue
    [ -z "$(git -C "$RUNTIME" diff --name-only --no-renames "$sha^" "$sha" -- "${SHIPPED[@]}")" ] || return 0
  done < <(git -C "$RUNTIME" log --format='%H%x09%s' "$1..$2")
  return 1
}

# release_checks SHA: 0 when scripts/release.sh's check gates would take SHA now, 1 when they would refuse it —
# red, unfinished or missing checks, or a ci.yml run-gate refusal — and 2 when a gh read failed, with READ_NAME
# naming the call. It judges the same runs the gates judge, without their waits: the ci.yml judged run of
# scripts/release/ci-run.sh (the newest push or manual run that is not cancelled, completed and concluded success,
# with a successful run whose release-build job concluded success) and the required check runs of
# scripts/release/required-checks.sh's judge_check_runs.
release_checks() {
  local sha=$1 runs id status conclusion green names check_runs workflow_runs verdict artifact=""
  READ_NAME=""
  runs=$(gh run list --repo "$REPO_SLUG" --workflow ci.yml --commit "$sha" --limit 20 \
    --json databaseId,event,headSha,status,conclusion \
    --jq '.[] | select((.event == "push" or .event == "workflow_dispatch") and .headSha == "'"$sha"'")
        | [.databaseId, .status, (.conclusion // "")] | @tsv') \
    || { READ_NAME="gh run list --commit $sha"; return 2; }
  local judged_id="" judged_status="" judged_conclusion=""
  # gh run list answers newest first; the judged run is the newest that is not cancelled.
  while IFS=$'\t' read -r id status conclusion; do
    [ -n "$id" ] || continue
    if [ -z "$judged_id" ] && [ "$conclusion" != "cancelled" ]; then
      judged_id=$id; judged_status=$status; judged_conclusion=$conclusion
    fi
  done <<< "$runs"
  if [ -z "$judged_id" ] || [ "$judged_status" != "completed" ] || [ "$judged_conclusion" != "success" ]; then
    return 1
  fi
  # The artifact run: the newest successful run whose release-build job concluded success.
  while IFS=$'\t' read -r id status conclusion; do
    [ "$conclusion" = "success" ] || continue
    green=$(gh run view "$id" --repo "$REPO_SLUG" --json jobs \
      --jq '[.jobs[] | select(.conclusion == "success") | .name] | index("release-build") != null') \
      || { READ_NAME="gh run view $id"; return 2; }
    if [ "$green" = true ]; then artifact=$id; break; fi
  done <<< "$runs"
  [ -n "$artifact" ] || return 1
  names=$(required_check_names "$sha") || return 1
  [ -n "$names" ] || return 1
  check_runs=$(gh api --paginate "repos/$REPO_SLUG/commits/$sha/check-runs?per_page=100" \
    --jq '.check_runs[] | [.name, .status, (.conclusion // ""), (.html_url // ""),
      (.check_suite.id | tostring)] | @tsv') \
    || { READ_NAME="gh api check-runs of $sha"; return 2; }
  workflow_runs=$(gh api --paginate "repos/$REPO_SLUG/actions/runs?head_sha=$sha&per_page=100" \
    --jq '.workflow_runs[] | [(.check_suite_id | tostring), .event, .status, (.conclusion // "")] | @tsv') \
    || { READ_NAME="gh api actions/runs of $sha"; return 2; }
  verdict=$(judge_check_runs "$names" "$check_runs" "$workflow_runs")
  [ -z "$verdict" ]
}

# select_target: sets TARGET (empty when none), WHY (the reason), READ_FAIL (the failing read, empty when the reads
# worked) and FATAL (a stop reason, empty when the pass may go on). The newest commit that passes release_checks
# decides: every older passing commit's range is a part of its range.
select_target() {
  TARGET=""; WHY=""; READ_FAIL=""; FATAL=""
  local live green sha
  git -C "$RUNTIME" fetch --quiet origin || { READ_FAIL="git fetch origin"; WHY="$READ_FAIL failed"; return; }
  live=$(live_sha) || { FATAL="no live release under $RELEASES_DIR"; WHY=$FATAL; return; }
  git -C "$RUNTIME" merge-base --is-ancestor "$live" origin/main 2> /dev/null \
    || { FATAL="live release $live is not on main"; WHY=$FATAL; return; }
  green=$(green_commits) || { READ_FAIL="gh run list"; WHY="gh could not read the check runs"; return; }
  WHY="no commit newer than $live passes the release checks and ships a fix, feat or perf change"
  while read -r sha; do
    grep -qx "$sha" <<< "$green" || continue
    release_checks "$sha"
    case $? in
      0) ;;
      2) READ_FAIL=$READ_NAME; WHY="gh could not read $READ_FAIL"; return ;;
      *) continue ;;
    esac
    if ships "$live" "$sha"; then
      TARGET=$sha
    else
      WHY="newest passing $sha brings no fix, feat or perf change a release ships"
    fi
    return
  done < <(git -C "$RUNTIME" rev-list "$live..origin/main")
}

# ---- wait conditions ------------------------------------------------------------------------------------------------

# host_holds: one line per host condition that holds a switch.
host_holds() {
  local load io opened closed log
  load=$(cut -d' ' -f2 /proc/loadavg)
  [ "${load%.*}" -lt "$LOAD_MAX" ] || echo "host busy: load $load"
  io=$(sed -nE 's/^some .*avg60=([0-9]+).*/\1/p' /proc/pressure/io)
  [ "${io:-0}" -lt "$IO_MAX" ] || echo "host busy: disk pressure $io"
  log="$LOG_DIR/server-latest.log"
  if [ -f "$log" ]; then
    opened=$(grep -ac ' talk_relay_opened' "$log")
    closed=$(grep -ac ' talk_relay_closed' "$log")
    [ "$opened" -le "$closed" ] || echo "a live voice conversation is open"
  fi
}

in_quiet_window() {
  local now
  now=$((10#$(date -u +%H%M)))
  [ "$now" -ge "$((10#$QUIET_START))" ] && [ "$now" -lt "$((10#$QUIET_END))" ]
}

installed() { [ -f "$RELEASES_DIR/$1/sha256sums.txt" ]; }

# switch_blocks TARGET: the refusals the target's own scan would give the switch.
switch_blocks() {
  local scan
  scan=$("$RELEASES_DIR/$1/charliebot" switch-helper home-helper scan "$HOME_DIR" "$RUNTIME" \
    "rust $(live_sha)" "$1") || return 1
  awk -F'\t' '$1 == "block" { print $2 }' <<< "$scan"
}

# ---- release and switch ---------------------------------------------------------------------------------------------

# make_checkout TARGET: a clean clone whose origin/main is TARGET, so the target's release.sh, which wants HEAD at
# origin/main, installs a target that is behind the tip.
make_checkout() {
  local dir="$WORK/checkout-$1"
  [ -d "$dir" ] && { echo "$dir"; return 0; }
  git clone --quiet --no-checkout "$RUNTIME" "$dir" \
    && git -C "$dir" remote set-url origin "$ORIGIN_URL" \
    && git -C "$dir" config remote.origin.fetch '+refs/heads/main:refs/remotes/origin/followed-main' \
    && git -C "$dir" fetch --quiet origin \
    && git -C "$dir" update-ref refs/remotes/origin/main "$1" \
    && git -C "$dir" checkout --quiet --detach "$1" \
    && echo "$dir"
}

# in_checkout DIR TIMEOUT_S SCRIPT ARGS...: runs the checkout's script.
in_checkout() {
  local dir=$1 limit=$2
  shift 2
  guarded bash -c 'cd "$1" && shift && exec timeout "$@"' _ "$dir" "$limit" "$@"
}

lock_held() { grep -q 'host release lock .* is held' "$1"; }

# install_release TARGET: 0 installed, 1 the host release lock is held.
install_release() {
  local dir out="$WORK/release.out" rc=0
  dir=$(make_checkout "$1") || finish 3 "cannot build a clean checkout of $1"
  say "installing release $1"
  in_checkout "$dir" "$RELEASE_TIMEOUT_S" scripts/release.sh "$1" > "$out" 2>&1 || rc=$?
  cat "$out" >> "$FOLLOW_LOG"
  [ "$rc" != 0 ] || return 0
  lock_held "$out" && return 1
  finish 3 "release.sh of $1 exited $rc: $(one_line "$out")"
}

# switch_to TARGET: 0 switched and POST_TARGET set, 1 the host release lock is held.
switch_to() {
  local dir out="$WORK/switch.out" rc=0 pending
  dir=$(make_checkout "$1") || finish 3 "cannot build a clean checkout of $1"
  say "switching the live server to $1"
  in_checkout "$dir" "$SWITCH_TIMEOUT_S" scripts/switch-server.sh rust "$1" > "$out" 2>&1 || rc=$?
  cat "$out" >> "$FOLLOW_LOG"
  SWITCH_LOG=$(sed -n 's/^switch log: //p' "$out" | head -n 1)
  case "$rc" in
    0 | 8) ;;
    4 | 5 | 6 | 7)
      finish 4 "the switch to $1 exited $rc: the new release serves and a check failed; switch log $SWITCH_LOG" ;;
    *)
      [ "$rc" = 1 ] && lock_held "$out" && return 1
      [ "$(live_sha)" != "$1" ] \
        || finish 4 "the switch to $1 exited $rc but $1 serves: $(one_line "$out")"
      finish 3 "the switch to $1 did not go live (exit $rc): $(one_line "$out")" ;;
  esac
  [ -f "$SWITCH_LOG" ] || finish 4 "the switch to $1 printed no switch log"
  POST_TARGET=$1
  POST_UNTIL=$(($(date +%s) + RENDER_WINDOW_S))
  if [ "$rc" = 8 ]; then
    pending=$(grep -o '/[^ ]*pending-judge\.txt' "$SWITCH_LOG" | head -n 1)
    say "switch to $1 complete; the live judge is pending: $pending"
  fi
}

# ---- post-switch checks ---------------------------------------------------------------------------------------------

# millis STAMP [-u]: epoch milliseconds of a log stamp; the switch log is in local time, the server log in UTC.
millis() { date ${2:-} -d "$1" +%s%3N; }

capture() {
  CHARLIEBOT_ACCESS_KEY="$(cat "$WORK/key")" LIVE_SHOT_FAIL_ON_PAGE_ERROR=1 \
    node "$1/scripts/live-shot.mjs" "http://127.0.0.1:$PORT" "$2" 1920 955 \
    "$WORK/shot.png" > "$WORK/shot.out" 2>&1
}

# check_switch: the checks that run once, right after the switch.
check_switch() {
  local dir="$WORK/checkout-$POST_TARGET" log stop first delta code line took sid
  log=$(readlink -f "$LOG_DIR/server-latest.log")
  stop=$(grep -a 'stopping the old server' "$SWITCH_LOG" | tail -n 1)
  first=$(grep -a -m 1 ' http_request ' "$log")
  [ -n "$stop" ] && [ -n "$first" ] \
    || finish 4 "cannot time the restart of the switch to $POST_TARGET; switch log $SWITCH_LOG"
  delta=$(($(millis "${first:0:23}" -u) - $(millis "${stop:0:23}")))
  [ "$delta" -ge 0 ] && [ "$delta" -le 15000 ] \
    || finish 4 "after the switch to $POST_TARGET the server was away ${delta} ms, over 15 s"
  code=$(api /api/sessions/ "$WORK/sessions.json" 30)
  line=$(grep -a -m 1 'method=GET path=/api/sessions/ status=200 ' "$log")
  took=$(sed -n 's/.* duration_ms=\([0-9]*\).*/\1/p' <<< "$line")
  [ "$code" = 200 ] && [ -n "$took" ] && [ "$took" -le 10000 ] \
    || finish 4 "after the switch to $POST_TARGET the session list took over 10 s or failed (HTTP $code, ${took:-?} ms)"
  sid=$(jq -r '.[0].id // empty' "$WORK/sessions.json")
  capture "$dir" / || finish 4 "no home page after the switch to $POST_TARGET: $(one_line "$WORK/shot.out")"
  [ -z "$sid" ] || capture "$dir" "/?session=$sid" \
    || finish 4 "the session page check failed after the switch to $POST_TARGET: $(one_line "$WORK/shot.out")"
  say "switch to $POST_TARGET: away ${delta} ms, session list ${took} ms, pages load"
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
REPO_SLUG=$(cd "$RUNTIME" && gh repo view --json nameWithOwner --jq .nameWithOwner 2>/dev/null) \
  || { echo "release-follow: cannot resolve the GitHub repository of $RUNTIME" >&2; exit 2; }

if [ "$DRY_RUN" = 1 ]; then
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
  if installed "$TARGET"; then holds+=$'\n'"$(switch_blocks "$TARGET")"; fi
  holds=$(grep . <<< "$holds" | paste -sd';' -)
  if [ -n "$holds" ]; then
    echo "would wait: $holds"
  elif installed "$TARGET"; then
    echo "would switch to $TARGET now"
  else
    echo "would install $TARGET, read its switch refusals, then switch"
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
until flock -n 9; do
  exit_on_term
  pause "$POLL_S"
done
WORK="$(mktemp -d "${TMPDIR:-/tmp}/charliebot-release-follow.XXXXXXXX")" || exit 2
live_helper access-key "$HOME_DIR" "$WORK/key" || finish 2 "cannot read the access key of $HOME_DIR"
say "started: min-gap $MIN_GAP_MIN min, runtime clone $RUNTIME, live $(live_sha)"

SWITCH_LOG=""
POST_UNTIL=0
CHECKED=0
WAITED=0
WAIT_LAST=0
WAIT_TARGET=""
READ_SINCE=0
LAST_NOTE=""
# note TEXT: says TEXT when it differs from the previous note.
note() {
  [ "$1" = "$LAST_NOTE" ] || say "$1"
  LAST_NOTE=$1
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
  if [ "$MIN_GAP_MIN" -gt 0 ]; then
    newest=$(find "$LOG_DIR" -maxdepth 1 -name 'switch_*.log' -printf '%f\n' | sort | tail -n 1)
    if [[ $newest =~ ^switch_([0-9]{8})_([0-9]{2})([0-9]{2})([0-9]{2})\.log$ ]]; then
      began=$(date -d "${BASH_REMATCH[1]} ${BASH_REMATCH[2]}:${BASH_REMATCH[3]}:${BASH_REMATCH[4]}" +%s)
      if [ $(($(date +%s) - began)) -lt $((MIN_GAP_MIN * 60)) ]; then
        note "waiting: the min-gap since $newest"
        pause "$POLL_S"
        continue
      fi
    fi
  fi
  now=$(date +%s)
  select_target
  if [ -n "$FATAL" ]; then
    finish 5 "$FATAL"
  fi
  if [ -n "$READ_FAIL" ]; then
    # One stretch of failing reads, counted from the first; a target already waiting keeps its count.
    [ "$READ_SINCE" != 0 ] || READ_SINCE=$now
    if [ $((now - READ_SINCE)) -ge "$WAIT_BUDGET_S" ]; then
      finish 5 "the read of $READ_FAIL kept failing for $((now - READ_SINCE)) s: $WHY"
    fi
    note "waiting: $WHY"
    pause "$POLL_S"
    continue
  fi
  READ_SINCE=0
  if [ -z "$TARGET" ]; then
    WAITED=0
    WAIT_LAST=0
    WAIT_TARGET=""
    note "waiting: $WHY"
    pause "$POLL_S"
    continue
  fi
  holds=$(host_holds)
  if installed "$TARGET"; then
    blocks=$(switch_blocks "$TARGET") || finish 3 "the scan of release $TARGET failed; the switch would be refused"
    holds+=$'\n'$blocks
  fi
  holds=$(grep . <<< "$holds" | paste -sd';' -)
  now=$(date +%s)
  [ "$TARGET" = "$WAIT_TARGET" ] || { WAITED=0; WAIT_TARGET=$TARGET; }
  [ "$WAIT_LAST" = 0 ] || WAITED=$((WAITED + now - WAIT_LAST))
  WAIT_LAST=0
  if in_quiet_window; then
    note "target $TARGET waits for the daily window"
    pause "$POLL_S"
    continue
  fi
  if [ -n "$holds" ]; then
    [ "$WAITED" -lt "$WAIT_BUDGET_S" ] \
      || finish 5 "target $TARGET waited $WAITED s: $holds; live $(live_sha)"
    WAIT_LAST=$now
    note "target $TARGET waits: $holds"
    pause "$POLL_S"
    continue
  fi
  server_answers || finish 4 "no server answered before the switch to $TARGET; live $(live_sha)"
  if ! installed "$TARGET"; then
    install_release "$TARGET" || { note "waiting: the host release lock is held"; pause "$POLL_S"; }
    continue
  fi
  if [ -n "$POST_TARGET" ]; then
    note "target $TARGET waits: the render-error window of $POST_TARGET"
    pause "$POLL_S"
    continue
  fi
  WAITED=0
  CHECKED=0
  switch_to "$TARGET" || { note "waiting: the host release lock is held"; pause "$POLL_S"; }
done
