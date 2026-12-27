#!/usr/bin/env bash
# Runs the parallel path of the launch's reads (launch-parallel.sh) on plain functions and on one empty git repository:
# the switch reads its values and refuses the rest; run_each_in_order keeps at most PARALLEL_JOB_LIMIT subshells alive,
# starts the next item when one ends, prints each item's output in item order whatever order the processes finish in,
# starts no item after a failure, returns the status of the first failing item in item order, and removes its directory;
# a worker whose check fails stops the run with that status, also under the `||` that the callers put on the call; a
# failed move in a worker that writes a pack stops the run with its message and keeps no pack; and an output that cannot
# be read when the run prints it stops the run with its message.
#
# The failure cases hold the items that share a slot with the failing one until the run has reaped it (wait_for_reap),
# so the order of the run's steps is forced and the case is not timing-dependent. A case that needs a later item to run
# also holds the failing item until that item has started (FAIL_AFTER).
#
#   dev/improve/launch-parallel.test.sh
set -euo pipefail

KIT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
TMP_ROOT=$(mktemp -d)
trap 'rm -rf -- "$TMP_ROOT"' EXIT
export TMPDIR=$TMP_ROOT
export GIT_CONFIG_GLOBAL=$TMP_ROOT/gitconfig GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME=test GIT_AUTHOR_EMAIL=test@example.invalid
export GIT_COMMITTER_NAME=test GIT_COMMITTER_EMAIL=test@example.invalid
: >"$GIT_CONFIG_GLOBAL"

source "$KIT_DIR/launch-parallel.sh"

# job_pid: set job_pid to the process id of this item's subshell. Bash's $BASHPID is stable inside the subshell.
job_pid() {
  job_pid=$BASHPID
}

# wait_for_reap <item>: return once the job process for item <item> has ended. The item wrote its pid to pid-<item>. The
# exit trap writes its report before the shell ends. A process that has ended but waits for its parent still answers
# kill -0, so the poll ends only after the parent's shell has reaped it. The poll gives up after 2 s and returns 1.
wait_for_reap() {
  local n=0 pid
  while [[ ! -s $TMP_ROOT/pid-$1 ]]; do
    (( n < 400 )) || return 1
    sleep 0.005
    n=$((n + 1))
  done
  pid=$(cat -- "$TMP_ROOT/pid-$1")
  while kill -0 "$pid" 2>/dev/null; do
    (( n < 400 )) || return 1
    sleep 0.005
    n=$((n + 1))
  done
}

# clear_markers: remove the markers of the jobs of earlier cases, so a case reads only its own jobs' markers. A stale
# pid-<item> would make wait_for_reap return before the job it names has ended.
clear_markers() {
  rm -f -- "$TMP_ROOT"/ran-* "$TMP_ROOT"/ended-* "$TMP_ROOT"/pid-* "$TMP_ROOT"/live-* "$TMP_ROOT"/alive-* \
    "$TMP_ROOT"/started-*
}

# The job of the order and failure cases: each item leaves a marker that it ran, prints its name on stdout and on
# stderr, and exits 3 for the item named by FAIL_ITEM. When FAIL_ITEM is set, every other item waits for the reap of
# FAIL_ITEM's subshell before it ends, so no slot frees before the run has seen the failure. When FAIL_AFTER is set,
# FAIL_ITEM fails only after item FAIL_AFTER has started, and exits 1 if that takes more than about 2 s. Each item that
# does not fail ends with its ended marker.
mark_job() {
  local n=0
  job_pid
  printf '%s\n' "$job_pid" >"$TMP_ROOT/pid-$1"
  : >"$TMP_ROOT/ran-$1"
  printf 'out%s\n' "$1"
  printf 'err%s\n' "$1" >&2
  if [[ $1 == "${FAIL_ITEM-}" ]]; then
    if [[ -n ${FAIL_AFTER-} ]]; then
      while [[ ! -e $TMP_ROOT/ran-$FAIL_AFTER ]] && (( n < 400 )); do
        sleep 0.005
        n=$((n + 1))
      done
      [[ -e $TMP_ROOT/ran-$FAIL_AFTER ]] || exit 1
    fi
    exit 3
  fi
  if [[ -n ${FAIL_ITEM-} ]]; then
    wait_for_reap "$FAIL_ITEM" || exit 1
  fi
  : >"$TMP_ROOT/ended-$1"
}

