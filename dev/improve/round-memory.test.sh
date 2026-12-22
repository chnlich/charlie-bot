#!/usr/bin/env bash
# Tests dev/improve/round-memory.sh. The first case runs a real transient scope with a 64 MB cap: an over-cap command
# that holds 200 MB of CPU memory in a child shell is OOM-killed, systemd stops the scope, and the record names the
# candidate command. The scope case needs a user systemd manager with a reachable bus, as the improve host has. The
# other cases read fake facts and event logs.
#
#   dev/improve/round-memory.test.sh
#
# Every directory the test makes is under its own mktemp root. A scope that an OOM kill ends stays loaded as failed,
# and the test resets it. A scope that ends with no result, one whose form dies of SIGKILL, is unloaded soon after it
# ends, and a scope with a live child stays active until it is stopped: round_memory_scope_result reads each state as
# the round does.
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
MODULE=$SCRIPT_DIR/round-memory.sh
TMP=$(mktemp -d)
trap 'rm -rf -- "$TMP"' EXIT
case_name=

die() {
  printf 'FAIL %s: %s\n' "${case_name:-setup}" "$*" >&2
  exit 1
}

# round-memory.sh reports through the runner's STDERR_PREFIX and fail, so the test defines both before it sources the
# module.
STDERR_PREFIX='improve memory test:'
fail() {
  local code=$1
  shift
  printf '%s %s\n' "$STDERR_PREFIX" "$*" >&2
  exit "$code"
}
source "$MODULE"

# The user bus, as the agent's shells must set it for systemd-run and systemctl.
runtime=${XDG_RUNTIME_DIR:-/run/user/$(id -u)}
export DBUS_SESSION_BUS_ADDRESS="unix:path=$runtime/bus" XDG_RUNTIME_DIR="$runtime"

# use_line <id> <command>: the agent's stream line for one Bash call.
use_line() {
  jq -cn --arg id "$1" --arg c "$2" \
    '{type: "assistant", message: {content: [{type: "tool_use", id: $id, name: "Bash", input: {command: $c}}]}}'
}

# result_line <id> <is error> <text>: the agent's stream line for the result of a call, its text a string.
result_line() {
  jq -cn --arg id "$1" --argjson e "$2" --arg t "$3" \
    '{type: "user", message: {content: [{type: "tool_result", tool_use_id: $id, is_error: $e, content: $t}]}}'
}

# The in-scope stand-in: the traps of the round's in-scope form around one Bash call of an agent, then the hold that
# the agent spends on the result while the scope is stopped. Its arguments are the launch directory, the command and
# the hold in seconds. It logs the call before it runs, as the agent does, and the result when the call returns. The
# scope's stop can end it first, so the call may be left without a result. The hold's sleep ignores SIGTERM, so it
# outlives the stop of an OOM-killed scope, which then stays stopping: a child that is forked during the stop can miss
# the SIGTERM the same way. The sleep starts before the command, so the stop cannot come before it.
cat >"$TMP/in-scope.sh" <<'EOF'
#!/usr/bin/env bash
set -uo pipefail
launch_dir=$1 command=$2 hold=$3
STDERR_PREFIX='improve memory test:'
source "$MODULE"
trap 'round_memory_record case "$launch_dir/scope-memory" "$launch_dir/memory-peaks.tsv"' EXIT
trap 'exit 143' TERM
(trap '' TERM; exec sleep "$hold") &
hold_pid=$!
jq -cn --arg c "$command" \
  '{type: "assistant", message: {content: [{type: "tool_use", id: "toolu_1", name: "Bash", input: {command: $c}}]}}' \
  >>"$launch_dir/round-events.ndjson"
status=0
bash -c "$command" || status=$?
jq -cn --argjson s "$status" '
  {type: "user", message: {content: [{type: "tool_result", tool_use_id: "toolu_1", is_error: ($s != 0),
    content: ("Exit code " + ($s | tostring) + "\n")}]}}' >>"$launch_dir/round-events.ndjson"
wait "$hold_pid"
EOF

# run_scope <unit> <cap> <launch dir> <command> <hold seconds>: the in-scope stand-in in a transient scope with that
# memory cap, as the round's scope runs its form. Its exit status is the scope's.
run_scope() {
  env MODULE="$MODULE" systemd-run --user --scope --quiet --unit="$1" -p "MemoryMax=$2" -p MemorySwapMax=0 -- \
    bash "$TMP/in-scope.sh" "$3" "$4" "$5"
}

