#!/usr/bin/env bash
# Start a review for one improve round and record how it ends.
#
#   review-run.sh start <scratch> <PR> <evidence>
#   review-run.sh wait <scratch> <evidence>
#
# landing.md Step 6 is the only caller. The round makes scratch under its
# TMPDIR; evidence is the round's own directory.
#
# start starts a review only once the pull request's headRefOid, the tip of
# its head branch and refs/pull/<PR>/head name one commit, which it reads
# again for up to HEAD_AGREE_SECONDS before it
# fails, so the recorded head is the head the review reads.
#
# It refuses that head when freshness-check.sh, run in CHARLIEBOT_REPO_ROOT,
# does not exit 0, or width-check.sh finds a too-wide comment line or cannot
# decide; one refusal names both faults. A refused start exits 1, writes no
# order or record, leaves earlier reviews' evidence as it is and does not
# count as a review: after the repair, call start again with the same scratch
# directory.
#
# It then takes the head and body of the reading that agreed, assigns the
# next order from the records in evidence, writes <scratch>/body.md, writes
# <scratch>/task.md through review-task.sh from that body, and records the
# order, head and start time in <scratch>/review.start. It starts the keeper
# with round-job.sh, so the review runs in the round cgroup. It returns after
# the review writes its pid to <scratch>/review.pid.
#
# The keeper and run form have separate process groups, apart from the call's
# group. A harness kills the group of a finished tool call, so a job left in
# that group ends with the call. Both process groups survive that call's end.
# The run form also survives the keeper's group ending, so it can record
# review.status.
#
# The run form starts charliebot backend run in its own process group and in
# scratch. The child's stdout is verdict.txt, stderr is review.err, and events
# are events.ndjson. On completion it keeps these files in evidence by order:
#   review-<n>-verdict.txt    the verdict text
#   review-<n>-events.ndjson  a copy of events.ndjson, when written
#   review-<n>.status         order, head, exit status and cause
# The run form also copies the last event stream and status to
# review-events.ndjson and review.status. start clears those reader copies
# before a later review.
#
# A renewal of the subscription login revokes the token a running review holds. When the review's own event stream
# ends with an authentication failure, it wrote no verdict and review/login then holds another token than at its
# start, the run form runs it once more under the same order and head. It waits up to REVIEW_LOGIN_WAIT_SECONDS for
# that token. review.log says so, and the order's records hold the run that ended last.
#
# A run form killed before writing review.status leaves no status record. The
# keeper records its exit status in <scratch>/job.exit. wait writes
# review-<n>-ended.txt with the order, head, start and end times, exit status
# or signal, and cause. It keeps review.log beside the record as
# review-<n>-review.log, then fails and names the record. If both the keeper
# and run form end before job.exit is written, the exit status is unknown.
#
# A stop signals the child's process group, then sends KILL after 5 s if it
# still runs.
#
# wait returns within REVIEW_RUN_WAIT_SECONDS (600 s by default). It prints
# review.status and exits 0 when the review wrote a verdict and exited 0. It
# exits 1 when the review has no verdict, exits non-zero, or has no
# review.status. It names the cause or ended record on stderr. It exits 3
# while the review runs, and the caller calls wait again.
set -euo pipefail

readonly STDERR_PREFIX='improve review:'
# A stop waits this many 0.1 s polls for the child's group to end before it sends KILL to the group.
readonly STOP_POLLS=50

# How long start waits for the pull request's three head readings to agree, and the pause between two readings.
readonly HEAD_AGREE_SECONDS=60
readonly HEAD_AGREE_PAUSE_SECONDS=2
# How long the run form waits, after an authentication failure, for review/login to hold a new token. The launcher
# delivers a renewed one within about a minute (review-login.sh).
readonly REVIEW_LOGIN_WAIT_SECONDS=60

