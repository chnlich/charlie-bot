# The cleanup that follows a check's verdict: the stop of a check session's open runs, the removal of the delegation
# check's worktree, and the archive of a check session. scripts/switch-server.sh sources this file, and it calls the
# check functions (check_clock, check_archive, check_clear_runs, check_log) and delegation_remove_worktree.
#
# A cleanup step that fails or gets no answer is retried until PROBE_CANCEL_WAIT_S passes. A step that still fails
# leaves its session over: cleanup_step logs a warning that names the session and the command that archives it, and
# records the leftover for the switch's final line (cleanup_summary). A leftover never changes a check's verdict.
# The run decides the verdict, so a run that failed still switches back, and a run that passed keeps its release.

# CLEANUP_LEFT: the leftovers of this switch, one "session (step)" entry each, joined by "; ".
CLEANUP_LEFT=""

# cleanup_step STEP SESSION FUNC: runs FUNC with the step's end, PROBE_CANCEL_WAIT_S from now, and retries it once a
# second until it succeeds or the end passes. FUNC takes the end as its one argument. A step that does not succeed
# records the leftover and logs the warning, and returns 1. The caller does not change its verdict on that return.
cleanup_step() {
  local step=$1 session=$2 func=$3 end
  end=$(($(check_clock) + PROBE_CANCEL_WAIT_S * 1000000))
  while :; do
    "$func" "$end" && return 0
    [ "$(check_clock)" -lt "$end" ] || break
    sleep 1
  done
  CLEANUP_LEFT+="${CLEANUP_LEFT:+; }$session ($step)"
  log "WARNING: check cleanup left over: the $step of session $session did not finish after retrying" \
    "for ${PROBE_CANCEL_WAIT_S}s; to archive the session, run: charliebot session archive $session"
  return 1
}

# delegation_clear_and_remove END: the delegation check's cleanup step for its task session. It stops the session's open
# runs, then removes the worktree unless a live run keeps it. CHECK_SESSION names the task session.
delegation_clear_and_remove() {
  check_clear_runs "$1" && delegation_remove_worktree
}

# cleanup_summary: the clause the switch's final line ends with, which says whether a cleanup is left over.
cleanup_summary() {
  if [ -z "$CLEANUP_LEFT" ]; then
    echo "check cleanup left over: none"
  else
    echo "check cleanup left over: $CLEANUP_LEFT"
  fi
}
