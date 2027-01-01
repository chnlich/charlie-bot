#!/usr/bin/env bash
# The five ready actions of a release switch, run against one serving server and its home. Each action does what a
# person does and reads what that person sees:
#
#   voice   uploads a short spoken WAV to POST /api/voice/{session_id} with the host's default voice backend, and
#           requires a 200 with a non-empty transcript. It leaves no entry in the user's recordings list.
#   usage   opens /token-usage in headless Chrome through scripts/live-shot.mjs with LIVE_SHOT_FAIL_ON_PAGE_ERROR=1.
#   chat    types a message in the composer of its check session's page in headless Chrome, sends it, and reads the
#           session's web reply from the page's default view (scripts/switch/chat-check.mjs).
#   cron    creates a temporary prompt task for the first UTC minute at least 15 seconds away, lets it fire, and
#           requires its run to end success with an assistant message. The task, its prompt file and its session are
#           removed afterwards. A refused fire answers without a run, so the check judges the run, not the HTTP status.
#   wake    registers a trigger of a few seconds on an idle check session through POST /api/internal/schedule-trigger,
#           and requires a new run of that session, started from the trigger, to end success with an assistant message.
#
#   scripts/switch/ready-actions.sh --base URL --home DIR --key-file FILE --backend ID
#     [--voice-backend ID] [--voice-unrecorded] [--only ACTION] [--work DIR]
#   scripts/switch/ready-actions.sh --voice-offer --base URL --key-file FILE
#
# Each action but usage has one lasting session on the host, which later switches reopen (check-session.sh). A reopened
# session holds earlier switches' runs and replies, so an action counts only a run newer than those it found, and only
# what follows its own input: the chat message, the task's prompt name and the trigger's message each carry a mark of
# this use. The voice action reads the answer to its own upload.
#
# The five actions run side by side, each with its own bound and retried once. --only ACTION runs one of them, so an
# action can be tried alone. A bound leaves a busy host several times the action's quiet-host time,
# so a loaded machine does not fail a good release; the scheduled task's bound also covers the wait for the next
# minute. A failed action is named with the server's own words. Exit 0 when all actions pass (a skipped voice action
# passes), 1 when an action failed after its retry, 2 on a usage error. The switch calls this file after the probe
# turn and the delegation check; a failure switches back.
#
# The voice action is skipped when --voice-backend is empty, and the reason is logged: a host that never set voice up
# must still pass the other four. When the switch recorded that the old server offered a backend, the new server must
# offer that same backend and transcribe with it, so a release that drops the host's voice backend fails.
# --voice-unrecorded says the old server's offer went unrecorded because its page did not answer: the action then
# uses whatever backend the new server offers, and is skipped with the reason only when that is none.
#
# --voice-offer reads the serving server's page and prints the voice backend id its menu offers, the configured default
# first. Nothing on the page means the server offers no voice backend; the switch records that before the old server
# stops. A page that does not answer fails the read.
#
# --key-file holds the access key on its first line, and the key reaches curl through a header file, so it stays out of
# argv. jq reads the JSON answers. --work is the directory for the actions' files (default: a fresh temporary
# directory, removed at exit).
#
# Environment: CHARLIEBOT_SWITCH_VOICE_WAIT_S, _USAGE_WAIT_S, _CHAT_WAIT_S, _CRON_WAIT_S and _WAKE_WAIT_S replace the
# 90 s, 90 s, 150 s, 240 s and 150 s bounds of the actions; CHARLIEBOT_SWITCH_ACTIONS_CLEANUP_WAIT_S replaces the 30 s
# cleanup bound. LIVE_SHOT_CHROME names the headless Chrome, as it does for scripts/live-shot.mjs.
#
# Cleanup follows scripts/switch/cleanup.sh: it runs after the verdict, never changes it, and names each leftover in a
# warning and in $WORK/actions-leftovers, which the switch's final line reads. A killed check leaves a cron task with a
# date in its cron, so a leftover cannot repeat within the year.
set -uo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# The lasting sessions the actions reopen.
. "$SCRIPT_DIR/check-session.sh"
TREE_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
# fixtures/voice-check.txt names the clip's generator and sentence.
VOICE_FIXTURE="$SCRIPT_DIR/fixtures/voice-check.wav"
VOICE_WAIT_S="${CHARLIEBOT_SWITCH_VOICE_WAIT_S:-90}"
USAGE_WAIT_S="${CHARLIEBOT_SWITCH_USAGE_WAIT_S:-90}"
CHAT_WAIT_S="${CHARLIEBOT_SWITCH_CHAT_WAIT_S:-150}"
CRON_WAIT_S="${CHARLIEBOT_SWITCH_CRON_WAIT_S:-240}"
WAKE_WAIT_S="${CHARLIEBOT_SWITCH_WAKE_WAIT_S:-150}"
CLEANUP_WAIT_S="${CHARLIEBOT_SWITCH_ACTIONS_CLEANUP_WAIT_S:-30}"