# The signal that stopped the review, and the child's pid. The stop trap sets the first; run_review sets the second.
review_signal=
review_child=
# How the last run of the child ended. run_child sets all three; auth_failure is empty unless the run ended with no
# verdict on an authentication failure.
exit_status=
cause=
auth_failure=
# The head readings of the agreement loop: the gh view that agreed (with its body), the pull request's headRefOid,
# the tip of its head branch, refs/pull/<PR>/head and the head branch's name. head_readings sets them on every call.
head_view=
head_pr=
head_branch=
head_pull=
head_branch_name=
# git's error from the last ls-remote of the agreement loop, empty when that read succeeded.
head_git_error=

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
self=$script_dir/${BASH_SOURCE[0]##*/}
# round_repository reads the round's repository. github-repo.sh only defines functions.
source "$script_dir/github-repo.sh"
source "$script_dir/github-read.sh"
source "$script_dir/git-remote.sh"
# review-record.sh defines review_order, record_job_exit, record_job_end and
# utc_now, which write review records.
source "$script_dir/review-record.sh"
source "$script_dir/review-relogin.sh"

fail() {
  printf '%s %s\n' "$STDERR_PREFIX" "$*" >&2
  exit 1
}

usage() {
  printf 'usage: %s start <scratch directory> <PR number> <evidence directory>\n' "${0##*/}" >&2
  printf '       %s wait <scratch directory> <evidence directory>\n' "${0##*/}" >&2
  printf '       %s keep <scratch> <evidence> <order> <head>\n' "${0##*/}" >&2
  printf '       %s run <scratch> <evidence> <order> <head>\n' "${0##*/}" >&2
  exit 2
}

# oom_kills: the OOM kill count of the round cgroup. memory.events counts the kills of its call cgroups too.
oom_kills() {
  local count
  count=$(sed -n 's/^oom_kill //p' "$CHARLIEBOT_SESSION_CGROUP/memory.events") \
    || fail "cannot read $CHARLIEBOT_SESSION_CGROUP/memory.events, which the review's end is read from"
  [[ $count =~ ^[0-9]+$ ]] || fail "$CHARLIEBOT_SESSION_CGROUP/memory.events holds no oom_kill count"
  printf '%s\n' "$count"
}

# stop_review <signal>: the trap for TERM, INT and HUP. It sends the signal to the child's process group. The group may
# already be gone when the child ended a moment earlier, and then nothing is left to stop.
stop_review() {
  review_signal=$1
  [[ -z $review_child ]] || kill -s "$1" -- "-$review_child" 2>/dev/null || true
}

# stop_group: after a stop, the child's group must end. Its members get KILL when they outlive STOP_POLLS polls. A KILL
# that finds the group already gone is no error.
stop_group() {
  local poll
  for (( poll = 0; poll < STOP_POLLS; poll++ )); do
    kill -0 -- "-$review_child" 2>/dev/null || return 0
    sleep 0.1
  done
  kill -KILL -- "-$review_child" 2>/dev/null || true
}

# keep_codex_rollout <events file> <kept prefix> <evidence dir>: when the review started a Codex thread, copy that
# thread's newest rollout from the review's CODEX_HOME into the evidence directory so pr-merge (both inside and outside
# the round) can read its ImageView items without the temporary review login directory. Returns 1 and prints its cause
# when a Codex thread started but no rollout file was found.
keep_codex_rollout() {
  local events=$1 kept=$2 evidence=$3 thread_id review_codex_home rollout
  thread_id=$(jq -r 'select(.type == "thread.started") | .thread_id // empty' "$events" 2>/dev/null | head -n 1 || true)
  [[ -n $thread_id ]] || return 0
  review_codex_home=''
  if [[ -r ${IMPROVE_LAUNCH_DIR:-}/review/login ]]; then
    review_codex_home=$(sed -n 's/^CODEX_HOME=//p' "$IMPROVE_LAUNCH_DIR/review/login" | head -n 1)
  fi
  review_codex_home=${review_codex_home:-${CODEX_HOME:-$HOME/.codex}}
  if [[ -d $review_codex_home/sessions ]]; then
    rollout=$(find "$review_codex_home/sessions" -type f -name "rollout-*${thread_id}.jsonl" -printf '%T@ %p\n' \
      | sort -rn | head -n 1 | cut -d' ' -f2-)
  else
    rollout=''
  fi
  if [[ -z $rollout ]]; then
    printf 'the Codex review started thread %s, but no rollout was found under %s/sessions' \
      "$thread_id" "$review_codex_home"
    return 1
  fi
  cp -- "$rollout" "$kept-rollout.jsonl"
  mkdir -p -- "$evidence/review-codex/sessions"
  cp -- "$rollout" "$evidence/review-codex/sessions/${rollout##*/}"
}

# stopped_end: record a stop signal as the review's end.
stopped_end() {
  exit_status=$((128 + $(kill -l "$review_signal")))
  cause="stopped by SIG$review_signal before the review ended"
}

# run_child <scratch>: run the review's child once, in the current directory, and set exit_status, cause and
# auth_failure from its end.
run_child() {
  local scratch=$1 child_status=0 oom_before oom_after error_line
  auth_failure=
  oom_before=$(oom_kills)
  # Monitor mode gives the child a process group of its own, so a stop reaches every process the review started.
  set -m
  charliebot backend run --launch "$IMPROVE_LAUNCH_DIR/review" --task-file "$scratch/task.md" \
    >"$scratch/verdict.txt" 2>"$scratch/review.err" &
  review_child=$!
  set +m
  # A stop that arrived before the child existed still ends the child.
  [[ -z $review_signal ]] || stop_review "$review_signal"
  # wait also returns when a trapped signal arrives, so the loop waits until the child is reaped.
  while :; do
    child_status=0
    wait "$review_child" || child_status=$?
    kill -0 "$review_child" 2>/dev/null || break
  done
  if [[ -n $review_signal ]]; then
    stop_group
    stopped_end
  elif (( child_status > 128 )); then
    exit_status=$child_status
    oom_after=$(oom_kills)
    if (( oom_after > oom_before )); then
      cause="OOM kill: the round cgroup's oom_kill count rose from $oom_before to $oom_after"
    else
      cause="killed by SIG$(kill -l $((child_status - 128)))"
    fi
  elif (( child_status == 0 )) && [[ -n $(tr -d ' \t\r\n' <"$scratch/verdict.txt") ]]; then
    exit_status=0
    cause='verdict written'
  else
    exit_status=$child_status
    if [[ -z $(tr -d ' \t\r\n' <"$scratch/verdict.txt") ]]; then
      auth_failure=$(review_auth_failure "$scratch/events.ndjson")
    fi
    if [[ -n $auth_failure ]]; then
      cause=$auth_failure
    elif (( child_status == 0 )); then
      cause='empty verdict: the review exited 0 with no final text'
    else
      error_line=$(grep '^{"error": ' "$scratch/review.err" | tail -n 1 || true)
      cause=${error_line:-"exit $child_status with no error line on stderr"}
    fi
  fi
}

# await_new_login <token>: wait until review/login holds another token than <token>. Returns 1 when it still does not
# after REVIEW_LOGIN_WAIT_SECONDS, and when a stop signal arrives.
await_new_login() {
  local held=$1 current deadline=$(( SECONDS + REVIEW_LOGIN_WAIT_SECONDS ))
  while [[ -z $review_signal ]]; do
    current=$(review_login_current)
    [[ -n $current && $current != "$held" ]] && return 0
    (( SECONDS < deadline )) || return 1
    # A trapped signal ends the wait builtin at once, and a signal to the whole group may end the sleep itself.
    sleep 1 &
    wait "$!" || true
  done
  return 1
}

# run_review <scratch> <evidence> <order> <head>: run the review, once more when a renewed login cut it off, and record
# how it ended.
run_review() {
  local scratch=$1 evidence=$2 order=$3 head=$4 held kept rollout_error
  kept=$evidence/review-$order
  trap 'stop_review TERM' TERM
  trap 'stop_review INT' INT
  trap 'stop_review HUP' HUP
  printf '%s\n' "$$" >"$scratch/review.pid"
  cd -- "$scratch"
  git_limits_export
  held=$(review_login_current)
  run_child "$scratch"
  # A review that holds no token of the launch cannot have lost it to a renewal.
  if [[ -n $auth_failure && -n $held ]]; then
    if await_new_login "$held" && [[ -z $review_signal ]]; then
      printf '%s review %s runs again: it ended with an %s and the review login was renewed since it started\n' \
        "$STDERR_PREFIX" "$order" "$auth_failure" >&2
      rm -f -- "$scratch/events.ndjson"
      run_child "$scratch"
    elif [[ -n $review_signal ]]; then
      stopped_end
    fi
  fi
  if [[ -e $scratch/events.ndjson ]]; then
    cp -- "$scratch/events.ndjson" "$kept-events.ndjson"
    cp -- "$kept-events.ndjson" "$evidence/review-events.ndjson"
    if ! rollout_error=$(keep_codex_rollout "$scratch/events.ndjson" "$kept" "$evidence") && (( exit_status == 0 )); then
      exit_status=1
      cause=$rollout_error
    fi
  fi
  cp -- "$scratch/verdict.txt" "$kept-verdict.txt"
  printf 'review=%s\nhead=%s\nexit_status=%s\ncause=%s\n' "$order" "$head" "$exit_status" "$cause" \
    >"$kept.status.partial"
  mv -f -- "$kept.status.partial" "$kept.status"
  # The readers' copy of the status comes last: its presence means the review's records are all written.
  cp -- "$kept.status" "$evidence/review.status.partial"
  mv -f -- "$evidence/review.status.partial" "$evidence/review.status"
}

# keep_review <scratch> <evidence> <order> <head>: run the review as a child
# in a separate process group. Record its exit status in job.exit. Give the
# child INT's default too, so the review stops on INT, TERM and HUP.
keep_review() {
  local scratch=$1 evidence=$2 order=$3 head=$4
  local child_status=0 review_pid
  set -m
  env --default-signal=INT "$self" run \
    "$scratch" "$evidence" "$order" "$head" </dev/null &
  review_pid=$!
  set +m
  wait "$review_pid" || child_status=$?
  record_job_exit "$scratch" "$child_status"
}

# head_readings <PR> <repo> <deadline>: one agreement read of the pull request's head, which GitHub can serve at
# different commits just after a push. Sets head_view to the pull request read (its headRefOid, headRefName and body), head_pr
# to its headRefOid, head_branch to the tip of refs/heads/<headRefName> and head_pull to refs/pull/<PR>/head, each
# empty when its read failed, timed out or answered no full sha, and head_branch_name to the head branch. One
# ls-remote of the round clone's origin reads the two git refs. Each network read is bounded by the time left before
# <deadline>, so a hung read cannot outlive the agreement window. A failed ls-remote sets head_git_error and names no
# head. Returns 0 when the three readings name one commit.
head_readings() {
  local pr=$1 repo=$2 deadline=$3 remaining view_json listing sha ref branch
  local -a refspecs=()
  head_view= head_pr= head_branch= head_pull= head_branch_name= branch=
  remaining=$(( deadline - SECONDS ))
  (( remaining > 0 )) || return 1
  local -a github_gh_prefix=(timeout -k 2 "$remaining")
  if view_json=$(pull_read "$pr" "$repo" \
      '{headRefOid: .head.sha, headRefName: .head.ref, body: (.body // "")}' 2>/dev/null); then
    head_pr=$(jq -r '.headRefOid // empty' <<<"$view_json" 2>/dev/null) || head_pr=
    [[ $head_pr =~ ^[0-9a-f]{40}$ ]] || head_pr=
    branch=$(jq -r '.headRefName // empty' <<<"$view_json" 2>/dev/null) || branch=
    head_view=$view_json
    head_branch_name=$branch
  fi
  [[ -n $branch ]] && refspecs+=("refs/heads/$branch")
  refspecs+=("refs/pull/$pr/head")
  remaining=$(( deadline - SECONDS ))
  (( remaining > 0 )) || return 1
  if listing=$(GIT_TERMINAL_PROMPT=0 git_read_until "$deadline" -C "$CHARLIEBOT_REPO_ROOT" \
      ls-remote origin "${refspecs[@]}" 2>&1); then
    while IFS=$'\t' read -r sha ref; do
      [[ $sha =~ ^[0-9a-f]{40}$ ]] || continue
      case $ref in
        "refs/heads/$branch") head_branch=$sha ;;
        "refs/pull/$pr/head") head_pull=$sha ;;
      esac
    done <<<"$listing"
    head_git_error=
  else
    head_git_error=${listing:-agreement deadline reached}
  fi
  [[ -n $head_pr && -n $head_branch && -n $head_pull \
    && $head_pr == "$head_branch" && $head_pr == "$head_pull" ]]
}

