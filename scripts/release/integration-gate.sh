# The Integration gate of scripts/release.sh. Sourced by release.sh, it defines one function and runs nothing on load.
#
#   integration_gate REPO_SLUG COMMIT
#     0  no Integration push run exists for COMMIT, or every one concluded success;
#     1  a run concluded something else: prints "<conclusion> <run URL>" for the first such run;
#     3  a gh call failed: gh's own error is on stderr.
#
# The workflow is named by its file, integration.yml, as ci.yml is in release.sh. A run whose status is not completed
# is watched until it completes. gh run watch polls every 120 seconds because the agents on one account share a quota
# of 5,000 REST calls an hour. The gate never retries: a run that concluded red refuses the release, and a flake is
# handled outside this script.

integration_gate() {
  local repo=$1 commit=$2 runs id status verdict
  runs="$(gh run list --repo "$repo" --workflow integration.yml --commit "$commit" --limit 20 \
      --json databaseId,event,headSha,status \
      --jq '.[] | select(.event == "push" and .headSha == "'"$commit"'") | "\(.databaseId) \(.status)"')" \
    || return 3
  while read -r id status; do
    [ -n "$id" ] || continue
    if [ "$status" != completed ]; then
      gh run watch "$id" --repo "$repo" --interval 120 > /dev/null || return 3
    fi
    verdict="$(gh run view "$id" --repo "$repo" --json conclusion,url --jq '.conclusion + " " + .url')" \
      || return 3
    if [ "${verdict%% *}" != success ]; then
      printf '%s\n' "$verdict"
      return 1
    fi
  done <<< "$runs"
  return 0
}