usage() {
  echo "usage: ready-actions.sh --base URL --home DIR --key-file FILE --backend ID" \
    "[--voice-backend ID] [--voice-unrecorded] [--only ACTION] [--work DIR]" >&2
  echo "       ready-actions.sh --voice-offer --base URL --key-file FILE" >&2
  exit 2
}

log() { printf '%s ready-actions: %s\n' "$(date '+%Y-%m-%d %H:%M:%S.%3N')" "$*"; }

now_us() { echo "${EPOCHREALTIME/[.,]/}"; }

# timeout_words: the action and the host's load averages, which a timeout's log line names.
timeout_words() {
  printf 'action=%s loadavg=%s' "${ACTION_NAME:-action}" "$(cut -d' ' -f1-3 /proc/loadavg)"
}

# remaining_s END: the whole seconds left before END, at least 1.
remaining_s() {
  local remaining=$(( $1 - $(now_us) ))
  [ "$remaining" -gt 0 ] || remaining=0
  echo $(( (remaining + 999999) / 1000000 ))
}

# check_deadline_ms: the epoch milliseconds by which a node check ends itself with its reason, 1.5 s before END, where
# the outer `timeout` kills it. The time is absolute, so a late start of node or Chrome does not move it.
check_deadline_ms() { echo $(( END / 1000 - 1500 )); }

BASE=""
HOME_DIR=""
KEY_FILE=""
BACKEND=""
VOICE_BACKEND=""
VOICE_UNRECORDED=0
WORK=""
WORK_OWNED=0
VOICE_OFFER=0
ONLY=""
while [ $# -gt 0 ]; do
  case "$1" in
    --base) [ $# -ge 2 ] || usage; BASE=$2; shift 2 ;;
    --home) [ $# -ge 2 ] || usage; HOME_DIR=$2; shift 2 ;;
    --key-file) [ $# -ge 2 ] || usage; KEY_FILE=$2; shift 2 ;;
    --backend) [ $# -ge 2 ] || usage; BACKEND=$2; shift 2 ;;
    --voice-backend) [ $# -ge 2 ] || usage; VOICE_BACKEND=$2; shift 2 ;;
    --voice-unrecorded) VOICE_UNRECORDED=1; shift ;;
    --only) [ $# -ge 2 ] || usage; ONLY=$2; shift 2 ;;
    --work) [ $# -ge 2 ] || usage; WORK=$2; shift 2 ;;
    --voice-offer) VOICE_OFFER=1; shift ;;
    *) usage ;;
  esac
done
[ -n "$BASE" ] && [ -n "$KEY_FILE" ] || usage
[ -f "$KEY_FILE" ] || { log "the key file does not exist: $KEY_FILE"; exit 2; }
KEY=$(<"$KEY_FILE")
[ -n "$KEY" ] || { log "the key file holds no key: $KEY_FILE"; exit 2; }
command -v jq > /dev/null || { log "jq does not resolve on PATH"; exit 2; }
if [ -z "$WORK" ]; then
  WORK=$(mktemp -d /dev/shm/charliebot-ready.XXXXXXXX)
  WORK_OWNED=1
fi
mkdir -p "$WORK" || { log "cannot create the work directory $WORK"; exit 2; }
# The header file holds the access key, so it is in memory whatever the work directory is on.
KEY_HOLD=$(mktemp -d /dev/shm/charliebot-key.XXXXXXXX) || { log "cannot make a directory in /dev/shm"; exit 2; }
trap 'rm -rf "$KEY_HOLD"; [ "$WORK_OWNED" = 0 ] || rm -rf "$WORK"' EXIT
AUTH_HEADER="$KEY_HOLD/auth-header"
(umask 077; printf 'Authorization: Bearer %s\n' "$KEY" > "$AUTH_HEADER") || {
  log "cannot write the access-key header"
  exit 2
}
ACT_WORK="$WORK/offer"
mkdir -p "$ACT_WORK"
API_STATUS=""
API_ERROR=""

