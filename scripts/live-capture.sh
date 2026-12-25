#!/usr/bin/env bash
# The live capture stage: capture the live page of each `View:` trailer that a commit in OLD..NEW carries, at every
# window size, then have the `judge` backend check each commit's screenshots. A `View (not-found):` trailer is neither
# captured nor judged: its commit is recorded `not-visible`. The release switch runs this stage once its new release
# serves, and a rerun runs it against the server that runs now. The stage stops, starts and moves nothing, so the
# server keeps serving while it runs.
#
#   scripts/live-capture.sh [--release DIR] [--name NAME] <old commit> <new commit>
#
# --release names the release directory whose `charliebot` answers the window sizes, the view checks and the judge
# (default: the release `current` names). --name names the directory under CHARLIEBOT_LOG_DIR/live-screenshots that
# holds the captures (default: rerun_<time>). The port comes from `charliebot switch-helper home-helper config`, and the
# access key from `charliebot switch-helper home-helper access-key`, which writes it to a private file this stage reads
# and removes. The captures reach that server on 127.0.0.1.
#
# Each commit fails on its own. A View line the live server does not resolve, a capture that fails (live-shot.mjs
# names the failed page, such as the access-key login page), or a verdict other than `shows` fails that commit with a
# reason. A `View (not-found):` line whose session the live server does not know fails its commit `not-visible`, with
# a reason that names the session. A commit whose captures all pass is judged even when another commit failed. A failed
# commit gets no verdict.
# The stage prints one line per failed commit with its reason, and exits 7 when any commit failed. It exits 0 when
# every commit with a View line passed, and 2 on a usage error. It exits 1 when it cannot start, such as a missing
# release or config. A capture that fails leaves no PNG; a failed commit's passing sizes stay on disk as captures only.
#
# A restart during the stage: a later switch holds no lock against this stage, so it can restart the server under it.
# The stage runs again, against the server that then answers, each resolve, capture and judge call during which the
# server was replaced, and waits up to CHARLIEBOT_SWITCH_READY_WAIT_S (15 min) for it to answer. Each stage writes to its
# own STAGE_DIR, so two stages share no file.
#
# The judge belongs to a live run. A stage whose run has ended (CHARLIEBOT_RUN_TOKEN names that run, and the live server
# refuses the token) still captures each View at each size, but judges nothing and records no `not-visible` verdict.
# It writes PENDING_FILE in STAGE_DIR: the command that a live run runs to finish the stage. The waking run runs
# `bash -c "$(cat <STAGE_DIR>/pending-judge.txt)"`, which captures again and judges with the server as it answers then,
# writes each verdict and removes the file. The stage exits 8 when that judge is the only open step, and 7 when a commit
# also failed, as above.
#
# Each commit's captures and judge files stay in STAGE_DIR/<short sha>/: the PNG of each view at each size, `task.md`,
# `answer.txt`, `judge.stderr` and `events.ndjson`. A commit whose diff is over DIFF_INLINE_MAX_BYTES also keeps
# `commit.diff`, which the judge reads in place of a diff inside `task.md`.

set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="${CHARLIEBOT_REPO_ROOT:-$SCRIPT_DIR/..}"
REPO_ROOT="$(cd "$REPO_ROOT" && pwd)"
. "$SCRIPT_DIR/home-paths.sh"
HOME_DIR="${CHARLIEBOT_HOME:-$HOME/.charliebot}"
RELEASES_DIR="${CHARLIEBOT_RELEASES_DIR:-$CHARLIEBOT_RELEASES_HOME}"
LOG_DIR="${CHARLIEBOT_LOG_DIR:-$CHARLIEBOT_SERVER_LOG_HOME}"

# The record a stage whose run has ended leaves in STAGE_DIR: the command that a live run runs to judge its captures.
PENDING_FILE=pending-judge.txt
# The largest diff, in bytes, that `task.md` carries itself: the judge refuses a prompt that is too long.
DIFF_INLINE_MAX_BYTES=200000
# The detail the live server gives a run token whose run has ended (`RUN_IDENTITY_UNKNOWN_DETAIL`, run_identity.rs).
RUN_ENDED_DETAIL="run token does not reference an active run"

usage() {
  echo "usage: live-capture.sh [--release DIR] [--name NAME] <old commit> <new commit>" >&2
  exit 2
}
log() { echo "$(date '+%Y-%m-%d %H:%M:%S.%3N') live-capture: $*"; }
die() {
  log "cannot start: $*"
  exit 1
}

