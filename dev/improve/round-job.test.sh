#!/usr/bin/env bash
# Runs dev/improve/round-job.sh on a host with cgroup v2 and a running user systemd manager, as the improve host has.
#
#   CHARLIEBOT_BIN=<path to charliebot> IMPROVE_SANDBOX_BIN=<path to improve-sandbox> dev/improve/round-job.test.sh
#
# A round's shell call runs in a call cgroup under the round cgroup, and its guard ends the call's processes at the call
# deadline. The test proves each half: a job started through the entry survives the deadline, a job started the old way
# is ended by it, and the round's end ends a job the entry moved. A job the entry starts also survives the kill of its
# launcher's process group, which the harness makes when a shell call returns, still records its exit code, and ends at
# the round's end. The round's end signals only its own cgroup, and each signal line names the round and the cause. The
# guard tests run the real call entry and guard with the deadline shortened to 5 s and the stop grace to 2 s, so they
# need CHARLIEBOT_BIN. When IMPROVE_SANDBOX_BIN names the boundary binary, the test also checks that the boundary allows
# the move.
#
# The call entry moves its child between cgroups under the user manager's cgroup tree, so the test re-execs itself in a
# user scope (systemd-run --user --scope) when its own cgroup sits outside user@<uid>.service, as an ssh session's does.
# Every round cgroup the test makes is removed on exit.
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
ENTRY=$SCRIPT_DIR/round-job.sh
CHARLIEBOT_BIN=${CHARLIEBOT_BIN:-}
IMPROVE_SANDBOX_BIN=${IMPROVE_SANDBOX_BIN:-}
case_name=

die() {
  printf 'FAIL %s: %s\n' "${case_name:-setup}" "$*" >&2
  exit 1
}

# round-cgroup.sh reports a failure through the runner's fail and STDERR_PREFIX, so the test defines both before it
# sources the module.
STDERR_PREFIX='improve round job test:'
fail() {
  local code=$1
  shift
  printf '%s %s\n' "$STDERR_PREFIX" "$*" >&2
  exit "$code"
}

# The test's cgroup, as /proc/self/cgroup prints it after `0::`.
current_cgroup() {
  sed -n 's/^0:://p' /proc/self/cgroup
}

# The call entry moves its child between cgroups under the user manager's tree, which needs a cgroup under
# user@<uid>.service. A process outside that tree, such as an ssh session's, re-execs itself in a user scope there.
uid=$(id -u)
if [[ $(current_cgroup) != *"/user@$uid.service"* ]]; then
  if [[ -n ${ROUND_JOB_TEST_IN_SCOPE:-} ]]; then
    die "this test needs a cgroup under user@$uid.service, which systemd-run --user --scope did not give it"
  fi
  runtime=${XDG_RUNTIME_DIR:-/run/user/$uid}
  XDG_RUNTIME_DIR=$runtime ROUND_JOB_TEST_IN_SCOPE=1 DBUS_SESSION_BUS_ADDRESS=unix:path="$runtime/bus" \
    exec systemd-run --user --scope --collect --quiet -- "$BASH" "$SCRIPT_DIR/${BASH_SOURCE[0]##*/}" "$@"
fi

TMP=$(mktemp -d)
ROUND_CGROUP=
cleanup() {
  local status=$?
  if [[ -n $ROUND_CGROUP ]]; then
    round_cgroup_remove || true
  fi
  rm -rf -- "$TMP"
  return "$status"
}
trap cleanup EXIT

