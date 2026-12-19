#!/usr/bin/env bash
# One perf serve side, run as a serve trial's command under dev/improve/trial-side.sh.
#
#   perf-side.sh [--code-block-transient] [--preload-pair] [--only-row NAME] <label>
#
# The trial's shared mock home is $IMPROVE_MOCK_HOME, the home that the trial seeds from; `mock-home` comes from PATH.
# The trial's <server binary>, named to trial-side.sh --serve, chooses the server that the side measures.
#
# --only-row NAME  measures and reports only the row NAME: one page's sample kind, one of chat-cold, chat-warm,
#                  chat-repeat, events-cold, events-warm, events-repeat, home-cold, home-warm and home-repeat. The side
#                  captures only that page and runs only that kind's loads, and it skips the server-side measures. An
#                  unknown NAME exits 2 and lists the rows; the side never runs every row in its place.
# --code-block-transient  adds each page load's code-block record to its sample in pageloads-<label>.json, as
#                  code_block_transient (dev/improve/perf.md, M4). Both sides of a pair pass it or both omit it. Without
#                  it the page loads run as they did before the switch existed, and the record is absent.
#                  The flag and --only-row may come in either order.
# --preload-pair  measures one repeat row (a NAME ending in -repeat, with --only-row) twice in one run: a preload-on
#                  leg and a preload-off leg, with the same kit, tree, binary, profile procedure and rep count. The side
#                  runs a setup dry run before it takes the bench lock (trial-side.sh): a failed dry run exits before
#                  the lock. The off leg turns navigation preload off in the page, on the harness side only; the served
#                  code is the same in both legs. Each rep records the service worker shell's storage at navigation
#                  start, the prime-to-repeat time, the document status and bytes, and whether they reconcile. A rep
#                  that fails a check withholds the row's value: neither leg gives one; the output names the rep, and
#                  the side exits 1. The per-rep records and the cache listing go to pageloads-<label>.json. Without the
#                  switch the output and the behavior stay as they were.
#                  Usage: perf-side.sh --preload-pair --only-row chat-repeat <label>
#
# Without --only-row the side runs every row. The side runs these steps and stops at the first failure:
#   1. the session directories that the side reads, each under $IMPROVE_MOCK_HOME (SESSION and PREWARM_SESSIONS, and
#      CODE_BLOCK_SESSION for the chat rows under --code-block-transient), then
#      the mock-home check on that home;
#   2. the prewarm: the chat documents of two other sessions, and the events tail of the measured session, so both sides
#      see the same compressed bodies;
#   3. the request order of the chat page, the events viewer and the home page, captured in a browser on the trial
#      directly ($IMPROVE_KIT_DIR/dev/improve/page-load/capture-requests.mjs); --only-row captures its page alone;
#   4. the side starts the bench's shaping relay ($IMPROVE_KIT_DIR/dev/poor-network/relay.mjs) as a startup check, and
#      the page loads use the in-process link (startLink, browser-load.mjs): 10 cold, 5 warm-up and 10 warm loads, and
#      10 repeat-visit loads per page, in the captured order ($IMPROVE_KIT_DIR/dev/improve/page-load/pageloads.mjs),
#      whose rows carry IMPROVE_KIT_REVISION; --only-row runs that row's kind only. The relay then stops: SIGTERM, and
#      SIGKILL after 10 s (IMPROVE_RELAY_STOP_GRACE_S), with a SIDE line when SIGKILL was needed;
#   5. the server-side medians of the three pages and the GET routes, and the 200-request workload with the CPU
#      and procfs memory reads (measure-server.mjs); --only-row skips this step.
set -uo pipefail

# The rows that --only-row names. pageloads.mjs names the same rows and refuses any other.
ROW_NAMES=(chat-cold chat-warm chat-repeat events-cold events-warm events-repeat home-cold home-warm home-repeat)

die() {
  local code=$1
  shift
  printf 'perf-side: %s\n' "$*" >&2
  exit "$code"
}

only_row=
enable_code_block_transient=0
preload_pair=0
labels=()
while (($#)); do
  case $1 in
    --code-block-transient) enable_code_block_transient=1; shift ;;
    --preload-pair) preload_pair=1; shift ;;
    --only-row) only_row=${2:?--only-row needs a value}; shift 2 ;;
    -*) die 2 "unknown argument: $1" ;;
    *) labels+=("$1"); shift ;;
  esac
