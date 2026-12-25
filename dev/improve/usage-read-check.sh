#!/usr/bin/env bash
# The server read check of a mock home: the server runs on a weekly-shifted copy of a generated home
# and answers the usage endpoints, and the check records what they answer. The usage stub is the switch of
# usage-stub-env.sh: ENABLE_USAGE_STUB=1 serves the Claude usage endpoint from the stub, and ENABLE_USAGE_STUB=0 (the
# default) leaves it refused on loopback.
#
#   ENABLE_USAGE_STUB=1 dev/improve/usage-read-check.sh <home> <work dir> <server> <mock-home> <repo root>
#
#   <home>        a generated home, which the check copies and never writes
#   <work dir>    a path that does not exist yet; the check writes its evidence there and deletes nothing
#   <server>      the charliebot-server binary of the commit under test
#   <mock-home>   the mock-home binary of the same commit, for copy-usage-ledger and check
#   <repo root>   the checkout that the server names as CHARLIEBOT_REPO_ROOT
#
# The work directory holds: command.txt (this command and the switch), stub-switch.txt, shift.txt, token-usage.status,
# ext-usage.json, ext-usage.status, claude-row.txt, check-early.txt and check-late.txt (each with its exit code),
# children.txt, server.log, usage-stub.log, peers.txt and counts.txt. The last line the check prints is its verdict.
#
# Two optional settings serve a screenshot of the row while the server is up. USAGE_READ_ACCESS_KEY sets the server's
# access key in its credentials.yaml, and the check's own requests send it as a bearer token. USAGE_READ_HOLD names a
# file: once the row is read, the check writes <work dir>/ready and keeps the server up until that file exists.
set -euo pipefail

HERE=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=usage-stub-env.sh
source "$HERE/usage-stub-env.sh"
# Each copy below starts only when the work directory's filesystem has the free-space floor of target-cache.sh free.
source "$HERE/target-cache.sh"
source "$HERE/../../scripts/release/free-floor.sh"