# The failures, one `<short sha><TAB><reason>` each, in the order they happened, and the short shas that failed.
FAILURES=()
FAILED_SHORTS=""
# 1 once the run that started the stage has ended: the judge then waits for a live run (PENDING_FILE).
JUDGE_PENDING=0
# 1 when the server answered as the capture calls began; empty otherwise.
SERVER_AT_START=""

# fail_commit SHORT REASON: the commit fails with REASON. Its other captures and verdicts stay in place.
fail_commit() {
  FAILURES+=("$1"$'\t'"$2")
  FAILED_SHORTS+=" $1"
}

# commit_failed SHORT: whether a step has failed for the commit.
commit_failed() {
  [[ " $FAILED_SHORTS " == *" $1 "* ]]
}

# server_instance: what tells one server from the next: the launch log it writes and the processes on the port.
server_instance() {
  printf '%s %s' "$(readlink "$LOG_DIR/server-latest.log" 2> /dev/null)" \
    "$(ss -Hltnp "sport = :$PORT" 2> /dev/null | grep -o 'pid=[0-9]*' | sort -u | tr '\n' ' ')"
}

server_answers() {
  curl -sf -m 5 -o /dev/null -H @<(printf 'Authorization: Bearer %s\n' "$KEY") \
    "http://127.0.0.1:$PORT/api/internal/version"
}

# wait_for_server: returns once the server answers, or at the bound, where the call that follows reports the failure.
wait_for_server() {
  local end=$((SECONDS + ${CHARLIEBOT_SWITCH_READY_WAIT_S:-900}))
  [ -n "$SERVER_AT_START" ] || return 0
  until server_answers || [ "$SECONDS" -ge "$end" ]; do
    sleep 1
  done
}

# across_restarts OUT COMMAND...: runs COMMAND with its output in OUT, and runs it again when the server was replaced
# while it ran, or COMMAND failed with the server no longer answering. It returns COMMAND's status; the third run stands.
# A stage whose server did not answer at its start (SERVER_AT_START empty) runs COMMAND once.
across_restarts() {
  local out=$1 attempt before rc
  shift
  for attempt in 1 2 3; do
    before="$(server_instance)"
    "$@" > "$out" 2>&1
    rc=$?
    [ "$attempt" -lt 3 ] && [ -n "$SERVER_AT_START" ] || break
    [ "$(server_instance)" != "$before" ] || { [ "$rc" -ne 0 ] && ! server_answers; } || break
    log "the server restarted during a call; running it again"
    wait_for_server
  done
  return "$rc"
}

resolve_view() {
  env -u CHARLIEBOT_RUN_TOKEN CHARLIEBOT_HOME="$HOME_DIR" "$BIN" screenshots resolve "$1"
}

# shoot VIEW WIDTH HEIGHT PATH: one PNG; only the errors reach the caller.
shoot() {
  env -u CHARLIEBOT_RUN_TOKEN CHARLIEBOT_ACCESS_KEY="$KEY" node "$SCRIPT_DIR/live-shot.mjs" \
    "http://127.0.0.1:$PORT" "$@" > /dev/null
}

# commit_view_lines SHA: each non-empty View trailer of commit SHA as written and trimmed, one per line:
# `View: <value>`, or `View (not-found): <value>` for a session the live server must not know. The value is the path
# and query, starting with `/`, of a page on the CharlieBot server.
commit_view_lines() {
  local message views view
  message="$(git -C "$REPO_ROOT" log -1 --format=%B "$1")" || return 1
  views="$(printf '%s\n' "$message" \
    | sed -n -E 's/^(View( \(not-found\))?:)[[:space:]]*(.*[^[:space:]])[[:space:]]*$/\1 \3/p')" || return 1
  while IFS= read -r view; do
    [ -n "$view" ] || continue
    printf '%s\n' "$view"
  done <<< "$views"
}

# not_found_view LINE: whether a View line carries the `View (not-found):` marker.
not_found_view() {
  [[ "$1" == "View (not-found):"* ]]
}

# commits_with_views OLD NEW: the full sha of each commit in OLD..NEW that carries a View trailer, oldest first.
commits_with_views() {
  local shas sha views
  shas="$(git -C "$REPO_ROOT" rev-list --reverse "$1..$2")" || return 1
  for sha in $shas; do
    views="$(commit_view_lines "$sha")" || return 1
    if [ -n "$views" ]; then
      printf '%s\n' "$sha"
    fi
  done
}