# The job of the start-order case: item 1 ends only after item 9 has started. A run that waits for its whole first slot
# group before it starts item 9 leaves item 1 waiting, and item 1 fails at its 1 s bound. Each item records how many
# jobs were alive at its start, its own marker included, so the case can check that the run never had more than
# PARALLEL_JOB_LIMIT alive.
slow_first_job() {
  local n=0 alive=()
  shopt -s nullglob
  : >"$TMP_ROOT/live-$1"
  if [[ $1 == 1 ]]; then trap 'rm -f -- "$TMP_ROOT/live-1"' EXIT; fi
  alive=("$TMP_ROOT"/live-*)
  printf '%s\n' "${#alive[@]}" >"$TMP_ROOT/alive-$1"
  if [[ $1 == 1 ]]; then
    while [[ ! -e $TMP_ROOT/started-9 ]] && (( n < 100 )); do
      sleep 0.01
      n=$((n + 1))
    done
    [[ -e $TMP_ROOT/started-9 ]] || exit 1
  fi
  : >"$TMP_ROOT/started-$1"
  printf 'out%s\n' "$1"
  rm -f -- "$TMP_ROOT/live-$1"
}

# The job of the first-failure case. Item 4 exits 5 at once. Items 1 to 3 wait for its reap, then item 3 exits 3 and
# items 1 and 2 exit 0. The run learns of item 4's failure first, and the status it returns is item 3's, the first
# failing item in item order.
status_job() {
  job_pid
  printf '%s\n' "$job_pid" >"$TMP_ROOT/pid-$1"
  : >"$TMP_ROOT/ran-$1"
  printf 'out%s\n' "$1"
  printf 'err%s\n' "$1" >&2
  if [[ $1 == 4 ]]; then
    exit 5
  fi
  wait_for_reap 4 || exit 1
  if [[ $1 == 3 ]]; then
    exit 3
  fi
}

# job_exit_trap_failure: replace the pool's completion trap, then fail. The parent must recover the job's exit status.
job_exit_trap_failure() {
  trap ':' EXIT
  exit 6
}

# kill_self_job: kill the item's subshell before it can write a completion report. The pool must return the signal status
# instead of waiting on the completion pipe forever.
kill_self_job() {
  kill -KILL "$BASHPID"
}

# The job of the completion-order case: item first waits, up to about 5 s, for item second to finish, so second ends
# before first and the output must still come in item order.
late_job() {
  local n=0
  if [[ $1 == first ]]; then
    while (( n < 500 )) && [[ ! -e $TMP_ROOT/second-done ]]; do
      sleep 0.01
      n=$((n + 1))
    done
    [[ -e $TMP_ROOT/second-done ]] || exit 1
  else
    : >"$TMP_ROOT/second-done"
  fi
  printf '%s\n' "$1"
}

# The job of the failure case: the cat of a missing file fails, and the job checks it and exits 4. Its last line never
# prints.
checked_job() {
  printf 'out%s\n' "$1"
  cat -- "$TMP_ROOT/missing-$1" || exit 4
  printf 'after%s\n' "$1"
}

# The job of the read case: it replaces its own output file, which is its standard output, with a directory of the same
# name, then writes. Its bytes go to the unlinked file, and the run's read of the name finds the directory.
replaced_output_job() {
  local fd_path target
  # The path is expanded here: inside $(...) $BASHPID names the child that the substitution starts.
  fd_path="/proc/$BASHPID/fd/1"
  target=$(readlink "$fd_path")
  rm -f -- "$target"
  mkdir -- "$target"
  printf 'out%s\n' "$1"
}

# The job of the move case: it writes the pack of the commit it names through the function under test.
bundle_job() {
  parallel_bundle_local_tip "$REPO" "$1"
}

fail() {
  printf 'launch-parallel test %s: %s\n' "$CASE" "$*" >&2
  exit 1
}

# The switch is on when unset, 1 or true, off for 0 or false, and any other value, empty included, stops the launch.
CASE=switch-values
( unset IMPROVE_LAUNCH_PARALLEL; launch_parallel_on ) || fail "an unset switch does not turn the parallel path on"
for value in 1 true; do
  ( IMPROVE_LAUNCH_PARALLEL=$value launch_parallel_on ) || fail "$value does not turn the parallel path on"
done
for value in 0 false; do
  if ( IMPROVE_LAUNCH_PARALLEL=$value launch_parallel_on ); then
    fail "$value does not turn the parallel path off"
  fi
done
for value in yes '' 2; do
  status=0
  msg=$(IMPROVE_LAUNCH_PARALLEL=$value launch_parallel_on 2>&1) || status=$?
  (( status == 1 )) || fail "the value '$value' returned $status, want 1"
  [[ $msg == *IMPROVE_LAUNCH_PARALLEL* ]] || fail "the refusal of '$value' names no switch: $msg"