# Whether pid runs. A zombie does not count: the round's cgroup.kill leaves a process to its reaper, and a reaper may
# take longer than this check waits.
alive() {
  local stat rest
  stat=$(cat "/proc/$1/stat" 2>/dev/null) || return 1
  rest=${stat##*\)}
  [[ ${rest:1:1} != Z ]]
}

# wait_for_path <path>: wait up to 10 s for the path to exist, and fail when it does not.
wait_for_path() {
  local _
  for _ in $(seq 1 100); do
    [[ -e $1 ]] && return 0
    sleep 0.1
  done
  return 1
}

# The refusal cases need no cgroup.
case_name='the entry refuses an unset cgroup'
marker=$TMP/unset-ran
status=0
( unset CHARLIEBOT_SESSION_CGROUP; "$ENTRY" sh -c "printf ran > '$marker'" ) 2>"$TMP/unset.err" || status=$?
(( status == 2 )) || die "exited $status, want 2"
grep -q 'CHARLIEBOT_SESSION_CGROUP' "$TMP/unset.err" || die "the refusal does not name CHARLIEBOT_SESSION_CGROUP"
[[ ! -e $marker ]] || die 'the job ran without a round cgroup'

case_name='the entry refuses an empty cgroup'
status=0
( unset CHARLIEBOT_SESSION_CGROUP; env CHARLIEBOT_SESSION_CGROUP= "$ENTRY" sh -c "printf ran > '$marker'" ) \
  2>"$TMP/empty.err" || status=$?
(( status == 2 )) || die "exited $status, want 2"
grep -q 'CHARLIEBOT_SESSION_CGROUP' "$TMP/empty.err" || die "the refusal does not name CHARLIEBOT_SESSION_CGROUP"
[[ ! -e $marker ]] || die 'the job ran without a round cgroup'

case_name='the entry refuses a cgroup path that is no directory'
status=0
( unset CHARLIEBOT_SESSION_CGROUP
  env CHARLIEBOT_SESSION_CGROUP="$TMP/no-such-cgroup" "$ENTRY" sh -c "printf ran > '$marker'" ) \
  2>"$TMP/missing.err" || status=$?
(( status == 2 )) || die "exited $status, want 2"
grep -qF "$TMP/no-such-cgroup" "$TMP/missing.err" || die 'the refusal does not name the missing path'
[[ ! -e $marker ]] || die 'the job ran without a round cgroup'

case_name='the entry refuses a directory that is no cgroup'
status=0
( unset CHARLIEBOT_SESSION_CGROUP; env CHARLIEBOT_SESSION_CGROUP="$TMP" "$ENTRY" sh -c "printf ran > '$marker'" ) \
  2>"$TMP/nocgroup.err" || status=$?
(( status == 2 )) || die "exited $status, want 2"
grep -q 'CHARLIEBOT_SESSION_CGROUP' "$TMP/nocgroup.err" || die "the refusal does not name CHARLIEBOT_SESSION_CGROUP"
[[ ! -e $marker ]] || die 'the job ran without a round cgroup'
[[ ! -e $TMP/cgroup.procs ]] || die 'the entry created a cgroup.procs file outside a cgroup'

case_name='the entry refuses a cgroup this user cannot write'
if [[ -w /sys/fs/cgroup/cgroup.procs ]]; then
  printf 'skip %s: this user writes the root cgroup\n' "$case_name" >&2
else
  status=0
  ( unset CHARLIEBOT_SESSION_CGROUP
    env CHARLIEBOT_SESSION_CGROUP=/sys/fs/cgroup "$ENTRY" sh -c "printf ran > '$marker'" ) \
    2>"$TMP/unwritable.err" || status=$?
  (( status == 2 )) || die "exited $status, want 2"
  grep -q 'CHARLIEBOT_SESSION_CGROUP' "$TMP/unwritable.err" || die "the refusal does not name CHARLIEBOT_SESSION_CGROUP"
  [[ ! -e $marker ]] || die 'the job ran without a round cgroup'
fi

[[ -n $CHARLIEBOT_BIN ]] || die 'set CHARLIEBOT_BIN to a charliebot binary; the deadline cases run its call entry'
[[ -x $CHARLIEBOT_BIN ]] || die "CHARLIEBOT_BIN is not executable: $CHARLIEBOT_BIN"

# The runner's fail and STDERR_PREFIX that round-cgroup.sh reads, so the test removes the round cgroup the same way the
# runner does, are defined above. The serve unit stop that the removal calls comes from its own module, sourced first.
source "$SCRIPT_DIR/trial-serve-units.sh"
source "$SCRIPT_DIR/round-cgroup.sh"

case_name='a job started through the entry runs in the round cgroup'
round_cgroup_create "test-$$"
in_cgroup=$TMP/in-cgroup
"$ENTRY" sh -c 'sed -n "s/^0:://p" /proc/self/cgroup' >"$in_cgroup" || die 'the entry could not start the job'
[[ "/sys/fs/cgroup$(cat -- "$in_cgroup")" == "$ROUND_CGROUP" ]] \
  || die "the job ran in $(cat -- "$in_cgroup"), not $ROUND_CGROUP"

# encode_hex: the command as the call entry's --cmd-hex argument.
encode_hex() {
  printf '%s' "$1" | od -An -v -tx1 | tr -d ' \n'
}

case_name='a job started through the entry survives its call deadline'
moved_pid_file=$TMP/moved.pid
rm -f -- "$moved_pid_file"
command=$(printf '%q sleep 120 & echo $! > %q; sleep 120' "$ENTRY" "$moved_pid_file")
status=0
CHARLIEBOT_SESSION_CGROUP=$ROUND_CGROUP "$CHARLIEBOT_BIN" foreground-call \
  --cmd-hex "$(encode_hex "$command")" --deadline-secs 5 --stop-secs 2 \
  >"$TMP/moved.out" 2>"$TMP/moved.err" || status=$?
(( status == 143 )) || die "the call exited $status, want 143 from the deadline; stderr: $(cat "$TMP/moved.err")"
grep -q 'foreground deadline' "$TMP/moved.err" || die 'the call printed no deadline text'
moved_pid=$(cat -- "$moved_pid_file" 2>/dev/null) || die 'the job wrote no pid'
sleep 2
alive "$moved_pid" || die "the deadline ended the moved job $moved_pid"

case_name='a job started in the call cgroup is ended by the call deadline'
old_pid_file=$TMP/old.pid
rm -f -- "$old_pid_file"
command=$(printf 'sleep 120 & echo $! > %q; sleep 120' "$old_pid_file")
status=0
CHARLIEBOT_SESSION_CGROUP=$ROUND_CGROUP "$CHARLIEBOT_BIN" foreground-call \
  --cmd-hex "$(encode_hex "$command")" --deadline-secs 5 --stop-secs 2 \
  >"$TMP/old.out" 2>"$TMP/old.err" || status=$?
(( status == 143 )) || die "the call exited $status, want 143 from the deadline; stderr: $(cat "$TMP/old.err")"
old_pid=$(cat -- "$old_pid_file" 2>/dev/null) || die 'the job wrote no pid'
sleep 3
if alive "$old_pid"; then
  die "the deadline did not end the call-cgroup job $old_pid"
fi

# The launcher stands in for a shell call: it leads its own process group and starts its command in the background, as
# the call's shell does. A command that stays in that group is reached by the group kill, so the cases check that the
# entry moves the command out of it. The job creates its first argument once it runs, and writes its exit code to its
# second argument when it exits.
cat >"$TMP/launcher.sh" <<'EOF'
#!/usr/bin/env bash
# launcher.sh <pid file> <command...>: start the command in the background, write its pid, and wait for it.
pid_file=$1
shift
"$@" &
printf '%s\n' "$!" >"$pid_file"
wait
EOF
cat >"$TMP/job.sh" <<'EOF'
# job.sh <started file> <exit code file> <seconds>: create the started file, sleep, and exit 7.
trap 'printf "%s" "$?" >"$2"' EXIT
: >"$1"
sleep "$3"
exit 7
EOF

case_name='a job outlives the kill of its launcher group and records its exit code'
launch_pid=$TMP/exit-job.pid started=$TMP/exit-job.started code=$TMP/exit-job.code
rm -f -- "$launch_pid" "$started" "$code"
setsid bash "$TMP/launcher.sh" "$launch_pid" "$ENTRY" sh "$TMP/job.sh" "$started" "$code" 2 &
launcher=$!
wait_for_path "$started" || die 'the job did not start'
job=$(cat -- "$launch_pid")
kill -KILL -- "-$launcher" || die "the launcher's process group is gone before the kill"
wait "$launcher" 2>/dev/null || true
alive "$job" || die "the kill of the launcher's process group ended the job $job"
wait_for_path "$code" || die "the job $job wrote no exit code after its launcher's group was killed"
[[ $(cat -- "$code") == 7 ]] || die "the job $job recorded exit code $(cat -- "$code"), want 7"

if [[ -n $IMPROVE_SANDBOX_BIN ]]; then
  case_name='the write boundary allows the move'
  sandbox_home=$TMP/sandbox-home
  mkdir -p -- "$sandbox_home/improve/ux/charlie-bot"
  out=$(HOME=$sandbox_home "$IMPROVE_SANDBOX_BIN" ux --round-cgroup "$ROUND_CGROUP" -- \
    "$ENTRY" sh -c 'sed -n "s/^0:://p" /proc/self/cgroup' 2>"$TMP/boundary.err") \
    || die "the boundary refused the move: $(tail -n 3 "$TMP/boundary.err")"
  [[ "/sys/fs/cgroup$out" == "$ROUND_CGROUP" ]] || die "the sandboxed job ran in $out, not $ROUND_CGROUP"
fi

case_name='round end ends the moved job and removes the round cgroup'
alive "$moved_pid" || die "the moved job $moved_pid ended before the round end"
removed=$ROUND_CGROUP
round_cgroup_remove 2>"$TMP/removed.err"
ROUND_CGROUP=
# The removal names each process it signals with its command line, which the runner keeps in the round's evidence.
grep -q "sent SIGTERM to the process $moved_pid " "$TMP/removed.err" \
  || die "the removal names no process $moved_pid: $(cat -- "$TMP/removed.err")"
grep -q "sent SIGTERM to the process $moved_pid .*: sleep 120" "$TMP/removed.err" \
  || die "the removal does not name the moved job's command line: $(cat -- "$TMP/removed.err")"
sleep 1
if alive "$moved_pid"; then
  die "the moved job $moved_pid outlived the round"
fi
[[ ! -d $removed ]] || die "the round cgroup $removed remains"

# A round's removal signals the leftovers of its own cgroup only. The running round's process sits in its own cgroup, so
# the finished round's removal leaves it alone, and each leftover line names its round and the cause it was left.
case_name='round end signals a finished round leftover and no process of a running round'
round_cgroup_create "running-$$"
running=$ROUND_CGROUP
sleep 120 &
running_pid=$!
printf '%s\n' "$running_pid" >"$running/cgroup.procs"
round_cgroup_create "finished-$$"
finished=$ROUND_CGROUP
sleep 120 &
finished_pid=$!
printf '%s\n' "$finished_pid" >"$finished/cgroup.procs"
status=0
round_cgroup_remove 2>"$TMP/finished.err" || status=$?
ROUND_CGROUP=$running
(( status == 0 )) || die "the finished round's removal exited $status: $(cat -- "$TMP/finished.err")"
leftover="sent SIGTERM to the process $finished_pid that the round left in its cgroup"
leftover+=" .*charliebot-round-finished-$$, because .+: sleep 120"
grep -Eq "$leftover" "$TMP/finished.err" \
  || die "no round and cause for the finished round's leftover: $(cat -- "$TMP/finished.err")"
if grep -q "process $running_pid " "$TMP/finished.err"; then
  die "the finished round's removal named the running round's process $running_pid"
fi
alive "$running_pid" || die "the finished round's removal ended the running round's process $running_pid"
[[ ! -d $finished ]] || die "the finished round cgroup $finished remains"
round_cgroup_remove || die 'the running round cgroup could not be removed'
ROUND_CGROUP=

case_name='round end ends a job that outlived its launcher group'
round_cgroup_create "launcher-$$"
long_pid=$TMP/long-job.pid long_started=$TMP/long-job.started long_code=$TMP/long-job.code
rm -f -- "$long_pid" "$long_started" "$long_code"
setsid bash "$TMP/launcher.sh" "$long_pid" "$ENTRY" sh "$TMP/job.sh" "$long_started" "$long_code" 120 &
launcher=$!
wait_for_path "$long_started" || die 'the long job did not start'
long=$(cat -- "$long_pid")
kill -KILL -- "-$launcher" || die "the launcher's process group is gone before the kill"
wait "$launcher" 2>/dev/null || true
alive "$long" || die "the kill of the launcher's process group ended the long job $long"
removed=$ROUND_CGROUP
round_cgroup_remove 2>"$TMP/launcher-removed.err" \
  || die "the round end could not remove its cgroup: $(cat -- "$TMP/launcher-removed.err")"
ROUND_CGROUP=
grep -q "sent SIGTERM to the process $long " "$TMP/launcher-removed.err" \
  || die "the round end named no process $long: $(cat -- "$TMP/launcher-removed.err")"
sleep 1
if alive "$long"; then
  die "the round end did not end the job $long"
fi
[[ ! -d $removed ]] || die "the round cgroup $removed remains"

printf 'ok: %s\n' "$(basename "$ENTRY")"