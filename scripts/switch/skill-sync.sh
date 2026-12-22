# The skill sync a finished switch runs: scripts/switch-server.sh sources this file and calls sync_skills on each
# path that leaves a release serving, once that server answers and its checks have their verdict. It reads the switch's globals (REPO_ROOT, WANT) and calls its
# log.
#
# scripts/sync-skills.sh brings the agent skill directories in line with the release the switch leaves live. The
# switch calls the runtime clone's copy, not the exported tree's: the export holds scripts/ alone, and only the
# clone's copy sees the live commit's skills/. A switch back runs the same step through the previous release's own
# tree, so the directories follow the release that serves after the rollback too.
#
# A failed sync never changes the switch's verdict, as a check cleanup's leftover never does: sync_skills logs a
# warning and records SKILL_SYNC_NOTE, which skill_sync_summary prints as the final line's clause.

# SKILL_SYNC_NOTE: the clause the switch's final line adds when the sync failed; empty when it passed or never ran.
SKILL_SYNC_NOTE=""

# sync_skills: runs the clone's sync-skills.sh and returns 0 whatever it answers. The script's own output goes to
# the switch log as it writes it.
sync_skills() {
  local rc=0
  "$REPO_ROOT/scripts/sync-skills.sh" || rc=$?
  if [ "$rc" -eq 0 ]; then
    SKILL_SYNC_NOTE=""
    log "skill sync: the agent skill directories match $WANT"
  else
    SKILL_SYNC_NOTE="; skill sync failed (exit $rc)"
    log "WARNING: skill sync failed with exit $rc; the agent skill directories may not match $WANT;" \
      "run $REPO_ROOT/scripts/sync-skills.sh by hand to bring them in line"
  fi
}

# skill_sync_summary: the clause the switch's final line ends with beside cleanup_summary's; empty when the sync
# passed or never ran.
skill_sync_summary() {
  [ -z "$SKILL_SYNC_NOTE" ] || echo "$SKILL_SYNC_NOTE"
}