case_name='an OOM kill in the scope ends the round, and the record names the candidate command'
launch=$TMP/oom
mkdir -- "$launch"
unit=improve-memory-test-$$-oom
command='x=$(head -c 200M /dev/zero | tr "\0" a); echo "${#x}"'
start=$SECONDS
status=0
run_scope "$unit" 64M "$launch" "$command" 30 || status=$?
elapsed=$((SECONDS - start))
(( status != 0 )) || die "the round exited 0 after an over-cap command"
(( elapsed < 25 )) || die "the round ran $elapsed s; the OOM stop should end it before its 30 s hold"
result=$(round_memory_scope_result "$unit.scope")
[[ $result == oom-kill ]] || die "systemd's result for the scope is $result, not oom-kill"
round_memory_report "$launch/scope-memory" "$launch/round-events.ndjson" "$unit.scope" 64M "$status" "$result" \
  2>"$TMP/oom.err"
# End the hold's sleep, so the unit reaches its end state before the reset.
systemctl --user kill --signal=KILL "$unit.scope"
systemctl --user stop "$unit.scope"
systemctl --user reset-failed "$unit.scope"
record=$(<"$TMP/oom.err")
stop_line="the round's scope $unit.scope ended with result oom-kill under MemoryMax=64M;"
stop_line+=" the round exited $status"
grep -Fq "$stop_line" <<<"$record" || die "the record does not say the scope ended by OOM kill: $record"
grep -Fq "had no result, the candidate for the OOM kill: $command" <<<"$record" \
  || die "the record does not name the candidate command: $record"
grep -Eq "the memory peak of $unit.scope is ([0-9]+ bytes|not readable)" <<<"$record" \
  || die "the record states no peak: $record"

case_name='a scope without an OOM kill writes no failure record'
launch=$TMP/quiet
mkdir -- "$launch"
unit=improve-memory-test-$$-quiet
status=0
run_scope "$unit" 64M "$launch" 'echo small' 0 || status=$?
[[ $status == 0 ]] || die "a small command in the scope exited $status"
result=$(round_memory_scope_result "$unit.scope")
[[ $result != oom-kill ]] || die "systemd's result for a clean scope is oom-kill"
grep -qx 'oom_kill=0' "$launch/scope-memory" || die "the facts do not hold oom_kill=0: $(<"$launch/scope-memory")"
round_memory_report "$launch/scope-memory" "$launch/round-events.ndjson" "$unit.scope" 64M "$status" "$result" \
  2>"$TMP/quiet.err"
[[ ! -s $TMP/quiet.err ]] || die "a scope without an OOM kill printed: $(<"$TMP/quiet.err")"

case_name='a form killed by SIGKILL before its trap leaves no unit, and the record does not call that success'
launch=$TMP/sigkill
mkdir -- "$launch"
unit=improve-memory-test-$$-sigkill
status=0
systemd-run --user --scope --quiet --unit="$unit" -p MemoryMax=64M -p MemorySwapMax=0 -- bash -c 'kill -9 $$' \
  || status=$?
[[ $status == 137 ]] || die "a form killed by SIGKILL exited $status, not 137"
result=$(round_memory_scope_result "$unit.scope")
[[ $result == unloaded ]] || die "systemd's end state for the ended scope is $result, not unloaded"
round_memory_report "$launch/scope-memory" "$launch/round-events.ndjson" "$unit.scope" 64M "$status" "$result" \
  2>"$TMP/sigkill.err"
unknown="whether an OOM kill happened in $unit.scope is unknown: its OOM kill count is missing,"
unknown+=" and its result is unloaded"
grep -Fq "$unknown" "$TMP/sigkill.err" || die "the record does not say the kill is unknown: $(<"$TMP/sigkill.err")"

case_name='a form killed by SIGKILL while a child outlives it reads as unfinished, not as success'
launch=$TMP/live
mkdir -- "$launch"
unit=improve-memory-test-$$-live
status=0
systemd-run --user --scope --quiet --unit="$unit" -p MemoryMax=64M -p MemorySwapMax=0 -- \
  bash -c 'sleep 30 >/dev/null 2>&1 & kill -9 $$' || status=$?