# view_slug VIEW: the view path as a file name, with up to 80 safe characters plus an 8-hex-char SHA-256 suffix of the
# full view string so two views sharing their first 80 characters never overwrite each other's PNGs.
view_slug() {
  local prefix hash
  prefix="$(printf '%s' "$1" | sed 's/[^A-Za-z0-9._-]/_/g' | cut -c1-80)"
  hash="$(printf '%s' "$1" | sha256sum | cut -c1-8)"
  printf '%s-%s' "$prefix" "$hash"
}

# capture_commit SHORT LINES: the PNG of each `View:` line's value at each window size, from the server on 127.0.0.1. A
# View line the live server does not resolve as its marker says is refused before any picture of it is taken. A
# `View (not-found):` line gets no picture, since the live server does not know its session. A capture that fails
# leaves no PNG. The access key authenticates the resolve and the page load. Neither one carries CHARLIEBOT_RUN_TOKEN,
# because the run may have ended. The resolve still names its session, so a page that the server keeps for the user,
# such as `/slack-auto-reply`, answers it 403, and `screenshots resolve` takes that as a page that exists. The page load
# is a browser's: it names no session, and it reads without writing to the server.
capture_commit() {
  local short=$1 lines=$2 line view resolved size width height dir path err
  dir="$STAGE_DIR/$short"
  mkdir -p "$dir" || die "cannot create $dir"
  rm -f "$dir/task.md" "$dir/commit.diff" "$dir/answer.txt" "$dir/judge.stderr" "$dir/events.ndjson"
  while IFS= read -r line; do
    [ -n "$line" ] || continue
    view=${line#*: }
    if ! across_restarts "$dir/call.out" resolve_view "$line"; then
      resolved="$(<"$dir/call.out")"
      resolved="${resolved//$'\n'/ }"
      log "live screenshot: commit $short: $resolved"
      fail_commit "$short" "$resolved"
      continue
    fi
    if not_found_view "$line"; then
      continue
    fi
    for size in $SIZES; do
      width=${size%x*}
      height=${size#*x}
      path="$dir/$(view_slug "$view")-${width}x${height}.png"
      rm -f "$path"
      if across_restarts "$dir/call.out" shoot "$view" "$width" "$height" "$path"; then
        log "live screenshot: $path commit $short view $view size $width×$height"
      else
        err="$(<"$dir/call.out")"
        err="${err//$'\n'/ }"
        log "live screenshot: commit $short view $view size $width×$height: ${err:-exit status non-zero}"
        fail_commit "$short" "view $view size $width×$height: ${err:-exit status non-zero}"
      fi
    done
  done <<< "$lines"
  rm -f "$dir/call.out"
}

# write_live_view_task PROMPT SHA SHORT DIR VIEWS SIZES: write `task.md` inside DIR for the `judge` call, carrying the
# prompt, commit message, first-parent diff stat and full diff, and each View with its PNG filenames. A diff over
# DIFF_INLINE_MAX_BYTES stays whole in `commit.diff` inside DIR, and `task.md` names that file in place of the diff.
write_live_view_task() {
  local prompt=$1 sha=$2 short=$3 dir=$4 views=$5 sizes=$6
  local message diff_stat diff_bytes diff_section view size
  message="$(git -C "$REPO_ROOT" log -1 --format=%B "$sha")" || return 1
  if git -C "$REPO_ROOT" rev-parse --verify -q "${sha}~1" > /dev/null 2>&1; then
    diff_stat="$(git -C "$REPO_ROOT" diff --stat "${sha}~1..${sha}")" || return 1
    git -C "$REPO_ROOT" diff "${sha}~1..${sha}" > "$dir/commit.diff" || return 1
  else
    diff_stat="$(git -C "$REPO_ROOT" diff-tree --root --stat --no-commit-id "$sha")" || return 1
    git -C "$REPO_ROOT" diff-tree --root -p --no-commit-id "$sha" > "$dir/commit.diff" || return 1
  fi
  diff_bytes="$(wc -c < "$dir/commit.diff")" || return 1
  if [ "$diff_bytes" -le "$DIFF_INLINE_MAX_BYTES" ]; then
    diff_section="$(cat "$dir/commit.diff")" || return 1
    diff_section='```diff'$'\n'"$diff_section"$'\n''```'
    rm "$dir/commit.diff" || return 1
  else
    diff_section="The diff is $diff_bytes bytes, too large for this task file."
    diff_section+=" \`commit.diff\` in this directory holds all of it."
  fi
  {
    printf '%s\n\n' "$prompt"
    printf '## Commit %s\n\n' "$short"
    printf '### Message\n```\n%s\n```\n\n' "$message"
    printf '### Changed paths\n```\n%s\n```\n\n' "$diff_stat"
    printf '### Diff of the commit\n%s\n\n' "$diff_section"
    printf '### View lines and screenshots\n'
    while IFS= read -r view; do
      [ -n "$view" ] || continue
      printf -- '- View: %s\n' "$view"
      for size in $sizes; do
        printf '  - %s\n' "$(view_slug "$view")-${size}.png"
      done
    done <<< "$views"
  } > "$dir/task.md" || return 1
}

# check_live_view_verdicts SHORT VIEWS ANSWER_FILE: parse one `VERDICT <view> <shows|not-visible|broken> <reason>` line
# per View (allowing leading text before `VERDICT ` on the same line) and log `live view check: commit <short> view ...`
# for every View. Each View that lacks a verdict, duplicates one, carries an unrecognized word, or reports `not-visible`
# or `broken` fails the commit. It returns 1 when any View failed.
check_live_view_verdicts() {
  local short=$1 views=$2 answer_file=$3
  local parsed_lines=() line payload p_view p_verdict p_reason
  while IFS= read -r line || [ -n "$line" ]; do
    line="${line%$'\r'}"
    case "$line" in
      *VERDICT\ *)
        payload="${line#*VERDICT }"
        read -r p_view p_verdict p_reason <<< "$payload"
        parsed_lines+=("$p_view"$'\t'"$p_verdict"$'\t'"$p_reason")
        ;;
    esac
  done < "$answer_file"

  local failed=0 view entry match_count verdict reason
  while IFS= read -r view; do
    [ -n "$view" ] || continue
    match_count=0
    verdict=""
    reason=""
    if [ "${#parsed_lines[@]}" -gt 0 ]; then
      for entry in "${parsed_lines[@]}"; do
        IFS=$'\t' read -r p_view p_verdict p_reason <<< "$entry"
        if [ "$p_view" = "$view" ]; then
          match_count=$((match_count + 1))
          verdict="$p_verdict"
          reason="$p_reason"
        fi
      done
    fi
    if [ "$match_count" -eq 0 ]; then
      log "live view check: commit $short view $view missing verdict"
      fail_commit "$short" "view $view missing verdict"
      failed=1
      continue
    fi
    if [ "$match_count" -gt 1 ]; then
      log "live view check: commit $short view $view multiple verdicts ($match_count)"
      fail_commit "$short" "view $view multiple verdicts ($match_count)"
      failed=1
      continue
    fi
    case "$verdict" in
      shows)
        log "live view check: commit $short view $view shows: ${reason:-no reason given}"
        ;;
      not-visible|broken)
        log "live view check: commit $short view $view $verdict: ${reason:-no reason given}"
        fail_commit "$short" "view $view $verdict: ${reason:-no reason given}"
        failed=1
        ;;
      *)
        log "live view check: commit $short view $view unrecognized verdict '${verdict:-none}':" \
          "${reason:-no reason given}"
        fail_commit "$short" "view $view unrecognized verdict '${verdict:-none}'"
        failed=1
        ;;
    esac
  done <<< "$views"
  [ "$failed" -eq 0 ]
}

