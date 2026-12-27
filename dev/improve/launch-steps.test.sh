#!/usr/bin/env bash
# The host's step stamps of a round, run on a fixture launch directory. The scope's form (remote-runner.sh run_in_scope)
# takes the step chain's last mark from IMPROVE_SCOPE_STAMP, clears the hand-over, writes its `scope-start` line from
# that mark, then writes the `started` marker. The release keeps the steps log in the round's evidence directory byte
# for byte.
# The functions are taken from the runner by name. The trim, browser, credential and agent steps are stubs, and the
# agent's stub checks what the scope hands it. A missing hand-over and an unwritable log each stop the scope before the
# marker, and the stderr names the cause.
#
#   dev/improve/launch-steps.test.sh
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
RUNNER=$SCRIPT_DIR/remote-runner.sh
STAMPS=$SCRIPT_DIR/launch-steps.sh

TMP_ROOT=$(mktemp -d /tmp/launch-steps.XXXXXX)
trap 'rm -rf -- "$TMP_ROOT"' EXIT

TAB=$'\t'

test_fail() {
  printf 'launch-steps test: %s\n' "$*" >&2
  exit 1
}

# extract <name>: print the runner's function <name>, from its header line to the closing brace at column 0.
extract() {
  awk -v name="$1" 'index($0, name "() {") == 1 { on = 1 } on { print } on && $0 == "}" { exit }' "$RUNNER"
}

FUNCTIONS=$TMP_ROOT/functions.sh
: >"$FUNCTIONS"
printf 'source %q\n' "$(dirname -- "$RUNNER")/review-login.sh" >>"$FUNCTIONS"
for name in fail round_evidence_dir keep_round_fact keep_round_facts release_launch_dir run_in_scope; do
  body=$(extract "$name")
  [[ -n $body ]] || test_fail "$name is not in $RUNNER"
  printf '%s\n' "$body" >>"$FUNCTIONS"
done

# The collaborators that run_in_scope calls. Their own tests cover them. The agent's stub checks what the scope hands
# it: the marker exists, and the hand-over is gone.
STUBS=$TMP_ROOT/stubs.sh
cat >"$STUBS" <<'EOF'
choom() { :; }
round_memory_record() { :; }
trim_target_cache() { :; }
prepare_scope_tmpdir() { :; }
check_browser_starts() { :; }
export_round_credentials() { :; }
write_review_login() { :; }
round_review_pids() { :; }
round_agent_run() {
  [[ -e $LAUNCH_DIR/started ]] || { printf 'the agent ran before the marker\n' >&2; return 1; }
  [[ -z ${IMPROVE_SCOPE_STAMP+x} ]] || { printf 'the agent inherited IMPROVE_SCOPE_STAMP\n' >&2; return 1; }
  printf 'ran\n' >>"$AGENT_RAN"
}
EOF

# The driver runs run_in_scope in its own shell, as the in-scope form does, since the form ends with exit.
DRIVER=$TMP_ROOT/driver.sh
cat >"$DRIVER" <<EOF
set -euo pipefail
REWRITTEN=()
source "$STAMPS"
source "$FUNCTIONS"
source "$STUBS"
run_in_scope
EOF

# The runner's globals that these functions read. They are exported for the driver.
HOME_DIR=$TMP_ROOT/home
ROUND_ROOT=$HOME_DIR/improve/code_style
IMPROVE_ROUND_START=20261218T0713Z
launch_id=20261218T070929Z-3282626-8376
LAUNCH_DIR=$HOME_DIR/improve/launch/$launch_id
ROUND_EVENTS=$LAUNCH_DIR/round-events.ndjson
EVIDENCE=$ROUND_ROOT/evidence/$IMPROVE_ROUND_START
AGENT_RAN=$TMP_ROOT/agent-ran
direction=code_style
kind=claude
IMPROVE_BROWSER=fixture-browser
STDERR_PREFIX='improve runner:'
export HOME_DIR ROUND_ROOT IMPROVE_ROUND_START launch_id LAUNCH_DIR ROUND_EVENTS AGENT_RAN direction kind \
  IMPROVE_BROWSER STDERR_PREFIX
# shellcheck source=/dev/null
source "$STAMPS"
# shellcheck source=/dev/null
source "$FUNCTIONS"

# The load field of a stamp is the five-minute average, the second field of /proc/loadavg. The kernel refreshes that
# average every five seconds, so the stamped value is one of the two values read around the call.
load_before=$(awk '{ print $2 }' /proc/loadavg)
stamped=$(launch_stamp_start)
load_after=$(awk '{ print $2 }' /proc/loadavg)
read -r _ _ stamped_load5 <<<"$stamped"
[[ $stamped_load5 == "$load_before" || $stamped_load5 == "$load_after" ]] \
  || test_fail "the load field of the stamp is $stamped_load5, but the five-minute average is" \
    "$load_before or $load_after"