if (( $# != 5 )); then
  echo "usage: ENABLE_USAGE_STUB=0|1 usage-read-check.sh <home> <work dir> <server> <mock-home> <repo root>" >&2
  exit 2
fi
HOME_SRC=$1
WORK=$2
SERVER_BIN=$3
MOCK_HOME=$4
REPO=$5

PORT=18791
ROUND_WAIT=150
USAGE_HOST=api.anthropic.com
USAGE_PATH=/api/oauth/usage
TOKEN_HOST=platform.claude.com
TOKEN_PATH=/v1/oauth/token
SERVER_PID=
SAMPLER_PID=

stop_read_check_services() {
  if [[ -n $SERVER_PID ]]; then
    kill -TERM "$SERVER_PID" 2>/dev/null || true
    wait "$SERVER_PID" 2>/dev/null || true
    SERVER_PID=
  fi
  if [[ -n $SAMPLER_PID ]]; then
    pkill -P "$SAMPLER_PID" 2>/dev/null || true
    wait "$SAMPLER_PID" 2>/dev/null || true
    SAMPLER_PID=
  fi
  usage_stub_stop || true
}

cleanup_on_exit() {
  local status=$?
  trap - EXIT
  stop_read_check_services
  exit "$status"
}

trap cleanup_on_exit EXIT

# The stub's fixed reading, which the row prints as a percentage.
STUB_PERCENT=$(node --input-type=module -e \
  "import { STUB_USAGE_PERCENT } from '$HERE/usage-stub.mjs'; console.log(STUB_USAGE_PERCENT);")

if [[ -e $WORK ]]; then
  echo "the work directory already exists, and this check deletes nothing: $WORK" >&2
  exit 1
fi
# The bearer header of the check's own requests, when the server holds an access key. `mock-home check` reads the same
# header from CHARLIEBOT_SERVE_AUTH_HEADER in its `Name: value` form, which is empty when no key is set.
AUTH=()
CHECK_AUTH_HEADER=
if [[ -n ${USAGE_READ_ACCESS_KEY:-} ]]; then
  AUTH=(-H "authorization: Bearer $USAGE_READ_ACCESS_KEY")
  CHECK_AUTH_HEADER="authorization: Bearer $USAGE_READ_ACCESS_KEY"
fi
if ss -ltn | awk '{print $4}' | grep -q ":$PORT\$"; then
  echo "port $PORT is in use" >&2
  exit 1
fi

mkdir -p "$WORK/charliebot-home/usage" "$WORK/charliebot-home/config.d/cron.d" "$WORK/home/.claude"
CH="$WORK/charliebot-home"
HOME_DIR="$WORK/home"
printf '%q ' "$0" "$@" >"$WORK/command.txt"
printf '\nENABLE_USAGE_STUB=%s\n' "${ENABLE_USAGE_STUB-unset}" >>"$WORK/command.txt"

# The copy is the trial's home. The server writes into the copy, so the generated home stays as it was.
free_floor_check "$TARGET_FREE_FLOOR_MIB" "$CH" "the seed-home copy"
cp -a "$HOME_SRC" "$CH/sessions"
# The usage ledger the server reads: every call moved into the last Pacific week, and the weeks moved are printed.
free_floor_check "$TARGET_FREE_FLOOR_MIB" "$CH" "the usage ledger copy"
"$MOCK_HOME" copy-usage-ledger "$CH/sessions" "$CH/usage/ledger.sqlite3" >"$WORK/shift.txt"
# The Claude credential sits in the HOME the server reads, the way a trial's login directory would.
cp -a "$CH/sessions/.claude/." "$HOME_DIR/.claude/"
cp -a "$CH/sessions/.cron.d/." "$CH/config.d/cron.d/"

cat >"$CH/config.yaml" <<CONFIG
server:
  host: 127.0.0.1
  port: $PORT
  session_memory_max_mb: 0
  session_swap_max_mb: 0
  session_tasks_max: 0
  min_free_disk_gib: 0
  enable_local_work_guard: false
backends:
  options:
    - id: claude-synthetic
      label: Synthetic
      type: cc-claude
      model: synthetic-model-fable
    - id: claude-synthetic-second
      label: Synthetic Opus
      type: cc-claude
      model: synthetic-model-opus
    - id: claude-synthetic-third
      label: Synthetic Fable
      type: cc-claude
      model: synthetic-model-fable
  calls:
    new_session: claude-synthetic
CONFIG
if [[ -n ${USAGE_READ_ACCESS_KEY:-} ]]; then
  printf 'charliebot:\n  access_key: %s\n' "$USAGE_READ_ACCESS_KEY" >"$CH/credentials.yaml"
  chmod 600 "$CH/credentials.yaml"
fi

usage_stub_start "$WORK"
if [[ $(usage_stub_switch) == 1 ]]; then
  STUB_STATE=on
else
  STUB_STATE=off
fi
printf '%s\n' "$STUB_STATE" >"$WORK/stub-switch.txt"

# The server's environment is cleared. The proxy and the trust root reach it only through the switch.
server_env=("HTTPS_PROXY=$HTTPS_PROXY")
if [[ -n ${SSL_CERT_FILE:-} ]]; then
  server_env+=("SSL_CERT_FILE=$SSL_CERT_FILE")
fi
env -i PATH=/usr/bin:/bin HOME="$HOME_DIR" CHARLIEBOT_HOME="$CH" CHARLIEBOT_REPO_ROOT="$REPO" \
  "${server_env[@]}" "$SERVER_BIN" >"$WORK/server.log" 2>&1 &
SERVER_PID=$!

# The server's TCP peers, sampled once a second. Each sampled peer that is not on loopback is a request that left the
# host, so the count of such peers is part of the verdict. A listening socket has no peer and is skipped.
: >"$WORK/peers-sampled.txt"
(
  while kill -0 "$SERVER_PID" 2>/dev/null; do
    ss -tnp 2>/dev/null | awk -v pid="pid=$SERVER_PID," '$1 != "LISTEN" && index($0, pid) { print $5 }' \
      >>"$WORK/peers-sampled.txt"
    sleep 1
  done
) &
SAMPLER_PID=$!

ready=0
for _ in $(seq 1 900); do
  if grep -q server_ready "$WORK/server.log" 2>/dev/null; then
    ready=1
    break
  fi
  if ! kill -0 "$SERVER_PID" 2>/dev/null; then
    echo "the server exited before it was ready" >&2
    exit 1
  fi
  sleep 1
done
if [[ $ready != 1 ]]; then
  echo "the server did not log server_ready within 900 s" >&2
  exit 1
fi

curl --noproxy '*' -sS "${AUTH[@]}" -o "$WORK/token-usage.body" -w '%{http_code}\n' \
  "http://127.0.0.1:$PORT/token-usage" >"$WORK/token-usage.status"
# The check runs before the scheduler's first auto-bind tick, about 60 seconds after the server starts.
CHARLIEBOT_SERVE_AUTH_HEADER="$CHECK_AUTH_HEADER" "$MOCK_HOME" check "$CH/sessions" "http://127.0.0.1:$PORT" \
  >"$WORK/check-early.txt" 2>&1 \
  && echo 0 >"$WORK/check-early.exit" || echo $? >"$WORK/check-early.exit"
# The first usage round has run by now. The row is read after the round.
sleep "$ROUND_WAIT"
curl --noproxy '*' -sS "${AUTH[@]}" -o "$WORK/ext-usage.json" -w '%{http_code}\n' \
  "http://127.0.0.1:$PORT/api/ext-usage" >"$WORK/ext-usage.status"
if [[ -n ${USAGE_READ_HOLD:-} ]]; then
  touch "$WORK/ready"
  for _ in $(seq 1 1800); do
    [[ -e $USAGE_READ_HOLD ]] && break
    sleep 1
  done
  [[ -e $USAGE_READ_HOLD ]] || echo "the hold file $USAGE_READ_HOLD did not appear within 30 minutes" >&2
fi
CHARLIEBOT_SERVE_AUTH_HEADER="$CHECK_AUTH_HEADER" "$MOCK_HOME" check "$CH/sessions" "http://127.0.0.1:$PORT" \
  >"$WORK/check-late.txt" 2>&1 \
  && echo 0 >"$WORK/check-late.exit" || echo $? >"$WORK/check-late.exit"

echo "server child processes: $(pgrep -P "$SERVER_PID" | wc -l)" >"$WORK/children.txt"
stop_read_check_services
sort -u "$WORK/peers-sampled.txt" >"$WORK/peers.txt"
non_loopback_peers=$(grep -v -e '^127\.0\.0\.1:' -e '^\[::1\]:' "$WORK/peers.txt" | wc -l || true)

# Each count reads the stub's log by its fields: time, method, host, path, status. A CONNECT line has `-` as its path.
# With the stub off, no stub runs and no log exists, so the counts are read only in the on state.
LOG="$WORK/usage-stub.log"
if [[ $STUB_STATE == on ]]; then
  usage_requests=$(awk -v h=$USAGE_HOST -v p=$USAGE_PATH '$2=="GET" && $3==h && $4==p' "$LOG" | wc -l)
  token_requests=$(awk -v h=$TOKEN_HOST -v p=$TOKEN_PATH '$4==p && $3==h' "$LOG" | wc -l)
fi
{
  echo "server TCP peers, sampled each second (distinct): $(wc -l <"$WORK/peers.txt")"
  echo "server TCP peers not on loopback: $non_loopback_peers"
  if [[ $STUB_STATE == on ]]; then
    echo "usage requests ($USAGE_HOST$USAGE_PATH): $usage_requests"
    echo "token-endpoint requests ($TOKEN_HOST$TOKEN_PATH): $token_requests"
    echo "CONNECT lines to $TOKEN_HOST: $(awk -v h=$TOKEN_HOST '$2=="CONNECT" && $3==h' "$LOG" | wc -l)"
    echo "all lines by method, host, path and status:"
    awk '{print $2, $3, $4, $5}' "$LOG" | sort | uniq -c
  else
    echo "stub off: no stub ran, so the usage requests were refused on loopback"
  fi
} >"$WORK/counts.txt"

node "$HERE/usage-read-check-row.mjs" "$WORK/ext-usage.json" >"$WORK/claude-row.txt"
if [[ $STUB_STATE == on ]]; then
  # The verdict: /token-usage and the row answer 200, the row reads the stub's number, the stub logged a usage request
  # and no token-endpoint request, and no server peer is off loopback.
  facts="/token-usage $(cat "$WORK/token-usage.status"), ext-usage $(cat "$WORK/ext-usage.status"), "
  facts+="row reads $STUB_PERCENT%, $usage_requests usage requests, $token_requests token-endpoint requests, "
  facts+="$non_loopback_peers non-loopback peers"
  if [[ $(cat "$WORK/token-usage.status") == 200 && $(cat "$WORK/ext-usage.status") == 200 \
    && $usage_requests -ge 1 && $token_requests == 0 && $non_loopback_peers == 0 ]] \
    && grep -q "$STUB_PERCENT%" "$WORK/claude-row.txt"; then
    echo "READ_CHECK PASS: $facts"
  else
    echo "READ_CHECK FAIL: $facts" >&2
    exit 1
  fi
else
  echo "READ_CHECK RECORDED (stub off): /token-usage $(cat "$WORK/token-usage.status"), "
  echo "$non_loopback_peers non-loopback peers, see claude-row.txt"
fi