# api METHOD PATH [BODY] [TIMEOUT_S]: the answer lands in $ACT_WORK/body, its HTTP status in API_STATUS. The timeout is
# the action's own when TIMEOUT_S is empty. The key reaches curl through the header file, so it stays out of argv. A
# request that used its whole bound is a timeout, and its error names the action and the host's load like the bounds'
# own lines do.
api() {
  local method=$1 path=$2 body=${3-} timeout_s=${4:-15} rc
  local args=(-sS -m "$timeout_s" -X "$method" -H @"$AUTH_HEADER" -o "$ACT_WORK/body" -w '%{http_code}')
  if [ -n "$body" ]; then
    args+=(-H 'Content-Type: application/json' --data-binary "$body")
  fi
  API_STATUS=$(curl "${args[@]}" "$BASE$path" 2>"$ACT_WORK/curl-error")
  rc=$?
  API_ERROR=$(<"$ACT_WORK/curl-error")
  API_ERROR=${API_ERROR#*) }
  if [ "$rc" = 28 ]; then
    API_ERROR="${API_ERROR:+$API_ERROR; }the bound passed, $(timeout_words)"
  fi
}

# api_until END METHOD PATH [BODY]: api with the seconds left before END as its timeout. With no time left it sends no
# request and answers 000.
api_until() {
  local end=$1 method=$2 path=$3 body=${4-} remaining
  remaining=$(remaining_s "$end")
  if [ "$remaining" -le 0 ]; then
    API_STATUS=000
    API_ERROR="the action's time ran out ($(timeout_words))"
    return 0
  fi
  api "$method" "$path" "$body" "$remaining"
}

# json_field NAME: a top-level field of the answer in $ACT_WORK/body, as text; empty when it is null.
json_field() {
  jq -r --arg name "$1" 'if .[$name] == null then "" else (.[$name] | tostring) end' "$ACT_WORK/body"
}

# answer_words: the server's answer for a log line, with the body's first 300 bytes.
answer_words() {
  local body
  body=$(head -c 300 "$ACT_WORK/body" 2> /dev/null | tr '\n' ' ')
  if [ "$API_STATUS" = 000 ]; then
    printf 'no answer (%s)' "${API_ERROR:-curl failed}"
  else
    printf '%s %s' "$API_STATUS" "${body:-(empty body)}"
  fi
}

# json_quote TEXT: TEXT as one JSON string literal.
json_quote() {
  local text=${1//\\/\\\\}
  printf '"%s"' "${text//\"/\\\"}"
}

# open_session KIND: the action's lasting session into SESSION, reopened or created, with its count of earlier uses in
# SESSION_USES, this use's mark in MARK and its newest earlier run in PRIOR_RUN. A kept session that the server does
# not reopen (it is missing, refused, or already open) or that does not list its runs is left, and a new one is made.
open_session() {
  MARK="$(check_mark)"
  PRIOR_RUN=""
  SESSION_USES=0
  check_session_take "$HOME_DIR" "$1" "$BACKEND"
  if [ -n "$TAKEN_SESSION" ]; then
    api_until "$END" POST "/api/sessions/$TAKEN_SESSION/unarchive"
    if [ "$API_STATUS" = 200 ] && grep -Fq "\"$TAKEN_SESSION\"" "$ACT_WORK/body"; then
      SESSION=$TAKEN_SESSION
      if read_newest_run; then
        PRIOR_RUN=$RUN_ID
        SESSION_USES=$TAKEN_USES
        return 0
      fi
    fi
    log "the kept session $TAKEN_SESSION did not reopen ($(answer_words)); creating a new one"
  fi
  create_session "switch $1"
}

# create_session NAME: a check session, on the probe backend and with its status checks off, so its turn ends after
# its reply. Sets SESSION.
create_session() {
  local body
  body="{\"name\":$(json_quote "$1"),\"backend\":$(json_quote "$BACKEND"),\"status_checks\":false}"
  api_until "$END" POST /api/sessions/ "$body"
  [ "$API_STATUS" = 200 ] || {
    log "creating a session answered $(answer_words)"
    return 1
  }
  SESSION=$(json_field id) || return 1
  [ -n "$SESSION" ] || {
    log "the created session has no id"
    return 1
  }
}

# read_newest_run: the session's newest run into RUN_ID and RUN_STATE; both empty while it has none but PRIOR_RUN.
read_newest_run() {
  api_until "$END" GET "/api/sessions/$SESSION/runs?order=desc&limit=1"
  [ "$API_STATUS" = 200 ] || {
    log "listing the runs answered $(answer_words)"
    return 1
  }
  IFS=$'\t' read -r RUN_ID RUN_STATE < <(jq -r '.items[0] // {} | "\(.id // "")\t\(.state // "")"' "$ACT_WORK/body") \
    || { RUN_ID=""; RUN_STATE=""; return 1; }
  if [ -n "$PRIOR_RUN" ] && [ "$RUN_ID" = "$PRIOR_RUN" ]; then
    RUN_ID=""
    RUN_STATE=""
  fi
}

# read_outputs TEXT: the assistant messages in the session's bootstrap that follow the input holding TEXT, into
# OUTPUTS. Older inputs' answers do not count.
read_outputs() {
  api_until "$END" GET "/api/sessions/$SESSION/bootstrap"
  [ "$API_STATUS" = 200 ] || {
    log "the bootstrap answered $(answer_words)"
    return 1
  }
  OUTPUTS=$(jq -r --arg text "$1" '[.messages[]?] as $all'\
' | ([$all | to_entries[] | select(.value.content // "" | tostring | contains($text)) | .key] | first) as $at'\
' | if $at == null then 0 else ([$all[$at + 1:][] | select(.role == "assistant")] | length)'\
' + (if (.pending_draft.role // "") == "assistant" then 1 else 0 end) end' "$ACT_WORK/body") || return 1
}

# run_terminal STATE: the run has ended.
run_terminal() {
  case "$1" in
    success | failed | interrupted | stopped) return 0 ;;
    *) return 1 ;;
  esac
}

