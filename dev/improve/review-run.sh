#!/usr/bin/env bash
# Start one improve round's review, and record how each review ends.
#
#   review-run.sh start <scratch directory> <PR number> <evidence directory>
#   review-run.sh wait <scratch directory> <evidence directory>
#
# landing.md's Step 6 is the only caller. The scratch directory is the review's working directory, which the round makes
# under its TMPDIR; the evidence directory is the round's own.
#
# start reads the pull request's head sha from the round's repository, and it numbers the review: its order is one more
# than the reviews that the evidence directory holds a record for. It writes the review's task file, <scratch>/task.md,
# through review-task.sh. It then starts the run form of this script as a round job (round-job.sh), so the review runs
# in the round cgroup and no tool call's deadline ends it. It returns once the job has written its pid to
# <scratch>/review.pid.
#
# The run form runs `charliebot backend run` as its child, in a process group of its own and in the scratch directory.
# The child's stdout is the verdict, <scratch>/verdict.txt; its stderr is <scratch>/review.err; its event stream is
# <scratch>/events.ndjson. When the review ends, whether it passed or failed, the run form records it in the evidence
# directory under the review's order <n>. No later review of the round changes these files:
#   review-<n>-verdict.txt    the verdict text, kept whether or not the review passed or the verdict is posted
#   review-<n>-events.ndjson  a copy of events.ndjson, when the run wrote one
#   review-<n>.status         four lines, written last:
#     review=<n>              the review's order in the round
#     head=<sha>              the pull request's head sha that start read
#     exit_status=<n>         the child's exit status, or 128 plus the signal number when TERM, INT or HUP stopped the
#                             review
#     cause=<one line>        `verdict written`, `empty verdict` (exit 0 with no final text), the backend's error line,
#                             the signal, or the OOM kill that the round cgroup's memory.events counted for the child
# The readers name review-events.ndjson and review.status. The run form copies the last review's event stream and status
# to those names, and start clears them before a later review, so they hold the round's last review. A job that ends
# before it records the end leaves no record, and the next review of the round takes its order.
# A stop sends its signal to the child's process group, then KILL to what the group still holds after 5 s.
#
# wait returns within one tool call's limit (REVIEW_RUN_WAIT_SECONDS, default 600 s). It prints review.status and
# exits 0 when the review wrote a verdict and exited 0. It exits 1 when the review ended with no verdict or a non-zero
# status, and names the cause on stderr; it also exits 1 when the job ended with no review.status. It exits 3 when the
# review still runs, and the caller calls wait again.
set -euo pipefail

readonly STDERR_PREFIX='improve review:'
# The review's git transport ends a stalled fetch. ssh gets the connect timeout and keepalive that the kit's ssh calls
# already use (remote-launch.sh's ConnectTimeout, and the agent ssh guard's ServerAliveInterval and
# ServerAliveCountMax), and an https transfer that moves under 1000 bytes a second for 60 seconds ends.
readonly REVIEW_GIT_SSH='ssh -o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=15 -o ServerAliveCountMax=3'
# A stop waits this many 0.1 s polls for the child's group to end before it sends KILL to the group.
readonly STOP_POLLS=50

# The signal that stopped the review, and the child's pid. The stop trap sets the first; run_review sets the second.
review_signal=
review_child=