# gate_head <head>: fail unless the head is fresh and its added comment lines keep the width. Both checks always run,
# so one refusal names both faults. Only exit 0 of a check passes.
gate_head() {
  local head=$1 fresh=0 narrow=0 fresh_out narrow_out faults=
  # env -C exits 125 when it cannot enter the clone, which is not the checks' exit 1.
  fresh_out=$(env -C "$CHARLIEBOT_REPO_ROOT" "$script_dir/freshness-check.sh" "$head" 2>&1) || fresh=$?
  narrow_out=$(env -C "$CHARLIEBOT_REPO_ROOT" "$script_dir/width-check.sh" "$head" 2>&1) || narrow=$?
  case $fresh in
    0) printf '%s\n' "$fresh_out" >&2 ;;
    1) faults+=$'\n'"rebase the head $head onto origin/main:"$'\n'"$fresh_out" ;;
    *) faults+=$'\n'"the freshness check could not decide (exit $fresh):"$'\n'"$fresh_out" ;;
  esac
  case $narrow in
    0) ;;
    1) faults+=$'\n'"wrap these added comment lines to the Rust width:"$'\n'"$narrow_out" ;;
    *) faults+=$'\n'"the width check could not decide (exit $narrow):"$'\n'"$narrow_out" ;;
  esac
  [[ -z $faults ]] || fail "no review started, and none is used up; repair and call start again:$faults"
}