# session_words SESSION: the last assistant_error or refused-fire line the session recorded, with its whitespace
# collapsed. Empty when it holds none.
session_words() {
  local events="$HOME_DIR/sessions/$1/data/chat_events.jsonl" line
  [ -f "$events" ] || return 0
  while IFS= read -r line; do
    case "$line" in
      *assistant_error* | *"did not run"*)
        printf '%s\n' "$line" | tr -s '[:space:]' ' '
        return 0
        ;;
    esac
  done < <(tac "$events")
}

# wait_run_success TEXT: waits until the session's newest run ends success with an assistant message after the input
# holding TEXT. A run that ends otherwise fails with the session's own error words; a wait that runs out fails with the
# bound.
wait_run_success() {
  local text=$1
  while :; do
    [ "$(now_us)" -lt "$END" ] || {
      log "no run ended success within ${ACTION_BOUND_S}s ($(timeout_words))"
      return 1
    }
    read_newest_run || return 1
    if [ -n "$RUN_ID" ]; then
      if [ "$RUN_STATE" = success ]; then
        read_outputs "$text" || return 1
        [ "$OUTPUTS" -gt 0 ] || {
          log "run $RUN_ID ended success with no assistant message"
          return 1
        }
        log "run $RUN_ID ended success with $OUTPUTS assistant message(s)"
        return 0
      fi
      if run_terminal "$RUN_STATE"; then
        log "run $RUN_ID ended $RUN_STATE: $(session_words "$SESSION")"
        return 1
      fi
    fi
    sleep 0.5
  done
}

# wait_turn_end: waits, until END at the latest, for the session's newest run to end. It fails no action: cleanup stops
# a run that is still open, and a stopped turn marks its session unread. It returns 1 when the run did not end, so that
# session is not kept.
wait_turn_end() {
  while [ "$(now_us)" -lt "$END" ]; do
    read_newest_run || return 1
    [ -n "$RUN_ID" ] || return 0
    ! run_terminal "$RUN_STATE" || return 0
    sleep 0.5
  done
  return 1
}

# cancel_runs END: stops each run of SESSION that has not ended, and returns once none is left or END passes.
cancel_runs() {
  local end=$1 run_id state
  api_until "$end" GET "/api/sessions/$SESSION/runs?limit=500"
  [ "$API_STATUS" = 200 ] || return 1
  while read -r run_id state; do
    [ -n "$run_id" ] || continue
    run_terminal "$state" && continue
    api_until "$end" POST "/api/sessions/$SESSION/runs/$run_id/cancel" \
      "{\"request_id\":\"switch-actions-stop:$run_id\"}"
    [ "$API_STATUS" = 200 ] || return 1
  done < <(jq -r '.items[]? | "\(.id)\t\(.state)"' "$ACT_WORK/body")
}

