# The required-check gate of scripts/release.sh. Sourced by release.sh, it defines one function and runs nothing on
# load.
#
#   required_checks_gate REPO_SLUG COMMIT
#     0  every required check has a run on COMMIT that passed (success, neutral or a skip outside the integration
#        aggregates), and no run of a required check failed;
#     1  a required check has a run that failed, was cancelled, timed out or was not run (its run URL is printed; a
#        check with no passing run once every workflow run of COMMIT completed names the commit's checks page), or
#        the checks are still running after RELEASE_CHECK_WAIT_SECS;
#     3  a gh call failed, or the names cannot be read at COMMIT: gh's, git's or awk's own error is on stderr.
#
# The required names are every check name of dev/required-checks.txt at COMMIT: a line holds a check name, or a check
# name followed by `release-only`, without blanks and `#` comments. A check run is matched by its name; gh api pages
# through the check runs of the commit. A run still queued or in progress is
# waited for, one poll every RELEASE_CHECK_POLL_SECS (default 120 seconds, because the agents on one account share a
# quota of 5,000 REST calls an hour). The gate never retries a red run: a flake is handled outside this script.
#
# A required check with no row on the commit is pending while its rows can still arrive — while any workflow run of
# the commit is queued or in progress, and before the commit's first run exists, the push event landing before its
# runs do — and missing once every workflow run of the commit has completed.
#
# A check run whose workflow run concluded cancelled is superseded noise: a merge or a newer head cancelled the run,
# and its rows keep no verdict of the commit, whatever each row concluded and whatever the run's event. The gate skips
# such a row, so it is neither red nor a pass. A check run of a pull request that itself concluded cancelled is skipped
# the same way. Each check run joins its workflow run by check suite, and a run whose suite no workflow run names stays
# counted.

REQUIRED_CHECKS_FILE="dev/required-checks.txt"
# The longest the gate waits for running checks before it refuses.
readonly RELEASE_CHECK_WAIT_SECS=5400

# Prints the required check names of COMMIT, one per line. A failed git read or an invalid line returns 3, with git's
# or awk's error on stderr.
required_check_names() {
  local commit=$1 text
  text="$(git -C "$REPO_ROOT" show "$commit:$REQUIRED_CHECKS_FILE")" || return 3
  printf '%s\n' "$text" | awk -v file="$REQUIRED_CHECKS_FILE" '
    /^[[:space:]]*$/ || /^[[:space:]]*#/ { next }
    NF == 1 && $1 != "release-only" { print $1; next }
    NF == 2 && $1 != "release-only" && $2 == "release-only" { print $1; next }
    { printf "%s: invalid line: %s\n", file, $0 > "/dev/stderr"; exit 1 }
  ' || return 3
}

# judge_check_runs NAMES RUNS EVENTS: NAMES holds the required names and RUNS the check runs, one per line, as name,
# status, conclusion, URL and check suite id, tab-separated. EVENTS holds the workflow runs of the commit, one per
# line, as check suite id, event, status and conclusion. Prints one line per red run, "red <name> <conclusion> <url>";
# then "pending" while a required run is not completed, or a required name has no passing run while the commit's
# workflow runs can still bring its rows (any run not completed, or none yet), or else one "missing <name>" line for
# each required name with no passing run.
judge_check_runs() {
  awk -F '\t' -v names="$1" -v events="$3" '
    BEGIN {
      count = split(names, list, "\n")
      for (i = 1; i <= count; i++) {
        required[list[i]] = 1
        order[i] = list[i]
      }
      missing_count = 0
      listed = split(events, pairs, "\n")
      runs = 0
      for (i = 1; i <= listed; i++) {
        if (pairs[i] == "") continue
        split(pairs[i], pair, "\t")
        runs++
        event_of[pair[1]] = pair[2]
        if (pair[4] == "cancelled") cancelled[pair[1]] = 1
        if (pair[3] != "completed") open_run = 1
      }
      # The rows of a check can still arrive while a workflow run of the commit is open, and before the commit has a
      # run at all.
      evidence_open = open_run || runs == 0
    }
    NF == 5 && ($1 in required) {
      if (cancelled[$5]) next
      if ($3 == "cancelled" && event_of[$5] == "pull_request") next
      # A PR or binary-only dispatch skips both integration checks even when no push has tested this commit.
      if ($3 == "skipped" && ($1 == "rust-integration" || $1 == "node-integration")) next
      if ($2 != "completed") {
        pending = 1
      } else if ($3 == "success" || $3 == "skipped" || $3 == "neutral") {
        green[$1] = 1
      } else if ($3 == "failure" || $3 == "cancelled" || $3 == "timed_out" || $3 == "action_required" \
          || $3 == "startup_failure") {
        print "red " $1 " " $3 " " $4
      }
    }
    END {
      for (i = 1; i <= count; i++) {
        if (order[i] in green) continue
        if (evidence_open) {
          pending = 1
        } else {
          missing[++missing_count] = order[i]
        }
      }
      if (pending) {
        print "pending"
        exit
      }
      for (i = 1; i <= missing_count; i++) print "missing " missing[i]
    }
  ' <<< "$2"
}

release_rows() { gh api --paginate "$@"; }

required_checks_gate() {
  local repo=$1 commit=$2 names runs events verdict deadline line
  names="$(required_check_names "$commit")" || return 3
  [ -n "$names" ] || {
    echo "$REQUIRED_CHECKS_FILE at $commit names no check" >&2
    return 3
  }
  deadline=$(( $(date +%s) + RELEASE_CHECK_WAIT_SECS ))
  while :; do
    runs="$(release_rows "repos/$repo/commits/$commit/check-runs?per_page=100" \
        --jq '.check_runs[] | [.name, .status, (.conclusion // ""), (.html_url // ""),
          (.check_suite.id | tostring)] | @tsv')" || return 3
    events="$(release_rows "repos/$repo/actions/runs?head_sha=$commit&per_page=100" \
        --jq '.workflow_runs[] | [(.check_suite_id | tostring), .event, .status, (.conclusion // "")] | @tsv')" \
      || return 3
    verdict="$(judge_check_runs "$names" "$runs" "$events")"
    line="$(printf '%s\n' "$verdict" | grep '^red ' | head -n 1)"
    if [ -n "$line" ]; then
      read -r _ name conclusion url <<< "$line"
      printf 'required check %s concluded %s on %s: %s\n' "$name" "$conclusion" "$commit" "$url"
      return 1
    fi
    printf '%s\n' "$verdict" | grep -q '^pending$' || break
    if [ "$(date +%s)" -ge "$deadline" ]; then
      printf 'the required checks of %s are still running after %s seconds\n' "$commit" "$RELEASE_CHECK_WAIT_SECS"
      return 1
    fi
    sleep "${RELEASE_CHECK_POLL_SECS:-120}"
  done
  if printf '%s\n' "$verdict" | grep -q '^missing '; then
    printf '%s\n' "$verdict" | grep '^missing ' | while read -r _ name; do
      printf 'required check %s has no passing run on %s; its checks page: %s\n' \
        "$name" "$commit" "https://github.com/$repo/commit/$commit/checks"
    done
    return 1
  fi
  return 0
}