# start_review <scratch> <PR> <evidence>: write the task and start records,
# then start the keeper as a round job.
start_review() {
  local scratch=$1 pr=$2 evidence=$3 repo view head order job i head_deadline
  [[ -d $scratch ]] || fail "the scratch directory is missing: $scratch"
  [[ ! -e $scratch/review.pid ]] || fail "a review already started in $scratch"
  [[ -d $evidence ]] || fail "the evidence directory is missing: $evidence"
  [[ -n ${CHARLIEBOT_SESSION_CGROUP:-} ]] \
    || fail 'CHARLIEBOT_SESSION_CGROUP is unset, so the review would not run in the round cgroup'
  [[ -r ${IMPROVE_LAUNCH_DIR:-}/review/option.json ]] \
    || fail "the review launch names no option: ${IMPROVE_LAUNCH_DIR:-IMPROVE_LAUNCH_DIR is unset}/review/option.json" \
      'is not readable'
  [[ -d ${CHARLIEBOT_REPO_ROOT:-} ]] \
    || fail 'CHARLIEBOT_REPO_ROOT is unset or names no directory, so the head refs of the pull request cannot be read'
  scratch=$(realpath -e -- "$scratch")
  evidence=$(realpath -e -- "$evidence")
  oom_kills >/dev/null
  repo=$(round_repository review-run "$IMPROVE_LAUNCH_DIR") || exit 1
  head_deadline=$(( SECONDS + HEAD_AGREE_SECONDS ))
  while ! head_readings "$pr" "$repo" "$head_deadline"; do
    # No reading starts at or past the deadline, so the refusal names the values of the last completed one.
    (( SECONDS + HEAD_AGREE_PAUSE_SECONDS < head_deadline )) || fail "the head of PR $pr did not settle within" \
      "$HEAD_AGREE_SECONDS s: headRefOid=${head_pr:-unread}," \
      "refs/heads/${head_branch_name:-unread}=${head_branch:-unread}," \
      "refs/pull/$pr/head=${head_pull:-unread}; no review started${head_git_error:+; last git error: $head_git_error}"
    sleep "$HEAD_AGREE_PAUSE_SECONDS"
  done
  view=$head_view
  head=$head_pr
  [[ $head =~ ^[0-9a-f]{40}$ ]] || fail "the head of PR $pr is not a full 40-character sha: $head"
  gate_head "$head"
  order=$(review_order "$evidence")
  rm -rf -- "$evidence/review-codex"
  rm -f -- "$evidence/review.status" "$evidence/review-events.ndjson"
  jq -r .body <<<"$view" >"$scratch/body.md"
  "$script_dir/review-task.sh" "$scratch/task.md" "$pr" "$evidence" "$scratch/body.md"
  cat >"$scratch/review.start" <<EOF
order=$order
head=$head
started=$(utc_now)
EOF
  # Monitor mode gives the keeper its own group, separate from this call.
  set -m
  "$script_dir/round-job.sh" env --default-signal=INT "$self" keep \
    "$scratch" "$evidence" "$order" "$head" \
    </dev/null >"$scratch/review.log" 2>&1 &
  job=$!
  set +m
  printf '%s\n' "$job" >"$scratch/keeper.pid"
  for (( i = 0; i < 100; i++ )); do
    if [[ -s $scratch/review.pid ]]; then
      printf 'review started: pid %s\n' "$(<"$scratch/review.pid")"
      return 0
    fi
    kill -0 "$job" 2>/dev/null || fail "the review did not start; see $scratch/review.log: $(<"$scratch/review.log")"
    sleep 0.1
  done
  fail "the review wrote no pid within 10 s; see $scratch/review.log"
}

