# free_release_lock: the switch is over once the new release is proven, so the capture stage that follows holds no
# release lock. Closing the lock's descriptor frees the flock before this process exits.
free_release_lock() {
  local lock fd
  release_lock_release
  RELEASE_LOCK_MINE=0
  lock="$(readlink -f "$RELEASE_LOCK_FILE")"
  for fd in /proc/$$/fd/*; do
    [ "$(readlink "$fd")" = "$lock" ] || continue
    fd=${fd##*/}
    exec {fd}>&-
  done
}

# live_capture_stage: capture and judge the View commits of OLD_SHA..TARGET_SHA against the new server. The stage is
# `scripts/live-capture.sh`, which a rerun runs too, so the switch and a rerun share one code path. Its output goes to
# this switch's log. It exits 7 when a commit failed and 8 when its judge waits for a live run; the caller keeps the new
# release serving either way.
live_capture_stage() {
  CHARLIEBOT_REPO_ROOT="$REPO_ROOT" CHARLIEBOT_HOME="$HOME_DIR" CHARLIEBOT_LOG_DIR="$LOG_DIR" \
    "$SCRIPT_DIR/live-capture.sh" --release "$RELEASE_DIR" --name "$(basename "${LOG%.log}")" "$OLD_SHA" "$TARGET_SHA"
}

finish_switch() {
  local head summary
  head="$(git -C "$REPO_ROOT" rev-parse --short HEAD)"
  summary="$(cleanup_summary)$(skill_sync_summary)"
  if [ "$DIED_RUNS" -gt 0 ]; then
    log "SWITCH COMPLETE, BUT A RECORDED RUN DIED DURING THE SWITCH: $WANT serves port $PORT; clone at $head; $summary"
  else
    log "SWITCH COMPLETE: $WANT serves port $PORT; clone at $head; $summary"
  fi
  free_release_lock
  live_capture_stage
  local capture_rc=$?
  if [ "$capture_rc" -ne 0 ] && [ "$capture_rc" -ne 8 ]; then
    log "live capture stage failed; the new release keeps serving, nothing is switched back; $summary"
    exit 7
  fi
  if [ "$DIED_RUNS" -gt 0 ]; then
    log "live capture stage done; a recorded run died during the switch; $summary"
    exit 4
  fi
  if [ "$capture_rc" -eq 8 ]; then
    log "SWITCH COMPLETE, LIVE JUDGE PENDING: $WANT serves port $PORT; clone at $head;" \
      "the judge waits for a live run; $summary"
    exit 8
  fi
  log "live capture stage done: $WANT serves port $PORT; $summary"
  exit 0
}