# cleanup_left STEP SESSION: records a cleanup leftover and logs the warning, as scripts/switch/cleanup.sh does.
cleanup_left() {
  local step=$1 session=$2
  printf '%s (%s)\n' "$session" "$step" >> "$WORK/actions-leftovers"
  log "WARNING: action cleanup left over: the $step of session $session did not finish after retrying" \
    "for ${CLEANUP_WAIT_S}s; to archive the session, run: charliebot session archive $session"
}

# cleanup_session SESSION: stops the session's open runs and archives it, retrying until the cleanup bound passes.
cleanup_session() {
  local session=$1 end
  SESSION=$session
  end=$(( $(now_us) + CLEANUP_WAIT_S * 1000000 ))
  while :; do
    cancel_runs "$end" || true
    api_until "$end" POST "/api/sessions/$session/archive" \
      "{\"request_id\":\"switch-actions-archive:$session:$MARK\"}"
    case "$API_STATUS" in
      200 | 404) return 0 ;;
      409 | 000) ;;
      *) break ;;
    esac
    [ "$(now_us)" -lt "$end" ] || break
    sleep 1
  done
  cleanup_left archive "$session"
  return 1
}

# close_session KIND SESSION PASSED: archives the session. A passed action's archived session is kept for the next
# switch.
close_session() {
  cleanup_session "$2" || return 0
  [ "$3" != 1 ] || check_session_keep "$HOME_DIR" "$1" "$BACKEND" "$2" "$SESSION_USES"
}

# cleanup_cron_task NAME PROMPT: removes the task file through the API and the prompt file from the work directory.
cleanup_cron_task() {
  local name=$1 prompt=$2 end
  end=$(( $(now_us) + CLEANUP_WAIT_S * 1000000 ))
  api_until "$end" DELETE "/api/cron/tasks/$name"
  [ "$API_STATUS" = 200 ] || {
    printf 'cron task %s (%s)\n' "$name" "$HOME_DIR/config.d/cron.d/$name.yaml" >> "$WORK/actions-leftovers"
    log "WARNING: action cleanup left over: the cron task $name did not delete ($(answer_words));" \
      "remove $HOME_DIR/config.d/cron.d/$name.yaml"
  }
  rm -f -- "$prompt"
}

# fetch_page: the server's root page into $ACT_WORK/body. The page carries the voice menu the person sees.
fetch_page() {
  if [ -n "${END:-}" ]; then
    api_until "$END" GET /
  else
    api GET /
  fi
  [ "$API_STATUS" = 200 ] || {
    log "reading the server's page answered $(answer_words)"
    return 1
  }
}

# voice_ids: the backend ids the page's VOICE_BACKENDS list offers, one per line.
voice_ids() {
  sed -n '/const VOICE_BACKENDS = \[/,/^ *\];/p' "$ACT_WORK/body" \
    | sed -n 's/.*{id: "\([^"]*\)".*/\1/p'
}

# voice_default: the page's VOICE_DEFAULT_BACKEND value, or empty.
voice_default() {
  sed -n 's/.*const VOICE_DEFAULT_BACKEND = "\([^"]*\)".*/\1/p' "$ACT_WORK/body" | head -n 1
}

# voice_offer: the backend id the serving server offers, the configured default first; empty when it offers none.
voice_offer() {
  local ids default first
  fetch_page || return 1
  ids=$(voice_ids)
  [ -n "$ids" ] || return 0
  default=$(voice_default)
  if [ -n "$default" ] && grep -Fxq "$default" <<<"$ids"; then
    printf '%s\n' "$default"
    return 0
  fi
  first=$(head -n 1 <<<"$ids")
  printf '%s\n' "$first"
}

if [ "$VOICE_OFFER" = 1 ]; then
  ACTION_NAME=voice-offer
  voice_offer
  exit $?
fi
[ -n "$HOME_DIR" ] && [ -n "$BACKEND" ] || usage
[ -d "$HOME_DIR" ] || { log "the home is not a directory: $HOME_DIR"; exit 2; }
[ -f "$VOICE_FIXTURE" ] || { log "the voice fixture is missing: $VOICE_FIXTURE"; exit 2; }
case "$ONLY" in
  "" | voice | usage | chat | cron | wake) ;;
  *) usage ;;
esac

# random_hex: four random bytes as eight lowercase hex characters, the run id's shape.
random_hex() { od -An -N4 -tx1 /dev/urandom | tr -d '[:space:]'; }