[[ $status == 137 ]] || die "a form killed by SIGKILL exited $status, not 137"
# The live child outlasts any settle wait, so a short one reads the same state as the default.
result=$(ROUND_MEMORY_SETTLE_SECONDS=3 round_memory_scope_result "$unit.scope")
systemctl --user stop "$unit.scope"
[[ $result == unfinished ]] || die "systemd's end state for the scope with a live child is $result, not unfinished"

case_name='an OOM kill with no Bash call that exited 137 says the command cannot be named'
launch=$TMP/unnamed
mkdir -- "$launch"
printf 'oom_kill=1\nmemory_peak=67108864\n' >"$launch/scope-memory"
{
  use_line toolu_9 true
  result_line toolu_9 true 'Exit code 1370'
} >"$launch/round-events.ndjson"
round_memory_report "$launch/scope-memory" "$launch/round-events.ndjson" improve-memory-test.scope 64M 143 oom-kill \
  2>"$TMP/unnamed.err"
grep -Fq 'cannot be named: no Bash call of the round exited 137 or was left without a result' "$TMP/unnamed.err" \
  || die "the record does not say the command cannot be named: $(<"$TMP/unnamed.err")"
grep -Fq 'the memory peak of improve-memory-test.scope is 67108864 bytes' "$TMP/unnamed.err" \
  || die "the record does not state the peak: $(<"$TMP/unnamed.err")"

case_name='a block-list 137 result, an unreadable peak, and a call with no result are each named'
launch=$TMP/block
mkdir -- "$launch"
printf 'oom_kill=2\nmemory_peak=unreadable\n' >"$launch/scope-memory"
block_result='{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_3","is_error":true,'
block_result+='"content":[{"type":"text","text":"Exit code 137\n"}]}]}}'
{
  use_line toolu_3 'cat big'
  printf '%s\n' "$block_result"
} >"$launch/round-events.ndjson"
round_memory_report "$launch/scope-memory" "$launch/round-events.ndjson" improve-memory-test.scope 64M 143 success \
  2>"$TMP/block.err"
grep -Fq "the round's scope improve-memory-test.scope recorded OOM kills: oom_kill 2 under MemoryMax=64M;" \
  "$TMP/block.err" || die "the record does not state the OOM kill count: $(<"$TMP/block.err")"
grep -Fq 'the memory peak of improve-memory-test.scope is not readable' "$TMP/block.err" \
  || die "the record does not say the peak is unreadable: $(<"$TMP/block.err")"
grep -Fq 'had no result, the candidate for the OOM kill: cat big' "$TMP/block.err" \
  || die "the record does not name the block-list command: $(<"$TMP/block.err")"
use_line toolu_4 'sleep 99' >>"$launch/round-events.ndjson"
round_memory_report "$launch/scope-memory" "$launch/round-events.ndjson" improve-memory-test.scope 64M 143 success \
  2>"$TMP/inflight.err"
grep -Fq 'had no result, the candidate for the OOM kill: sleep 99' "$TMP/inflight.err" \
  || die "the record does not name the call left without a result: $(<"$TMP/inflight.err")"

case_name='a missing event log says the command cannot be named'
round_memory_report "$TMP/block/scope-memory" "$TMP/no-such-log.ndjson" improve-memory-test.scope 64M 143 oom-kill \
  2>"$TMP/no-log.err"
grep -Fq "the round event log $TMP/no-such-log.ndjson is missing" "$TMP/no-log.err" \
  || die "the record does not name the missing log: $(<"$TMP/no-log.err")"

case_name='missing facts with no systemd stop say the kill is unknown, and a malformed count stops the caller'
round_memory_report "$TMP/none/scope-memory" "$TMP/none/round-events.ndjson" improve-memory-test.scope 64M 0 success \
  2>"$TMP/none.err"
grep -Fq 'whether an OOM kill happened in improve-memory-test.scope is unknown: its OOM kill count is missing' \
  "$TMP/none.err" || die "the record does not say the kill is unknown: $(<"$TMP/none.err")"
printf 'oom_kill=many\nmemory_peak=1\n' >"$TMP/bad-facts"
bad_status=0
( round_memory_report "$TMP/bad-facts" "$TMP/block/round-events.ndjson" improve-memory-test.scope 64M 143 success ) \
  2>"$TMP/bad.err" || bad_status=$?
(( bad_status == 1 )) || die "a malformed count exited $bad_status, not 1"
grep -Fq 'the OOM kill count in' "$TMP/bad.err" || die "the refusal names no count: $(<"$TMP/bad.err")"

printf 'round-memory tests passed\n'