# record_not_visible SHORT LINE: the commit fails `not-visible` on its `View (not-found):` LINE. The changed state opens
# only for a session the live server does not know, so no capture of the server shows it and no judge reads it.
record_not_visible() {
  local short=$1 view reason
  view="${2#*: }"
  reason="the session in $view is not on the live server, so no live capture shows the change;"
  reason+=" the session that wrote it looks at the live page or names its browser test"
  log "live view check: commit $short view $view not-visible: $reason"
  fail_commit "$short" "view $view not-visible: $reason"
}

# run_judge DIR: one judge call on DIR's task.md, from DIR, with the home's access key in place of a run token.
run_judge() {
  (cd "$1" && unset CHARLIEBOT_RUN_TOKEN \
    && CHARLIEBOT_HOME="$HOME_DIR" "$BIN" backend run --call judge \
      --task-file "$1/task.md" > "$1/answer.txt" 2> "$1/judge.stderr")
}

# judge_commit SHA SHORT LINES: each `View (not-found):` line of the commit is recorded `not-visible`. The `judge`
# backend then checks the commit's `View:` screenshots, with the caller's run token unset so the home's access key
# authenticates the run; a commit with no `View:` line is not judged. A judge failure or a verdict that fails the commit
# is recorded. The judge reads each `View:` line's value, without its prefix.
judge_commit() {
  local sha=$1 short=$2 lines=$3 dir err line views=""
  dir="$STAGE_DIR/$short"
  while IFS= read -r line; do
    [ -n "$line" ] || continue
    if not_found_view "$line"; then
      record_not_visible "$short" "$line"
      continue
    fi
    views+="${line#*: }"$'\n'
  done <<< "$lines"
  [ -n "$views" ] || return 0
  if ! write_live_view_task "$PROMPT" "$sha" "$short" "$dir" "$views" "$SIZES"; then
    log "live view check: commit $short: failed to write task file in $dir"
    fail_commit "$short" "cannot write its task file in $dir"
    return
  fi
  if ! across_restarts /dev/null run_judge "$dir"; then
    err="$(cat "$dir/judge.stderr" "$dir/answer.txt" 2> /dev/null | tr '\n' ' ' \
      | sed 's/[[:space:]]\+/ /g; s/[[:space:]]*$//')"
    log "live view check: commit $short: judge failed: ${err:-exit status non-zero}"
    fail_commit "$short" "judge failed: ${err:-exit status non-zero}"
    return
  fi
  check_live_view_verdicts "$short" "$views" "$dir/answer.txt"
}