# action_voice: upload the spoken sample with the backend the old server offered, require a transcript, and leave no
# entry in the recordings list. With --voice-unrecorded the old server's offer was never read, so the action uses
# whatever backend the new server offers and skips only when that is none.
action_voice() {
  local session run_id ids text dir file timeout_s timed CURL_RC offered
  END=$(( $(now_us) + ACTION_BOUND_S * 1000000 ))
  if [ -z "$VOICE_BACKEND" ]; then
    if [ "$VOICE_UNRECORDED" != 1 ]; then
      log "skipped: the old server offered no voice backend, so this host never set voice up"
      return 0
    fi
    offered=$(voice_offer) || return 1
    if [ -z "$offered" ]; then
      log "skipped: the old server's offer went unrecorded and the new server offers no voice backend"
      return 0
    fi
    VOICE_BACKEND=$offered
    log "the old server's offer went unrecorded; using the new server's voice backend $VOICE_BACKEND"
  fi
  fetch_page || return 1
  ids=$(voice_ids)
  if ! grep -Fxq "$VOICE_BACKEND" <<<"$ids"; then
    log "the new server does not offer voice backend $VOICE_BACKEND (it offers: ${ids:-none})"
    return 1
  fi
  open_session voice || return 1
  session=$SESSION
  run_id=$(random_hex)
  timeout_s=$(remaining_s "$END")
  [ "$timeout_s" -gt 0 ] || {
    log "session=$session the action's time ran out before the upload ($(timeout_words))"
    close_session voice "$session" 0
    return 1
  }
  API_STATUS=$(curl -sS -m "$timeout_s" -H @"$AUTH_HEADER" \
    -F "audio=@$VOICE_FIXTURE;type=audio/wav" -F "run_id=$run_id" -F "backend=$VOICE_BACKEND" \
    -o "$ACT_WORK/body" -w '%{http_code}' "$BASE/api/voice/$session" 2>"$ACT_WORK/curl-error")
  CURL_RC=$?
  API_ERROR=$(<"$ACT_WORK/curl-error")
  # The server stores the audio before it transcribes, so a failed upload leaves a recording too.
  dir="$HOME_DIR/sessions/$session/voice"
  for file in "$dir"/*_"$run_id".*; do
    [ -e "$file" ] || continue
    rm -f -- "$file"
  done
  rmdir "$dir" 2> /dev/null || true
  [ "$API_STATUS" = 200 ] || {
    timed=
    [ "$CURL_RC" = 28 ] && timed="; the bound passed, $(timeout_words)"
    log "session=$session the upload answered $(answer_words)$timed"
    close_session voice "$session" 0
    return 1
  }
  text=$(json_field text) || { close_session voice "$session" 0; return 1; }
  [ -n "$text" ] || {
    log "session=$session the upload answered 200 with an empty transcript"
    close_session voice "$session" 0
    return 1
  }
  log "session=$session transcribed: ${text:0:120}"
  api_until "$END" GET "/api/voice/recordings?limit=200"
  [ "$API_STATUS" = 200 ] || {
    log "session=$session listing the recordings answered $(answer_words)"
    close_session voice "$session" 0
    return 1
  }
  if jq -r '.recordings[]?.stem // empty' "$ACT_WORK/body" | grep -Fq "_$run_id"; then
    log "session=$session the run $run_id still appears in the recordings list"
    close_session voice "$session" 0
    return 1
  fi
  close_session voice "$session" 1
  return 0
}

# action_usage: open the usage page in headless Chrome, with the page-error check on.
action_usage() {
  local width height rc
  END=$(( $(now_us) + ACTION_BOUND_S * 1000000 ))
  read -r width height < <(sed -n 's/.*"width": *\([0-9][0-9]*\), *"height": *\([0-9][0-9]*\).*/\1 \2/p' \
    "$TREE_ROOT/dev/window-sizes.json" | head -n 1)
  [ -n "${width:-}" ] && [ -n "${height:-}" ] || {
    log "dev/window-sizes.json names no window size"
    return 1
  }
  local timeout_s timed
  timeout_s=$(remaining_s "$END")
  [ "$timeout_s" -gt 0 ] || {
    log "the action's time ran out before the page opened ($(timeout_words))"
    return 1
  }
  CHARLIEBOT_ACCESS_KEY="$KEY" LIVE_SHOT_FAIL_ON_PAGE_ERROR=1 \
    timeout "$timeout_s" node "$SCRIPT_DIR/../live-shot.mjs" "$BASE" /token-usage \
    "$width" "$height" "$ACT_WORK/token-usage.png" "$(check_deadline_ms)" > "$ACT_WORK/out" 2>&1
  rc=$?
  [ "$rc" = 0 ] || {
    timed=
    [ "$rc" = 124 ] && timed="; the bound passed, $(timeout_words)"
    log "opening /token-usage failed (exit $rc)$timed: $(tail -n 3 "$ACT_WORK/out" | tr '\n' ' ')"
    return 1
  }
  log "the usage page rendered at ${width}x${height}: $(tail -n 1 "$ACT_WORK/out")"
}