done
printf 'ok %s\n' "$CASE"

# Three items on two slots: the output and the stderr of all three items come in item order.
CASE=more-items-than-slots-keep-item-order
PARALLEL_JOB_LIMIT=2
out=$(run_each_in_order mark_job a b c 2>"$TMP_ROOT/err") || fail "the run exited $?"
[[ $out == $'outa\noutb\noutc' ]] || fail "the output is out of order: $out"
[[ $(cat -- "$TMP_ROOT/err") == $'erra\nerrb\nerrc' ]] || fail "the stderr is out of order"
printf 'ok %s\n' "$CASE"

# Nine items on eight slots, and item 1 is slow: item 9 starts before item 1 ends. The output is in item order, and no
# job saw more jobs alive than the limit.
CASE=a-later-item-starts-before-a-slow-item-ends
clear_markers
PARALLEL_JOB_LIMIT=8
out=$(run_each_in_order slow_first_job 1 2 3 4 5 6 7 8 9) || fail "the run exited $?"
[[ $out == "$(printf 'out%s\n' 1 2 3 4 5 6 7 8 9)" ]] || fail "the output is out of order: $out"
peak=$(cat -- "$TMP_ROOT"/alive-* | sort -n | tail -n 1)
(( peak <= PARALLEL_JOB_LIMIT )) || fail "$peak jobs were alive at once, the limit is $PARALLEL_JOB_LIMIT"
printf 'ok %s\n' "$CASE"

# Six items on four slots, and the middle item 4 fails first. No item after 4 starts, and the status is item 3's, the
# first failing item in item order: item 4 failed earlier, but item 3 is the first in item order.
CASE=middle-failure-returns-the-first-failing-item-status
clear_markers
PARALLEL_JOB_LIMIT=4
status=0
out=$(run_each_in_order status_job 1 2 3 4 5 6 2>"$TMP_ROOT/err") || status=$?
(( status == 3 )) || fail "the run returned $status, want 3, the status of item 3"
[[ $out == $'out1\nout2\nout3' ]] || fail "the output is not the items up to item 3: $out"
[[ $(cat -- "$TMP_ROOT/err") == $'err1\nerr2\nerr3' ]] || fail "the stderr is not the items up to item 3"
[[ -e $TMP_ROOT/ran-4 ]] || fail "item 4 did not run"
[[ ! -e $TMP_ROOT/ran-5 && ! -e $TMP_ROOT/ran-6 ]] || fail "an item after the failure started"
printf 'ok %s\n' "$CASE"

# A job's own EXIT trap can replace the pool's reporter; its wait status still determines the failure.
CASE=job-exit-trap-failure-keeps-its-status
PARALLEL_JOB_LIMIT=1
status=0
out=$(run_each_in_order job_exit_trap_failure only 2>"$TMP_ROOT/err") || status=$?
(( status == 6 )) || fail "the run returned $status, want 6 for an item that set its own EXIT trap"
[[ -z $out ]] || fail "the failing item's output was not empty: $out"
printf 'ok %s\n' "$CASE"

# A killed item cannot report through the completion pipe; its wait status still ends the pool.
CASE=killed-item-returns-its-status
PARALLEL_JOB_LIMIT=1
status=0
out=$(run_each_in_order kill_self_job only 2>"$TMP_ROOT/err") || status=$?
(( status == 137 )) || fail "the run returned $status, want 137 for a killed item"
[[ -z $out ]] || fail "the killed item's output was not empty: $out"
printf 'ok %s\n' "$CASE"

# The first item finishes after the second, and the output still comes in item order.
CASE=completion-order-is-not-output-order
PARALLEL_JOB_LIMIT=8
out=$(run_each_in_order late_job first second) || fail "the run exited $?"
[[ $out == $'first\nsecond' ]] || fail "the output follows the finish order: $out"
printf 'ok %s\n' "$CASE"

# Items 1 to 4 on two slots, and item 2 fails. Item 1 ends only after item 2's process has been reaped, so no slot frees
# before the failure: the output and the stderr of items 1 and 2 print, and items 3 and 4 do not start.
CASE=failure-starts-no-later-item
clear_markers
PARALLEL_JOB_LIMIT=2
status=0
out=$(FAIL_ITEM=2 run_each_in_order mark_job 1 2 3 4 2>"$TMP_ROOT/err") || status=$?
(( status == 3 )) || fail "the run returned $status, want 3"
[[ $out == $'out1\nout2' ]] || fail "the output is not the items up to the failure: $out"
[[ $(cat -- "$TMP_ROOT/err") == $'err1\nerr2' ]] || fail "the stderr is not the items up to the failure"
[[ ! -e $TMP_ROOT/ran-3 ]] || fail "an item after the failure started"
printf 'ok %s\n' "$CASE"

