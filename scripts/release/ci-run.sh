# The CI-run gate of scripts/release.sh: the ci.yml run of the commit, started by a push or by hand (workflow_dispatch),
# whose release-build job built the release's artifact. Runs of any other event, pull_request included, stay outside.
# Sourced by release.sh after required-checks.sh, which sets the wait bounds this gate shares, it defines functions and
# runs nothing on load.
#
#   ci_run_gate REPO_SLUG COMMIT
#     0  prints the run's databaseId: the artifact run resolved;
#     1  prints the refusal reason: the judged run concluded other than success, every push or manual run of the
#        commit was cancelled, or no run completed inside RELEASE_CHECK_WAIT_SECS;
#     3  a gh call failed, and gh's own error is on stderr.
#
# The workflow is named by its file, ci.yml, as the run list's --workflow takes it: a display name can be shared by
# two workflows or changed, and the file name cannot. gh's stderr is not redirected, so gh's own error reaches the
# user. The gate runs before any release binary is downloaded.
#
# While the commit has no ci.yml push or manual run — the push event lands before its runs do — or the judged run is
# still incomplete, the gate waits, one poll every RELEASE_CHECK_POLL_SECS (default 120 seconds) and at most
# RELEASE_CHECK_WAIT_SECS, the cadence and bound the required-check gate uses. A run that concluded cancelled is
# superseded, the same rule the rows gate applies to a cancelled workflow run: it keeps no verdict of the commit, so
# the gate skips it and judges the newest run that is not cancelled. A newer push to main replaces a pending push run,
# which then ends cancelled; a manual run has its own concurrency group (.github/workflows/ci.yml). Once the judged
# run completes, conclusion success resolves the artifact — the newest successful push or manual run whose
# release-build job concluded success — and any other conclusion refuses with the run's conclusion and URL. When the
# judged run succeeded but no run's release-build job concluded success, the gate refuses too.

ci_build_green() {
  gh run view "$2" --repo "$1" --json jobs \
    --jq '[.jobs[] | select(.conclusion == "success") | .name] | index("release-build") != null'
}

ci_run_gate() {
  local repo=$1 commit=$2 runs deadline
  local id status conclusion green
  local newest_id="" newest_conclusion=""
  local judged_id="" judged_status="" judged_conclusion=""
  deadline=$(( $(date +%s) + RELEASE_CHECK_WAIT_SECS ))
  while :; do
    runs="$(gh run list --repo "$repo" --workflow ci.yml --commit "$commit" --limit 20 \
        --json databaseId,event,headSha,status,conclusion \
        --jq '.[] | select((.event == "push" or .event == "workflow_dispatch") and .headSha == "'"$commit"'")
            | [.databaseId, .status, (.conclusion // "")] | @tsv')" \
      || return 3
    newest_id="" newest_conclusion="" judged_id="" judged_status="" judged_conclusion=""
    # gh run list answers newest first. The judged run is the newest run that is not cancelled; a cancelled run
    # is superseded and keeps no verdict.
    while IFS=$'\t' read -r id status conclusion; do
      [ -n "$id" ] || continue
      if [ -z "$newest_id" ]; then
        newest_id=$id
        newest_conclusion=$conclusion
      fi
      if [ -z "$judged_id" ] && [ "$conclusion" != "cancelled" ]; then
        judged_id=$id
        judged_status=$status
        judged_conclusion=$conclusion
      fi
    done <<< "$runs"

    if [ -n "$judged_id" ] && [ "$judged_status" = "completed" ]; then
      if [ "$judged_conclusion" != "success" ]; then
        printf 'ci.yml run %s of %s concluded %s: %s\n' "$judged_id" "$commit" "$judged_conclusion" \
          "https://github.com/$repo/actions/runs/$judged_id"
        return 1
      fi
      # The judged run succeeded: resolve the artifact, the newest successful run whose release-build job
      # concluded success.
      while IFS=$'\t' read -r id status conclusion; do
        [ "$conclusion" = "success" ] || continue
        green="$(ci_build_green "$repo" "$id")" \
          || return 3
        [ "$green" = true ] || continue
        printf '%s' "$id"
        return 0
      done <<< "$runs"
      printf 'CI has no successful push or manual run of release-build for %s\n' "$commit"
      return 1
    fi
    if [ -z "$judged_id" ] && [ -n "$newest_id" ]; then
      # Every push or manual run of the commit was cancelled: no artifact is coming, and the newest run's conclusion
      # is the verdict.
      printf 'ci.yml run %s of %s concluded %s: %s\n' "$newest_id" "$commit" "$newest_conclusion" \
        "https://github.com/$repo/actions/runs/$newest_id"
      return 1
    fi
    # No push or manual run of the commit exists yet, or the judged run is still incomplete: wait for it.
    if [ "$(date +%s)" -ge "$deadline" ]; then
      printf 'no ci.yml push or manual run of %s has completed after %s seconds\n' \
        "$commit" "$RELEASE_CHECK_WAIT_SECS"
      return 1
    fi
    sleep "${RELEASE_CHECK_POLL_SECS:-120}"
  done
}