# action_chat: type in the composer of a check session's page and read the session's web reply from the page.
action_chat() {
  local session rc timeout_s timed keep=1 message="Post the single word HELLO as your web reply (charliebot web reply), then end your turn."\
" This checks the chat page."
  END=$(( $(now_us) + ACTION_BOUND_S * 1000000 ))
  open_session chat || return 1
  session=$SESSION
  message+=" (switch check $MARK)"
  timeout_s=$(remaining_s "$END")
  [ "$timeout_s" -gt 0 ] || {
    log "session=$session the action's time ran out before the page opened ($(timeout_words))"
    close_session chat "$session" 0
    return 1
  }
  CHARLIEBOT_ACCESS_KEY="$KEY" \
    timeout "$timeout_s" node "$SCRIPT_DIR/chat-check.mjs" "$BASE" "$session" "$message" "$MARK" \
    "$ACT_WORK/chat.json" "$(check_deadline_ms)" > "$ACT_WORK/out" 2>&1
  rc=$?
  if [ "$rc" != 0 ]; then
    timed=
    [ "$rc" = 124 ] && timed="; the bound passed, $(timeout_words)"
    log "session=$session the chat page did not show the web reply (exit $rc)$timed:" \
      "$(tail -n 3 "$ACT_WORK/out" | tr '\n' ' ')"
    close_session chat "$session" 0
    return 1
  fi
  log "session=$session $(tail -n 1 "$ACT_WORK/out")"
  # The reply shows while the turn still runs.
  wait_turn_end || keep=0
  close_session chat "$session" "$keep"
  return 0
}

# action_cron: compute the schedule in UTC and request UTC so neither the host nor the instance sets the clock.
# Allow at least 15 seconds for creation because missing the scheduled minute would delay the task by a year.
action_cron() {
  local name prompt session cron body rc now_s left delta cron_at
  END=$(( $(now_us) + ACTION_BOUND_S * 1000000 ))
  name="switch-check-$(random_hex)"
  prompt="$ACT_WORK/$name.md"
  printf '%s\n' "This is the switch's scheduled-task check $name. Reply with the single word HELLO." > "$prompt"
  open_session cron || return 1
  session=$SESSION
  now_s=$(date +%s)
  left=$(( 60 - now_s % 60 ))
  delta=60
  [ "$left" -lt 15 ] && delta=120
  cron_at=$(( now_s + delta ))
  cron=$(TZ=UTC date -d "@$cron_at" '+%M %H %d %m')
  read -r minute hour day month <<<"$cron"
  cron="$((10#$minute)) $((10#$hour)) $((10#$day)) $((10#$month)) *"
  body="{\"name\":$(json_quote "$name"),\"cron\":$(json_quote "$cron"),\"prompt_file\":$(json_quote "$prompt")"\
",\"session_id\":$(json_quote "$session"),\"mode\":\"master\",\"timezone\":\"UTC\"}"
  api_until "$END" POST /api/cron/tasks "$body"
  if [ "$API_STATUS" != 200 ]; then
    log "session=$session creating the scheduled task answered $(answer_words)"
    rm -f -- "$prompt"
    close_session cron "$session" 0
    return 1
  fi
  log "session=$session created task $name for cron '$cron' in UTC"
  wait_run_success "$name"
  rc=$?
  if [ "$rc" != 0 ]; then
    log "session=$session the scheduled task did not run: $(session_words "$session")"
  else
    # The run's input is the task's prompt: a run that ended success without it is another input's run.
    if ! grep -Fq "$name" "$ACT_WORK/body"; then
      log "session=$session the run's session does not hold the task's prompt $name"
      rc=1
    fi
  fi
  cleanup_cron_task "$name" "$prompt"
  close_session cron "$session" $(( rc == 0 ))
  return "$rc"
}