# Item x fails on a slot of two, after its sibling y has started. y waits for the reap of x, then runs to its end and
# prints nothing, and z does not start.
CASE=failing-sibling-runs-to-its-end
clear_markers
PARALLEL_JOB_LIMIT=2
status=0
out=$(FAIL_ITEM=x FAIL_AFTER=y run_each_in_order mark_job x y z 2>"$TMP_ROOT/err") || status=$?
(( status == 3 )) || fail "the run returned $status, want 3"
[[ $out == outx ]] || fail "the output is not the failing item's: $out"
[[ $(cat -- "$TMP_ROOT/err") == errx ]] || fail "the stderr is not the failing item's"
[[ -e $TMP_ROOT/ended-y ]] || fail "the sibling of the failing item did not run to its end"
[[ ! -e $TMP_ROOT/ran-z ]] || fail "an item after the failure started"
printf 'ok %s\n' "$CASE"

# A worker whose check fails exits with that status, and the run returns it, even though the run's caller ignores errexit
# (the `||` below). The message prints, and the output after the failing check does not.
CASE=failed-worker-check-stops-the-run
PARALLEL_JOB_LIMIT=2
status=0
out=$(run_each_in_order checked_job a b c 2>"$TMP_ROOT/err") || status=$?
(( status == 4 )) || fail "the run returned $status, want the worker's 4"
[[ $out == outa ]] || fail "the output is not the first item's up to its failure: $out"
[[ $out != *after* ]] || fail "the output continued past the failed check: $out"
grep -qF -- "missing-a" "$TMP_ROOT/err" || fail "the failure's message did not print: $(cat -- "$TMP_ROOT/err")"
printf 'ok %s\n' "$CASE"

# An empty list runs nothing and succeeds.
CASE=empty-list-runs-nothing
out=$(run_each_in_order mark_job) || fail "the run exited $?"
[[ -z $out ]] || fail "the run printed $out"
printf 'ok %s\n' "$CASE"

# A failed move in a worker that writes a pack stops the run with the move's message, and keeps no pack. The move is
# replaced by a function, which the worker's subshell inherits. The repository holds one commit that main names, so the
# pack is empty and the only step that can fail after it is the move.
CASE=failed-move-stops-the-run
REPO=$TMP_ROOT/repo
git init -q "$REPO"
empty_tree=$(git -C "$REPO" mktree </dev/null)
tip=$(git -C "$REPO" commit-tree "$empty_tree" -m tip)
git -C "$REPO" update-ref refs/heads/main "$tip"
main_ref=main
branch_origin_tip=
INFLIGHT_LOCAL_ONLY_DIR=$TMP_ROOT/packs
mkdir -p -- "$INFLIGHT_LOCAL_ONLY_DIR"
mv() { return 1; }
status=0
out=$(run_each_in_order bundle_job "$tip" 2>"$TMP_ROOT/err") || status=$?
unset -f mv
(( status != 0 )) || fail "a failed move left the run at 0"
grep -qF -- "cannot keep the objects of local-only commit $tip" "$TMP_ROOT/err" \
  || fail "the failed move names no message: $(cat -- "$TMP_ROOT/err")"
[[ ! -e $INFLIGHT_LOCAL_ONLY_DIR/$tip.pack ]] || fail "a pack was kept after the failed move"
printf 'ok %s\n' "$CASE"

# A job whose output cannot be read when the run prints it stops the run with the read's message and a non-zero status.
# The job replaces its own output file with a directory of that name, then writes; the read of that file fails, and
# the builtin read this case replaced passed that failure as an empty output with status 0.
CASE=read-failure-stops-the-run
PARALLEL_JOB_LIMIT=2
status=0
out=$(run_each_in_order replaced_output_job a 2>"$TMP_ROOT/err") || status=$?
(( status != 0 )) || fail "an unreadable output passed with status 0 and output '$out'"
[[ -z $out ]] || fail "the output of the unreadable item printed: $out"
grep -qF -- "cannot read the output of a parallel run" "$TMP_ROOT/err" \
  || fail "the failed read names no message: $(cat -- "$TMP_ROOT/err")"
printf 'ok %s\n' "$CASE"

# No run leaves its directory behind, the failing runs included.
CASE=run-directories-are-removed
leftover=$(find "$TMP_ROOT" -mindepth 1 -maxdepth 1 -name 'improve-parallel.*' -print)
[[ -z $leftover ]] || fail "a run left its directory: $leftover"
printf 'ok %s\n' "$CASE"