# wait_review <scratch> <evidence>: return once the review ends, or once the wait limit passes while it still runs.
wait_review() {
  local scratch=$1 evidence=$2 pid exit_status cause deadline record
  [[ -r $scratch/review.pid ]] || fail "no review started in $scratch: review.pid is missing"
  pid=$(<"$scratch/review.pid")
  deadline=$(( SECONDS + ${REVIEW_RUN_WAIT_SECONDS:-600} ))
  until [[ -e $evidence/review.status ]]; do
    if ! kill -0 "$pid" 2>/dev/null; then
      if [[ -e $evidence/review.status ]]; then
        break
      fi
      record=$(record_job_end "$scratch" "$evidence")
      fail "the review (pid $pid) ended with no review.status in $evidence: its job ended before it recorded the end;" \
        "its ended record is $record"
    fi
    if (( SECONDS >= deadline )); then
      printf 'review still runs: pid %s; call wait again\n' "$pid"
      exit 3
    fi
    sleep 1
  done
  cat -- "$evidence/review.status"
  exit_status=$(sed -n 's/^exit_status=//p' "$evidence/review.status")
  cause=$(sed -n 's/^cause=//p' "$evidence/review.status")
  if [[ $exit_status == 0 ]] && [[ -n $(tr -d ' \t\r\n' <"$scratch/verdict.txt") ]]; then
    return 0
  fi
  fail "the review ended with no verdict or a non-zero status: $cause"
}

case ${1-} in
  start)
    (( $# == 4 )) || usage
    start_review "$2" "$3" "$4"
    ;;
  wait)
    (( $# == 3 )) || usage
    wait_review "$2" "$3"
    ;;
  keep)
    (( $# == 5 )) || usage
    keep_review "$2" "$3" "$4" "$5"
    ;;
  run)
    (( $# == 5 )) || usage
    run_review "$2" "$3" "$4" "$5"
    ;;
  *)
    usage
    ;;
esac