done
# The flags are read wherever they stand: a flag after the label is not dropped, so the side never runs every row
# because a row name was given after the label.
((${#labels[@]} == 1)) \
  || die 2 "perf-side.sh takes one label: perf-side.sh [--code-block-transient] [--only-row NAME] <label>"
LABEL=${labels[0]}

if [[ -n $only_row ]]; then
  [[ " ${ROW_NAMES[*]} " == *" $only_row "* ]] \
    || die 2 "--only-row $only_row is not a row; the rows are: ${ROW_NAMES[*]}"
fi
# The preload pair compares the two legs of one repeat row: it refuses any other row, and a run without --only-row.
if ((preload_pair)); then
  [[ $only_row == *-repeat ]] \
    || die 2 "--preload-pair needs --only-row with a repeat row (chat-repeat, events-repeat or home-repeat)"
fi
row_page=${only_row%%-*}

OUT=${IMPROVE_SIDE_OUTPUT:?perf-side.sh needs IMPROVE_SIDE_OUTPUT, which trial-side.sh sets}
: "${IMPROVE_KIT_REVISION:?perf-side.sh needs IMPROVE_KIT_REVISION, which the round exports}"
# pageloads.mjs writes this revision into each row and refuses the run without it.
export IMPROVE_KIT_REVISION
: "${IMPROVE_MOCK_HOME:?perf-side.sh needs IMPROVE_MOCK_HOME, the shared mock home: the round sets it, and the serve launch passes it as --seed-home}"
HOME_DIR=$IMPROVE_MOCK_HOME
SESSION=e91a5f74-1023-40cf-97a1-f40f876b9402
PREWARM_SESSIONS=(4ace9ae5-65e1-4d5b-bdc9-ddc939f2f3ed 36da2e84-870d-4de0-89e9-ae43e40eb67a)
# The code-block session: the chat rows of a --code-block-transient run open it, because the chat page's For you view
# has no code block. The seed copy ~/improve/perf/seed-copies/20261215-codeblock holds it, with 3 highlighted blocks.
CODE_BLOCK_SESSION=c0deb10c-5e1d-4f2a-9a3b-7d0c0de11215
ENCODING='gzip, deflate, br, zstd'
# The seconds the shaping relay has to exit after SIGTERM before stop_relay sends SIGKILL.
RELAY_STOP_GRACE_S=${IMPROVE_RELAY_STOP_GRACE_S:-10}
AUTH_NAME=${CHARLIEBOT_SERVE_AUTH_HEADER%%:*}
AUTH_VALUE=${CHARLIEBOT_SERVE_AUTH_HEADER#*:}
AUTH_VALUE=${AUTH_VALUE#"${AUTH_VALUE%%[![:space:]]*}"}

# Each session directory that the side reads must exist under the home. The check runs before the sampler starts and
# before the mock-home check, the first step that reads the home.
for session in "$SESSION" "${PREWARM_SESSIONS[@]}"; do
  [ -d "$HOME_DIR/$session" ] \
    || { echo "SIDE FAIL: the mock home lacks session directory $HOME_DIR/$session"; exit 1; }
done
CHAT_SESSION=$SESSION
if ((enable_code_block_transient)); then
  CHAT_SESSION=$CODE_BLOCK_SESSION
  [ -d "$HOME_DIR/$CHAT_SESSION" ] \
    || { echo "SIDE FAIL: the mock home lacks the code-block session directory $HOME_DIR/$CHAT_SESSION," \
      "which the chat rows open; copy it from the seed copy ~/improve/perf/seed-copies/20261215-codeblock"; exit 1; }
fi

# Host contention: every five seconds, the time, the load average and each serve trial on the host, so a side that
# shared the host with another direction's trial shows it in its own output. The sampler ends with this side.
SIDE_PID=$$
( while kill -0 "$SIDE_PID" 2>/dev/null; do
    printf '%s load=%s\n' "$(date -u +%FT%TZ)" "$(cut -d' ' -f1-3 /proc/loadavg)"
    ps -eo pid,etime,args | grep '[t]rial.sh --serve' | cut -c1-200 | sed 's/^/  /'
    sleep 5
  done ) >"$OUT/host-contention-$LABEL.txt" 2>&1 &

mock-home check "$HOME_DIR" "$CHARLIEBOT_SERVE_URL" \
  || { echo "SIDE FAIL: mock-home check on $HOME_DIR"; exit 1; }
echo "SIDE mock-home check PASS home=$HOME_DIR label=$LABEL"

for session in "${PREWARM_SESSIONS[@]}"; do
  curl -s -o /dev/null -w "SIDE prewarm document session=$session status=%{http_code} wire_bytes=%{size_download}\n" \
    -H "$AUTH_NAME: $AUTH_VALUE" -H "Accept-Encoding: $ENCODING" "$CHARLIEBOT_SERVE_URL/?session=$session" \
    || { echo "SIDE FAIL: prewarm $session"; exit 1; }
done
curl -s -o /dev/null -w "SIDE prewarm events_tail status=%{http_code} wire_bytes=%{size_download}\n" \
  -H "$AUTH_NAME: $AUTH_VALUE" -H "Accept-Encoding: $ENCODING" \
  "$CHARLIEBOT_SERVE_URL/api/sessions/$SESSION/events.jsonl?tail=200" \
  || { echo "SIDE FAIL: prewarm events tail"; exit 1; }

capture() {
  local page=$1 view=$2 count
  node "$IMPROVE_KIT_DIR/dev/improve/page-load/capture-requests.mjs" "$CHARLIEBOT_SERVE_URL" "$view" \
    "$OUT/requests-$LABEL-$page.json" 2>"$OUT/capture-$LABEL-$page.err" \
    || { echo "SIDE FAIL: request capture of $page ($view)"; exit 1; }
  count=$(node "$IMPROVE_KIT_DIR/dev/improve/page-load/pageloads.mjs" --request-count \
    "$OUT/requests-$LABEL-$page.json") || { echo "SIDE FAIL: request count of $page"; exit 1; }
  echo "SIDE captured $page order: $count requests"
}
# Without --only-row every page is captured; with it, only the row's page.
want_page() { [[ -z $only_row || $row_page == "$1" ]]; }
want_page chat && capture chat "/?session=$CHAT_SESSION"
want_page events && capture events "/sessions/$SESSION/events"
want_page home && capture home "/home"

# Stops the relay and returns once it has exited: SIGTERM, then SIGKILL when it is still up after RELAY_STOP_GRACE_S
# seconds, with one line in the side log. The side holds the bench lock until this returns, so the wait is bounded.
stop_relay() {
  kill -TERM "$RELAY_PID" 2>/dev/null
  sleep "$RELAY_STOP_GRACE_S" &
  local timer=$! ended
  wait -n -p ended "$RELAY_PID" "$timer" 2>/dev/null
  if [[ $ended == "$timer" ]]; then
    kill -KILL "$RELAY_PID" 2>/dev/null
    echo "SIDE relay needed SIGKILL after $RELAY_STOP_GRACE_S s"
  else
    kill "$timer" 2>/dev/null
    wait "$timer" 2>/dev/null
  fi
  wait "$RELAY_PID" 2>/dev/null
}

RELAY_OUT="$OUT/relay-$LABEL.txt"
node "$IMPROVE_KIT_DIR/dev/poor-network/relay.mjs" --target "$CHARLIEBOT_SERVE_URL" >"$RELAY_OUT" \
  2>"$OUT/relay-$LABEL.err" &
RELAY_PID=$!
for _ in $(seq 1 300); do
  grep -q '^http://127\.0\.0\.1:[0-9]' "$RELAY_OUT" 2>/dev/null && break
  sleep 0.1
done
RELAY_PORT=$(sed -n '1s#^http://127\.0\.0\.1:\([0-9]*\)$#\1#p' "$RELAY_OUT")
[ -n "$RELAY_PORT" ] \
  || { echo "SIDE FAIL: the shaping relay did not start"; kill -TERM "$RELAY_PID" 2>/dev/null; exit 1; }
echo "SIDE shaping relay up on port $RELAY_PORT"

# The switch goes to pageloads.mjs first, then the row's name, which it measures for that kind of that page; without
# --only-row it measures every row. Without the switch the call has no switch argument.
pageloads_args=()
if ((enable_code_block_transient)); then pageloads_args+=(--code-block-transient); fi
if ((preload_pair)); then pageloads_args+=(--preload-pair); fi
[[ -z $only_row ]] || pageloads_args+=(--only-row "$only_row")
LOAD_STATUS=0
node "$IMPROVE_KIT_DIR/dev/improve/page-load/pageloads.mjs" "${pageloads_args[@]}" "$LABEL" "$OUT" || LOAD_STATUS=$?
stop_relay
[ "$LOAD_STATUS" -eq 0 ] || { echo "SIDE FAIL: page loads exit=$LOAD_STATUS"; exit 1; }
echo "SIDE page loads done"

if [[ -z $only_row ]]; then
  node "$IMPROVE_KIT_DIR/dev/improve/page-load/measure-server.mjs" "$LABEL" "$OUT" \
    || { echo "SIDE FAIL: server measures"; exit 1; }
  echo "SIDE server measures done"
fi
exit 0
