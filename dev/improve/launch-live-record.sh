#!/usr/bin/env bash
# The live sessions record of a launch, as one stamped step. remote-launch.sh runs it after the in-flight
# list, not beside it: the list's owner pagination restarts when the task tree changes during it, and a walk
# running alongside widens that window.
#
# A failed record prints its failure text and sends no record; the round still starts. The text is in the failure
# directory's live-sessions.stderr. A stamp that cannot be read or written stops the launch (launch-steps.sh).
#
# Sourced: the file defines a function and runs nothing. The launcher sources it beside itself, after live-sessions.sh
# and launch-steps.sh.

# launch_live_record <payload> <failure dir>: write the live record to <payload>/live-sessions.tsv and stamp the step in
# <payload>/launch-steps.log, with the walks the record made (walks=N, so a restart shows). The record's stderr goes to
# <failure dir>/live-sessions.stderr.
launch_live_record() {
  local payload=$1 failure_dir=$2 started status=0
  started=$(launch_stamp_start)
  live_sessions_record "$payload/live-sessions.tsv" 2>"$failure_dir/live-sessions.stderr" || status=$?
  launch_stamp_end "$payload/launch-steps.log" live-sessions "$started" "walks=$live_sessions_walks"
  if (( status != 0 )); then
    cat -- "$failure_dir/live-sessions.stderr" >&2
    printf '%s no live sessions record was sent for this round; the failure text is in %s\n' \
      "$STDERR_PREFIX" "$failure_dir/live-sessions.stderr" >&2
  fi
}
