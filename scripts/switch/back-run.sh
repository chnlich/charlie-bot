# The switch back's hand-off: the previous release's own switch runs the switch back. Sourced by switch-server.sh, which
# calls switch_back_run from its switch_back once a forward switch has stopped the old server.
#
#   switch_back_run PREV_SHA
#
# The previous commit's scripts tree, with the files outside scripts/ that it reads, is exported beside the runtime
# clone by scripts/switch/target-tree.sh, and that tree's switch-server.sh runs `rust PREV_SHA` with the forward
# switch's log and pane. Its moves, its preflight and its readback are therefore the previous commit's, for an
# automatic switch back and a manual one alike. The forward run keeps the host release lock while it waits for the
# back run. The back run uses the same lock API at a per-run path under WORK, so another release or switch cannot
# enter during the hand-off.
#
# The back run carries CHARLIEBOT_SWITCH_BACK_RUN=1. A switch that runs as a back run fails with exit 3 instead of
# handing off again, so two releases that each fail their checks cannot pass the switch between them. Its disk gate
# is skipped, because the previous release starts from a page cache the new release's start has just filled.
#
# The back run drops CHARLIEBOT_RUN_TOKEN. The forward switch already passed the caller check under that token before it
# stopped the old server. The check would now ask the new server, which may be down, and refuse a switch whose right the
# forward run has already proved. A direct call of the switch keeps its token, so its own caller check still runs.
#
# The forward switch restores its --config backup before this hand-off (switch_back), so the back run checks the home
# the previous release ran on. CHARLIEBOT_SWITCH_SERVED_CONFIG names the file the new release served on, for the start
# of that release after a failed `state copy` (scripts/switch/state-copy.sh). It is an environment variable because the
# back run is an older release's script, which ignores a variable it does not know and refuses an unknown flag. When the back run fails while the new server keeps serving, the forward switch restores
# the new config before it exits.
#
# Exit: 2 when the back run succeeds, which is the switch back's verdict; 5 when the back run refuses the home or
# fails before it stops the new server and the new server keeps serving; 3 when the back run fails after the port
# may have no server. The back run's log lines are its own: they name the commit whose tree ran them.
switch_back_run() {
  local prev_sha=$1 rc new_config=""
  # The restored backup is in place now; a back run whose `state copy` fails starts the new release again, on this one.
  [ "$CONFIG_INSTALLED" != 1 ] || new_config="$WORK/new-config"
  env -u CHARLIEBOT_RUN_TOKEN CHARLIEBOT_RELEASE_LOCK="$WORK/switch-back.release.lock" CHARLIEBOT_SWITCH_BACK_RUN=1 \
    CHARLIEBOT_SWITCH_SERVED_CONFIG="$new_config" \
    bash "$SCRIPT_DIR/switch/target-tree.sh" "$REPO_ROOT" "$prev_sha" "$LOG" rust "$prev_sha" --pane "$PANE"
  rc=$?
  # A model check (6) or an older release's failed or pending capture (7 or 8) leaves it serving.
  if [[ $rc == 0 || $rc == 6 || $rc == 7 || $rc == 8 ]]; then
    if [ "$rc" -ne 0 ]; then
      log "the previous release's switch exited $rc; see its check results above"
    fi
    log_missing_settings
    log "switched back: rust $prev_sha serves port $PORT; clone at $(git -C "$REPO_ROOT" rev-parse --short HEAD)$(state_copy_note)"
    exit 2
  fi
  if new_serving; then
    config_restore_new || back_failed "could not restore the new release's config after the back run refused"
    sync_skills
    log_missing_settings
    log "SWITCH CHECK FAILED, NEW RELEASE KEEPS SERVING: $FAILURE; $WANT serves port $PORT$(skill_sync_summary)$(state_copy_note)"
    exit 5
  fi
  back_failed "the switch back of rust $prev_sha exited $rc; its lines above name the refusal"
}