# run_ended: whether the live server refuses CHARLIEBOT_RUN_TOKEN because its run has ended. The judge's first call,
# `backend resolve`, is the call that names the refusal, so the probe makes that call with the token the judge would
# send. Any other failure is left to the judge, which reports it. Without a run token there is no run to end.
run_ended() {
  local answer
  [ -n "${CHARLIEBOT_RUN_TOKEN:-}" ] || return 1
  answer="$(CHARLIEBOT_HOME="$HOME_DIR" "$BIN" backend resolve --call judge 2>&1)" && return 1
  [[ "$answer" == *"$RUN_ENDED_DETAIL"* ]]
}

# write_pending_judge: the record of a stage whose run has ended, PENDING_FILE in STAGE_DIR. Its one command runs this
# stage over the same commits from a live run, with that run's token; the stage logs the command for the waking run.
# The command names the runtime clone's copy of this script, not SCRIPT_DIR: a switch runs from an export of the
# target's scripts that the switch removes when it exits, while the clone keeps the target commit's script.
write_pending_judge() {
  local words=() command pending="$STAGE_DIR/$PENDING_FILE"
  words=(env "CHARLIEBOT_HOME=$HOME_DIR" "CHARLIEBOT_LOG_DIR=$LOG_DIR" "CHARLIEBOT_REPO_ROOT=$REPO_ROOT"
    "$REPO_ROOT/scripts/live-capture.sh" --release "$RELEASE_DIR" --name "$NAME" "$OLD_SHA" "$NEW_SHA")
  printf -v command '%q ' "${words[@]}"
  command="${command% }"
  {
    printf '# The live judge of this stage is pending: the run that started it has ended, and the server refuses it.\n'
    printf '# Run the command below from a live run. It captures again, judges each commit and removes this file.\n'
    printf '%s\n' "$command"
  } > "$pending" || die "cannot write $pending"
  log "live capture stage: the waking run runs this command, recorded in $pending: $command"
}

# The capture stage's flow. A sourced copy (the switch tests source this file for its functions) stops here.
if [ "${BASH_SOURCE[0]}" != "$0" ]; then
  return 0
fi

RELEASE_DIR=""
NAME=""
while [ $# -gt 0 ]; do
  case "$1" in
    --release) [ $# -ge 2 ] || usage; RELEASE_DIR=$2; shift 2 ;;
    --name) [ $# -ge 2 ] || usage; NAME=$2; shift 2 ;;
    *) break ;;
  esac