# action_wake: register a trigger of a few seconds on an idle check session, and wait for the run it starts.
action_wake() {
  local session trigger_id rc marker message end
  END=$(( $(now_us) + ACTION_BOUND_S * 1000000 ))
  open_session wake || return 1
  session=$SESSION
  marker="switch-wake-check-$(random_hex)"
  # The woken model reads only this message: without a stated end it looks for work and outlives the bound.
  message="This is a release switch's check, $marker. Your whole task is to reply with the single word HELLO, then end"\
" your turn. No command, file, page, status or web reply is needed."
  api_until "$END" POST /api/internal/schedule-trigger \
    "{\"session_id\":$(json_quote "$session"),\"delay_seconds\":3,\"message\":$(json_quote "$message")}"
  [ "$API_STATUS" = 200 ] || {
    log "session=$session registering the trigger answered $(answer_words)"
    close_session wake "$session" 0
    return 1
  }
  trigger_id=$(json_field trigger_id) || { close_session wake "$session" 0; return 1; }
  log "session=$session registered trigger $trigger_id"
  RUN_ID=""
  RUN_STATE=""
  wait_run_success "$marker"
  rc=$?
  if [ "$rc" = 0 ] && ! grep -Fq "$marker" "$ACT_WORK/body"; then
    log "session=$session the run's session does not hold the trigger's message"
    rc=1
  fi
  if [ "$rc" != 0 ]; then
    if [ -z "$RUN_ID" ]; then
      log "session=$session the trigger did not wake the session: $(session_words "$session")"
    elif ! run_terminal "$RUN_STATE"; then
      log "session=$session the trigger's run $RUN_ID started and did not end in time (state $RUN_STATE)"
    fi
  fi
  end=$(( $(now_us) + CLEANUP_WAIT_S * 1000000 ))
  api_until "$end" POST "/api/internal/triggers/$session/$trigger_id/cancel"
  case "$API_STATUS" in
    200 | 409) ;;
    *) log "session=$session cancelling the trigger answered $(answer_words)" ;;
  esac
  close_session wake "$session" $(( rc == 0 ))
  return "$rc"
}

# run_action NAME FUNC BOUND: one action in the background, retried once, with its verdict in $WORK/NAME/verdict.
run_action() {
  local name=$1 func=$2 bound=$3
  (
    ACT_WORK="$WORK/$name"
    mkdir -p "$ACT_WORK"
    ACTION_BOUND_S=$bound
    ACTION_NAME=$name
    local start attempt=1
    start=$(now_us)
    while :; do
      if "$func"; then
        printf 'pass %s\n' "$(( ($(now_us) - start) / 1000000 ))" > "$ACT_WORK/verdict"
        exit 0
      fi
      if [ "$attempt" -ge 2 ]; then
        printf 'fail %s\n' "$(( ($(now_us) - start) / 1000000 ))" > "$ACT_WORK/verdict"
        exit 1
      fi
      log "action=$name failed on attempt $attempt; retrying it once"
      attempt=$((attempt + 1))
    done
  ) > "$WORK/$name.log" 2>&1
}

# wait_action NAME: waits for the action's verdict and prints its log and its verdict line.
wait_action() {
  local name=$1 verdict elapsed
  wait "$2"
  read -r verdict elapsed < "$WORK/$name/verdict" 2> /dev/null || {
    verdict=fail
    elapsed=0
  }
  sed 's/^/  /' "$WORK/$name.log"
  printf 'action=%s verdict=%s time=%ss\n' "$name" "$verdict" "$elapsed"
  ACTIONS_TIME+=" $name=$elapsed"
  [ "$verdict" = pass ] || ACTIONS_FAILED+=" $name"
}

ACTIONS_TIME=""
ACTIONS_FAILED=""
TOTAL_START=$(now_us)
pids=()
names=()
for spec in "voice action_voice $VOICE_WAIT_S" "usage action_usage $USAGE_WAIT_S" \
  "chat action_chat $CHAT_WAIT_S" "cron action_cron $CRON_WAIT_S" "wake action_wake $WAKE_WAIT_S"; do
  read -r name func bound <<<"$spec"
  [ -z "$ONLY" ] || [ "$ONLY" = "$name" ] || continue
  run_action "$name" "$func" "$bound" &
  names+=("$name")
  pids+=("$!")
done
for index in "${!names[@]}"; do
  wait_action "${names[$index]}" "${pids[$index]}"
done
TOTAL=$(( ($(now_us) - TOTAL_START) / 1000000 ))
printf 'ready-actions: total=%ss times:%s\n' "$TOTAL" "$ACTIONS_TIME"
if [ -n "$ACTIONS_FAILED" ]; then
  printf 'ready-actions: FAIL:%s\n' "$ACTIONS_FAILED"
  exit 1
fi
printf 'ready-actions: PASS\n'
