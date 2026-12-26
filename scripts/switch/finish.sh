live_capture_stage() {
  local name
  name=$(basename "${LOG%.log}")
  CHARLIEBOT_ACCESS_KEY="$KEY" "$SCRIPT_DIR/live-capture.sh" "$PORT" "$LOG_DIR/live-screenshots/$name"
}

finish_switch() {
  local head summary
  head="$(git -C "$REPO_ROOT" rev-parse --short HEAD)"
  summary="$(cleanup_summary)$(skill_sync_summary)"
  log_missing_settings
  if [ "$DIED_RUNS" -gt 0 ]; then
    log "SWITCH COMPLETE, BUT A RECORDED RUN DIED DURING THE SWITCH: $WANT serves port $PORT; clone at $head; $summary"
    exit 4
  else
    log "SWITCH COMPLETE: $WANT serves port $PORT; clone at $head; $summary"
  fi
  exit 0
}
