#!/usr/bin/env bash
# Runs the parallel path of the launch's reads (launch-parallel.sh) on plain functions and on one empty git repository:
# the switch reads its values and refuses the rest; run_each_in_order prints each item's output in item order whatever
# order the processes finish in, stops at a failing item, returns that item's status, and removes its directory; a
# worker whose check fails stops the run with that status, also under the `||` that the callers put on the call; a
# failed move in a worker that writes a pack stops the run with its message and keeps no pack; and an output that cannot
# be read when the run prints it stops the run with its message.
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

# The job of the order and failure cases: each item leaves a marker that it ran, prints its name on stdout and on
# stderr, and exits 3 for the item named by FAIL_ITEM.
mark_job() {
  : >"$TMP_ROOT/ran-$1"
  printf 'out%s\n' "$1"
  printf 'err%s\n' "$1" >&2
  if [[ $1 == "${FAIL_ITEM-}" ]]; then
    exit 3
  fi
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

# Three items in two waves, of two and of one: the output and the stderr of all three items come in item order.
CASE=waves-keep-item-order
PARALLEL_JOB_LIMIT=2
out=$(run_each_in_order mark_job a b c 2>"$TMP_ROOT/err") || fail "the run exited $?"
[[ $out == $'outa\noutb\noutc' ]] || fail "the output is out of order: $out"
[[ $(cat -- "$TMP_ROOT/err") == $'erra\nerrb\nerrc' ]] || fail "the stderr is out of order"
printf 'ok %s\n' "$CASE"

# The first item finishes after the second, and the output still comes in item order.
CASE=completion-order-is-not-output-order
PARALLEL_JOB_LIMIT=8
out=$(run_each_in_order late_job first second) || fail "the run exited $?"
[[ $out == $'first\nsecond' ]] || fail "the output follows the finish order: $out"
printf 'ok %s\n' "$CASE"

# The item two fails in the first wave of two. Its output and its stderr print, the item before it prints, and the
# second wave, of items three and four, does not start.
CASE=failure-stops-the-later-waves
PARALLEL_JOB_LIMIT=2
status=0
out=$(FAIL_ITEM=2 run_each_in_order mark_job 1 2 3 4 2>"$TMP_ROOT/err") || status=$?
(( status == 3 )) || fail "the run returned $status, want 3"
[[ $out == $'out1\nout2' ]] || fail "the output is not the items up to the failure: $out"
[[ $(cat -- "$TMP_ROOT/err") == $'err1\nerr2' ]] || fail "the stderr is not the items up to the failure"
[[ ! -e $TMP_ROOT/ran-3 ]] || fail "the wave after the failure started"
printf 'ok %s\n' "$CASE"

# The item x fails in a wave of two. Its sibling y runs to its end but prints nothing, and the wave of z does not start.
CASE=failing-wave-sibling-runs-to-its-end
PARALLEL_JOB_LIMIT=2
status=0
out=$(FAIL_ITEM=x run_each_in_order mark_job x y z 2>"$TMP_ROOT/err") || status=$?
(( status == 3 )) || fail "the run returned $status, want 3"
[[ $out == outx ]] || fail "the output is not the failing item's: $out"
[[ $(cat -- "$TMP_ROOT/err") == errx ]] || fail "the stderr is not the failing item's"
[[ -e $TMP_ROOT/ran-y ]] || fail "the sibling of the failing item did not run to its end"
[[ ! -e $TMP_ROOT/ran-z ]] || fail "the wave after the failure started"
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