# make_launch: a fresh launch directory with the facts the runner keeps, and the agent's stamp as the payload
# carries it.
make_launch() {
  rm -rf -- "$LAUNCH_DIR" "$ROUND_ROOT/evidence" "$AGENT_RAN"
  mkdir -p -- "$LAUNCH_DIR/review" "$ROUND_ROOT/evidence"
  printf 'agent-box-to-send\tstart=%s\tend=%s\tseconds=1.000\tload5=8.80\n' \
    2026-12-18T07:09:29.000Z 2026-12-18T07:09:30.000Z >"$LAUNCH_DIR/launch-steps.log"
  printf 'example-owner/example-repo/src/lib.rs\n' >"$LAUNCH_DIR/inflight-files.txt"
  printf '{"event":"fixture"}\n' >"$ROUND_EVENTS"
  printf '%s\n' 0123456789abcdef0123456789abcdef01234567 >"$LAUNCH_DIR/kit-revision"
  printf 'github.com/example-owner/example-repo\n' >"$LAUNCH_DIR/repository"
  printf 'round cleanup fixture\n' >"$LAUNCH_DIR/round-cleanup.txt"
  printf '{"backend":"fixture"}\n' >"$LAUNCH_DIR/review/option.json"
  printf ':\n' >"$LAUNCH_DIR/target-cache.sh"
}

# Case 1: the scope stamps the start the launch handed over, clears the hand-over, and writes the marker before the
# agent runs. The release then keeps the steps log in the evidence directory byte for byte.
make_launch
SCOPE_START=$(launch_stamp_start)
if ! IMPROVE_SCOPE_STAMP=$SCOPE_START bash "$DRIVER" >"$TMP_ROOT/case1.out" 2>"$TMP_ROOT/case1.err"; then
  test_fail "case 1: the scope failed: $(<"$TMP_ROOT/case1.err")"
fi
[[ -e $LAUNCH_DIR/started ]] || test_fail "case 1: the scope wrote no started marker"
[[ -e $AGENT_RAN ]] || test_fail "case 1: the agent did not run"
[[ $(grep -c "^scope-start$TAB" "$LAUNCH_DIR/launch-steps.log") == 1 ]] \
  || test_fail "case 1: the steps log does not hold one scope-start line"
scope_line=$(grep "^scope-start$TAB" "$LAUNCH_DIR/launch-steps.log")
STAMP_RE="^scope-start${TAB}start=[^[:space:]]+${TAB}end=[^[:space:]]+${TAB}seconds=[0-9]+[.][0-9]{3}"
STAMP_RE+="${TAB}load5=[^[:space:]]+\$"
[[ $scope_line =~ $STAMP_RE ]] \
  || test_fail "case 1: the scope-start line holds more than step, times, seconds and load5: $scope_line"
read -r handed_utc _ <<<"$SCOPE_START"
[[ $scope_line == *"${TAB}start=$handed_utc${TAB}"* ]] \
  || test_fail "case 1: the scope-start line does not begin at the handed-over start $handed_utc"
SOURCE_LOG=$TMP_ROOT/case1-steps.log
cp -- "$LAUNCH_DIR/launch-steps.log" "$SOURCE_LOG"
release_launch_dir
[[ ! -e $LAUNCH_DIR ]] || test_fail "case 1: the launch directory was kept"
cmp -s -- "$SOURCE_LOG" "$EVIDENCE/launch-steps.log" \
  || test_fail "case 1: $EVIDENCE/launch-steps.log differs from the launch's steps log"

# Case 2: a scope started without the hand-over stops by name, before the marker, the stamp and the agent.
make_launch
if env -u IMPROVE_SCOPE_STAMP bash "$DRIVER" >/dev/null 2>"$TMP_ROOT/case2.err"; then
  test_fail "case 2: the scope ran without IMPROVE_SCOPE_STAMP"
fi
grep -qF -- 'the start stamp of the scope is missing from the launch' "$TMP_ROOT/case2.err" \
  || test_fail "case 2: the stderr does not name the missing hand-over: $(<"$TMP_ROOT/case2.err")"
[[ ! -e $LAUNCH_DIR/started && ! -e $AGENT_RAN ]] || test_fail "case 2: the scope wrote its marker or ran the agent"
if grep -q '^scope-start' "$LAUNCH_DIR/launch-steps.log"; then
  test_fail "case 2: a scope-start line was written without the hand-over"
fi

# Case 3: a steps log that cannot be written stops the scope before the marker, with the stamp's text.
make_launch
rm -f -- "$LAUNCH_DIR/launch-steps.log"
mkdir -- "$LAUNCH_DIR/launch-steps.log"
SCOPE_START=$(launch_stamp_start)
if IMPROVE_SCOPE_STAMP=$SCOPE_START bash "$DRIVER" >/dev/null 2>"$TMP_ROOT/case3.err"; then
  test_fail "case 3: the scope ran with an unwritable steps log"
fi
grep -qF -- "cannot write the step stamp of scope-start to $LAUNCH_DIR/launch-steps.log" "$TMP_ROOT/case3.err" \
  || test_fail "case 3: the stderr does not carry the stamp's text: $(<"$TMP_ROOT/case3.err")"
[[ ! -e $LAUNCH_DIR/started && ! -e $AGENT_RAN ]] || test_fail "case 3: the scope wrote its marker or ran the agent"

printf 'launch-steps test: all cases pass\n'