done
[ $# -eq 2 ] || usage
[ -z "$NAME" ] || [[ "$NAME" =~ ^[A-Za-z0-9._-]+$ ]] || usage

if [ -z "$RELEASE_DIR" ]; then
  [ -L "$RELEASES_DIR/current" ] || die "no release named current in $RELEASES_DIR"
  RELEASE_DIR="$(readlink -f "$RELEASES_DIR/current")"
fi
BIN="$RELEASE_DIR/charliebot"
[ -x "$BIN" ] || die "no charliebot binary in $RELEASE_DIR"

OLD_SHA="$(git -C "$REPO_ROOT" rev-parse --verify -q "$1^{commit}")" || die "$1 is not a commit in $REPO_ROOT"
NEW_SHA="$(git -C "$REPO_ROOT" rev-parse --verify -q "$2^{commit}")" || die "$2 is not a commit in $REPO_ROOT"

SIZES="$("$BIN" screenshots sizes)" || die "$BIN screenshots sizes failed"
[ -n "$NAME" ] || NAME="rerun_$(date +%Y%m%d_%H%M%S)"
STAGE_DIR="$LOG_DIR/live-screenshots/$NAME"

COMMIT_LIST="$(commits_with_views "$OLD_SHA" "$NEW_SHA")" || die "cannot list the commits of $OLD_SHA..$NEW_SHA"
COMMITS=()
while IFS= read -r sha; do
  [ -n "$sha" ] || continue
  COMMITS+=("$sha")
done <<< "$COMMIT_LIST"
if [ "${#COMMITS[@]}" -eq 0 ]; then
  log "no View trailer in $OLD_SHA..$NEW_SHA; nothing to capture"
  exit 0
fi
# The port and the key are read only once a commit has a capture to make, so a stage with nothing to capture runs on a
# release that predates the access-key read.
PORT="$("$BIN" switch-helper home-helper config "$HOME_DIR")" \
  || die "cannot read $HOME_DIR/config.yaml"
[[ "$PORT" =~ ^[0-9]+$ ]] || die "no port in $HOME_DIR/config.yaml"
KEY_DIR="$(mktemp -d)" || die "cannot make a temporary directory for the access key"
trap 'rm -rf "$KEY_DIR"' EXIT
"$BIN" switch-helper home-helper access-key "$HOME_DIR" "$KEY_DIR/access-key" \
  || die "cannot read the access key in $HOME_DIR/credentials.yaml"
IFS= read -r KEY < "$KEY_DIR/access-key" || die "cannot read $KEY_DIR/access-key"
rm -rf "$KEY_DIR"
PROMPT="$(git -C "$REPO_ROOT" show "$NEW_SHA:prompts/live_view_check.md")" \
  || die "cannot read $NEW_SHA:prompts/live_view_check.md"

SERVER_AT_START=""
if server_answers; then SERVER_AT_START=1; fi
for sha in "${COMMITS[@]}"; do
  view_lines="$(commit_view_lines "$sha")" || die "cannot read View trailers from $sha"
  capture_commit "$(git -C "$REPO_ROOT" rev-parse --short "$sha")" "$view_lines"
done
wait_for_server
if run_ended; then
  log "live view check: the live server refuses the run token, so its run has ended; the judge waits for a live run"
  write_pending_judge
  JUDGE_PENDING=1
else
  rm -f "$STAGE_DIR/$PENDING_FILE"
  for sha in "${COMMITS[@]}"; do
    short="$(git -C "$REPO_ROOT" rev-parse --short "$sha")"
    if commit_failed "$short"; then
      log "live view check: commit $short not judged: a capture failed"
      continue
    fi
    judge_commit "$sha" "$short" "$(commit_view_lines "$sha")"
  done
fi

if [ "${#FAILURES[@]}" -eq 0 ]; then
  if [ "$JUDGE_PENDING" = 1 ]; then
    log "live capture stage: judge pending a live run: captures of ${#COMMITS[@]} View commit(s) are in $STAGE_DIR"
    exit 8
  fi
  log "live capture stage: every View commit passed (${#COMMITS[@]} commit(s)); captures in $STAGE_DIR"
  exit 0
fi
for entry in "${FAILURES[@]}"; do
  IFS=$'\t' read -r short reason <<< "$entry"
  log "live capture stage: commit $short failed: $reason"
done
failed_count="$(printf '%s\n' $FAILED_SHORTS | sort -u | wc -l)"
log "live capture stage: $failed_count of ${#COMMITS[@]} View commit(s) failed; the others keep their" \
  "captures in $STAGE_DIR"
exit 7
