#!/usr/bin/env bash
# One perf serve side, run as a serve trial's command under dev/improve/trial-side.sh.
#
#   perf-side.sh <label>
#
# The trial's shared mock home is $IMPROVE_MOCK_HOME, the home that the trial seeds from; `mock-home` comes from PATH.
#
# The side runs these steps and stops at the first failure:
#   1. the session directories that the side reads, each under $IMPROVE_MOCK_HOME (SESSION and PREWARM_SESSIONS), then
#      the mock-home check on that home;
#   2. the prewarm: the chat documents of two other sessions, and the events tail of the measured session, so both sides
#      see the same compressed bodies;
#   3. the request order of the chat page, the events viewer and the home page, captured in a browser on the trial
#      directly ($IMPROVE_KIT_DIR/dev/improve/page-load/capture-requests.mjs);
#   4. the side starts the bench's shaping relay ($IMPROVE_KIT_DIR/dev/poor-network/relay.mjs) as a startup check, and
#      the page loads use the in-process link (startLink, browser-load.mjs): 10 cold and 10 warm loads per page, in the
#      captured order ($IMPROVE_KIT_DIR/dev/improve/page-load/pageloads.mjs), whose rows carry IMPROVE_KIT_REVISION;
#   5. the server-side medians of the three pages and the GET routes, and the 200-request workload with the CPU
#      and procfs memory reads (measure-server.mjs).
set -uo pipefail

LABEL=$1
OUT=${IMPROVE_SIDE_OUTPUT:?perf-side.sh needs IMPROVE_SIDE_OUTPUT, which trial-side.sh sets}
: "${IMPROVE_KIT_REVISION:?perf-side.sh needs IMPROVE_KIT_REVISION, which the round exports}"
# pageloads.mjs writes this revision into each row and refuses the run without it.
export IMPROVE_KIT_REVISION
: "${IMPROVE_MOCK_HOME:?perf-side.sh needs IMPROVE_MOCK_HOME, the shared mock home that the trial seeds from}"
HOME_DIR=$IMPROVE_MOCK_HOME
SESSION=e91a5f74-1023-40cf-97a1-f40f876b9402
PREWARM_SESSIONS=(4ace9ae5-65e1-4d5b-bdc9-ddc939f2f3ed 36da2e84-870d-4de0-89e9-ae43e40eb67a)
ENCODING='gzip, deflate, br, zstd'
AUTH_NAME=${CHARLIEBOT_SERVE_AUTH_HEADER%%:*}
AUTH_VALUE=${CHARLIEBOT_SERVE_AUTH_HEADER#*:}
AUTH_VALUE=${AUTH_VALUE#"${AUTH_VALUE%%[![:space:]]*}"}

# Each session directory that the side reads must exist under the home. The check runs before the sampler starts and
# before the mock-home check, the first step that reads the home.
for session in "$SESSION" "${PREWARM_SESSIONS[@]}"; do
  [ -d "$HOME_DIR/$session" ] \
    || { echo "SIDE FAIL: the mock home lacks session directory $HOME_DIR/$session"; exit 1; }
done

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
capture chat "/?session=$SESSION"
capture events "/sessions/$SESSION/events"
capture home "/home"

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

LOAD_STATUS=0
node "$IMPROVE_KIT_DIR/dev/improve/page-load/pageloads.mjs" "$LABEL" "$OUT" || LOAD_STATUS=$?
kill -TERM "$RELAY_PID" 2>/dev/null
wait "$RELAY_PID" 2>/dev/null
[ "$LOAD_STATUS" -eq 0 ] || { echo "SIDE FAIL: page loads exit=$LOAD_STATUS"; exit 1; }
echo "SIDE page loads done"

node "$IMPROVE_KIT_DIR/dev/improve/page-load/measure-server.mjs" "$LABEL" "$OUT" \
  || { echo "SIDE FAIL: server measures"; exit 1; }
echo "SIDE server measures done"
exit 0
