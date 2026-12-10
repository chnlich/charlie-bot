#!/usr/bin/env bash
# The runner's module checks. A module under dev/ ships dev/<module>/remote-run-check.sh when a command it owns needs a
# check on the tree before the tree is synced. The runner names no module: it runs every such check, and each check
# decides for itself whether the command is its own.
#
# The checks come from this runner's checkout, not from the synced tree, so a tree that predates a check still meets
# it. Each check gets: <sync root> <tree commit> <command> [args...]. The tree commit is the caller's HEAD, empty when
# the tree has no origin. A check exits 0 to let the run go on. Any other status stops the run with exit 2, after the
# check has printed its message on stderr.
#
# Sourced by run.sh after common.sh.

# remote_run_module_checks <sync root> <command> [args...]: run each module check on the tree that the sync would upload.
remote_run_module_checks() {
  local sync_root=$1 check
  shift
  remote_run_read_origin
  for check in "$REMOTE_RUN_SCRIPT_DIR"/../*/remote-run-check.sh; do
    if ! "$check" "$sync_root" "$REMOTE_RUN_ORIGIN_COMMIT" "$@"; then
      exit 2
    fi
  done
}