script_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
self=$script_dir/${BASH_SOURCE[0]##*/}
# round_repository reads the round's repository. github-repo.sh only defines functions.
source "$script_dir/github-repo.sh"

fail() {
  printf '%s %s\n' "$STDERR_PREFIX" "$*" >&2
  exit 1
}

usage() {
  printf 'usage: %s start <scratch directory> <PR number> <evidence directory>\n' "${0##*/}" >&2
  printf '       %s wait <scratch directory> <evidence directory>\n' "${0##*/}" >&2
  printf '       %s run <scratch directory> <evidence directory> <order> <head>   (the round job that start runs)\n' \
    "${0##*/}" >&2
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

# review_order <evidence directory>: print the order of the next review, one more than the reviews that hold a status
# record in the evidence directory.
review_order() {
  local record count=0
  for record in "$1"/review-[0-9]*.status; do
    if [[ -e $record ]]; then
      count=$(( count + 1 ))
    fi
  done
  printf '%s\n' "$(( count + 1 ))"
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

# run_review <scratch> <evidence> <order> <head>: the round job's form. It runs the review and records how it ended.
run_review() {
  local scratch=$1 evidence=$2 order=$3 head=$4 child_status=0 exit_status cause oom_before oom_after error_line kept
  kept=$evidence/review-$order
  trap 'stop_review TERM' TERM
  trap 'stop_review INT' INT
  trap 'stop_review HUP' HUP
  printf '%s\n' "$$" >"$scratch/review.pid"
  cd -- "$scratch"
  oom_before=$(oom_kills)
  export GIT_SSH_COMMAND=$REVIEW_GIT_SSH GIT_HTTP_LOW_SPEED_LIMIT=1000 GIT_HTTP_LOW_SPEED_TIME=60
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
    exit_status=$((128 + $(kill -l "$review_signal")))
    cause="stopped by SIG$review_signal before the review ended"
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
    if (( child_status == 0 )); then
      cause='empty verdict: the review exited 0 with no final text'
    else
      error_line=$(grep '^{"error": ' "$scratch/review.err" | tail -n 1 || true)
      cause=${error_line:-"exit $child_status with no error line on stderr"}
    fi
  fi
  if [[ -e $scratch/events.ndjson ]]; then
    cp -- "$scratch/events.ndjson" "$kept-events.ndjson"
    cp -- "$kept-events.ndjson" "$evidence/review-events.ndjson"
  fi
  cp -- "$scratch/verdict.txt" "$kept-verdict.txt"
  printf 'review=%s\nhead=%s\nexit_status=%s\ncause=%s\n' "$order" "$head" "$exit_status" "$cause" \
    >"$kept.status.partial"
  mv -f -- "$kept.status.partial" "$kept.status"
  # The readers' copy of the status comes last: its presence means the review's records are all written.
  cp -- "$kept.status" "$evidence/review.status.partial"
  mv -f -- "$evidence/review.status.partial" "$evidence/review.status"
}

# start_review <scratch> <PR> <evidence>: write the task file, and start the run form as a round job.
start_review() {
  local scratch=$1 pr=$2 evidence=$3 repo head order job i
  [[ -d $scratch ]] || fail "the scratch directory is missing: $scratch"
  [[ ! -e $scratch/review.pid ]] || fail "a review already started in $scratch"
  [[ -d $evidence ]] || fail "the evidence directory is missing: $evidence"
  [[ -n ${CHARLIEBOT_SESSION_CGROUP:-} ]] \
    || fail 'CHARLIEBOT_SESSION_CGROUP is unset, so the review would not run in the round cgroup'
  [[ -r ${IMPROVE_LAUNCH_DIR:-}/review/option.json ]] \
    || fail "the review launch names no option: ${IMPROVE_LAUNCH_DIR:-IMPROVE_LAUNCH_DIR is unset}/review/option.json" \
      'is not readable'
  scratch=$(realpath -e -- "$scratch")
  evidence=$(realpath -e -- "$evidence")
  oom_kills >/dev/null
  repo=$(round_repository review-run "$IMPROVE_LAUNCH_DIR") || exit 1
  head=$(gh pr view "$pr" --repo "$repo" --json headRefOid --jq .headRefOid) \
    || fail "cannot read the head of PR $pr in $repo; no review started"
  [[ $head =~ ^[0-9a-f]{40}$ ]] || fail "the head of PR $pr is not a full 40-character sha: $head"
  order=$(review_order "$evidence")
  rm -f -- "$evidence/review.status" "$evidence/review-events.ndjson"
  "$script_dir/review-task.sh" "$scratch/task.md" "$pr" "$evidence"
  # env resets INT to its default: a job that a non-interactive shell starts in the background ignores INT, and the
  # review must end on INT the way it ends on TERM and HUP.
  "$script_dir/round-job.sh" env --default-signal=INT "$self" run "$scratch" "$evidence" "$order" "$head" \
    </dev/null >"$scratch/review.log" 2>&1 &
  job=$!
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
  local scratch=$1 evidence=$2 pid exit_status cause deadline
  [[ -r $scratch/review.pid ]] || fail "no review started in $scratch: review.pid is missing"
  pid=$(<"$scratch/review.pid")
  deadline=$(( SECONDS + ${REVIEW_RUN_WAIT_SECONDS:-600} ))
  until [[ -e $evidence/review.status ]]; do
    if ! kill -0 "$pid" 2>/dev/null; then
      if [[ -e $evidence/review.status ]]; then
        break
      fi
      fail "the review (pid $pid) ended with no review.status in $evidence: its job ended before it recorded the end;" \
        "see $scratch/review.log"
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
  run)
    (( $# == 5 )) || usage
    run_review "$2" "$3" "$4" "$5"
    ;;
  *)
    usage
    ;;
esac
