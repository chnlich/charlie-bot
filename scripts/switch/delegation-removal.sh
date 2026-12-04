# The delegation check's removal step: scripts/switch-server.sh sources this file, as it sources
# scripts/switch/live-runs.sh. It reads the check session's live-run state at the moment of removal, so a run that
# starts after the check's clear pass keeps its worktree. It calls the switch's api, its helper readers
# (newest_run_fields, run_states), run_ended, check_log and REPO_ROOT, and sets LIVE_RUN, CHECK_RUN, REMOVE_WORKTREE
# and REMOVE_BRANCH.
#
#   delegation_read_removal       the live run of the session and the newest run's removal fields, at removal time
#   delegation_remove_worktree    removes the newest run's worktree and branch unless a live run keeps them

# delegation_read_removal: reads the check session's runs at the moment of removal, the last read before the worktree
# goes. A session's runs share its worktree, so the first run that has not ended sets LIVE_RUN, and that run keeps the
# worktree. CHECK_RUN takes the newest run, and REMOVE_WORKTREE and REMOVE_BRANCH take the fields that run names. A run
# the server starts after this read is not seen by it. A read that fails returns 1, and the caller removes nothing.
delegation_read_removal() {
  local fields runs run_id state
  LIVE_RUN=""
  CHECK_RUN=""
  api GET "/api/sessions/$CHECK_SESSION/runs?order=desc&limit=500"
  [ "$API_STATUS" = 200 ] || {
    check_log "listing the runs answered $API_STATUS before the removal; removed nothing"
    return 1
  }
  fields="$(newest_run_fields worktree_path branch_name)" || {
    check_log "could not read the newest run before the removal; removed nothing"
    return 1
  }
  runs="$(run_states)" || {
    check_log "could not read the runs' states before the removal; removed nothing"
    return 1
  }
  while read -r run_id state; do
    [ -n "$CHECK_RUN" ] || CHECK_RUN=$run_id
    if ! run_ended "$state"; then
      LIVE_RUN=$run_id
      break
    fi
  done <<<"$runs"
  IFS=$'\x1f' read -r REMOVE_WORKTREE REMOVE_BRANCH <<<"$fields"
}

# delegation_remove_worktree: removes the worktree the newest run names and the branch it created, unless a live run of
# the session uses the worktree (delegation_read_removal). A live run keeps both, and the check logs the kept line
# with the worktree and the run. A path or a branch that is already gone is skipped.
delegation_remove_worktree() {
  delegation_read_removal || return 1
  if [ -n "$LIVE_RUN" ]; then
    CHECK_RUN=$LIVE_RUN
    check_log "kept the worktree ${REMOVE_WORKTREE:--} and its branch ${REMOVE_BRANCH:--}: run $LIVE_RUN is live"
    return 0
  fi
  if [ -n "$REMOVE_WORKTREE" ] && [ -e "$REMOVE_WORKTREE" ]; then
    git -C "$REPO_ROOT" worktree remove --force "$REMOVE_WORKTREE" || {
      check_log "step cleanup failed: git worktree remove $REMOVE_WORKTREE"
      return 1
    }
  fi
  if [ -n "$REMOVE_BRANCH" ] && git -C "$REPO_ROOT" show-ref --verify --quiet "refs/heads/$REMOVE_BRANCH"; then
    git -C "$REPO_ROOT" branch -D "$REMOVE_BRANCH" > /dev/null || {
      check_log "step cleanup failed: git branch -D $REMOVE_BRANCH"
      return 1
    }
  fi
  check_log "removed the worktree and branch of the task"
}