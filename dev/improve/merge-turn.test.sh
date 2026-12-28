#!/usr/bin/env bash
# Runs github-post.sh pr-merge inside a round against stub gh and stub charliebot on PATH, so no call reaches GitHub or
# the landing queue. The round's holder job runs in place (MERGE_TURN_JOB_LAUNCHER, merge-turn.sh), so the case needs
# no cgroup; round-job.test.sh proves the job's move into the round cgroup.
#
# The stub charliebot answers the landing queue's acquire with the turn when the case creates TURN_FILE, and with the
# queue's bound when the case creates BOUND_FILE. Each call is logged, so a case reads the entry's life: one acquire,
# and a release only when the holder ends. The stub gh keeps the pull request's head and state in files the case
# changes, and its merge is pinned to --match-head-commit as GitHub's is. The case runs in a clone whose origin is a
# local repository, because the main-movement gate fetches origin/main on every call; a case that lands on main uses
# main_moves.
#
# A case that acts during the wait acts on an event, never after a fixed time: run_call returns from a background call
# only once that call waits for the holder's result, and a case reads the holder's polls from its log or the stub gh's.
#
#   dev/improve/merge-turn.test.sh
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
POST=$SCRIPT_DIR/github-post.sh

TMP_ROOT=$(mktemp -d)
# The round's scope TMPDIR: a holder's state sits under it, so the test's own directory keeps it.
export TMPDIR=$TMP_ROOT/tmp
mkdir -p -- "$TMPDIR"

cleanup() {
  # A case that fails can leave its holder waiting; the holders this test started are ended here.
  local pid_file
  for pid_file in "$TMPDIR"/merge-turn/*/*/pid; do
    [[ -f $pid_file ]] && kill -KILL "$(<"$pid_file")" 2>/dev/null || true
  done
  rm -rf -- "$TMP_ROOT"
}
trap cleanup EXIT

export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
export HOME=$TMP_ROOT/home
export CHARLIEBOT_HOME=$TMP_ROOT/profile
export GH_LOG=$TMP_ROOT/gh.log
export CALLS_LOG=$TMP_ROOT/charliebot.log
export TURN_FILE=$TMP_ROOT/turn
export BOUND_FILE=$TMP_ROOT/bound
export WAIT_FAIL_FILE=$TMP_ROOT/wait-fail
export GH_STATE=$TMP_ROOT/gh-state
export IMPROVE_SKILLS_DIR=$TMP_ROOT/skills
export MERGE_SHA=3f1a0c2b9d8e7f6a5b4c3d2e1f0a9b8c7d6e5f4a
export RELEASED_FILE=$TMP_ROOT/released
export HEAD_READ_FAIL=$TMP_ROOT/head-read-fail
export HEAD_READ_FAIL_ONCE=$TMP_ROOT/head-read-fail-once
# The gate fetches origin/main, and the claim check reads each head, from the clone a case runs in. Its origin is a
# local repository that holds main; the moved head and the reviewed head are commits on main above that base.
export ORIGIN=$TMP_ROOT/origin.git
CLONE=$TMP_ROOT/clone
GIT_TEST=(-c user.name=test -c user.email=test@example.invalid)
git init -q --bare -b main "$ORIGIN"
git init -q -b main "$CLONE"
git -C "$CLONE" "${GIT_TEST[@]}" commit -q --allow-empty -m base
BASE_SHA=$(git -C "$CLONE" rev-parse --verify HEAD^{commit})
git -C "$CLONE" remote add origin "$ORIGIN"
git -C "$CLONE" push -q origin main
git -C "$CLONE" "${GIT_TEST[@]}" commit -q --allow-empty -m moved
MOVED_HEAD=$(git -C "$CLONE" rev-parse --verify HEAD^{commit})
git -C "$CLONE" "${GIT_TEST[@]}" commit -q --allow-empty -m reviewed
REVIEWED_HEAD=$(git -C "$CLONE" rev-parse --verify HEAD^{commit})
export REVIEWED_HEAD MOVED_HEAD
cd -- "$CLONE"
mkdir -p -- "$HOME/bin" "$CHARLIEBOT_HOME" "$GH_STATE" "$IMPROVE_SKILLS_DIR"
REAL_SLEEP=$(command -v sleep)
export REAL_SLEEP
export PATH=$HOME/bin:$PATH
# The posting script requires one leak pattern before any text leaves.
printf 'improve-test-pattern-never-present\n' >"$CHARLIEBOT_HOME/skills_leak_patterns.local.txt"
# The holder starts in place here: round-job.sh's cgroup move needs a cgroup the test user can write, which the build
# host's user lacks, and round-job.test.sh proves the move on the improve host.
printf '#!/usr/bin/env bash\nexec "$@"\n' >"$TMP_ROOT/launcher"
chmod 755 -- "$TMP_ROOT/launcher"
export MERGE_TURN_JOB_LAUNCHER=$TMP_ROOT/launcher

# A call prints nothing when it attaches to a holder. Its first `sleep 1` after that is merge_turn_wait's, so the stub
# sleep creates ATTACHED_FILE then. Only a background call has ATTACHED_FILE set, and a holder's own sleeps are told
# apart by --merge-hold-dir in their parent's command line.
cat >"$HOME/bin/sleep" <<'EOF'
#!/usr/bin/env bash
if [[ -n ${ATTACHED_FILE-} && $* == 1 ]] && ! grep -qaF -- --merge-hold-dir "/proc/$PPID/cmdline"; then
  : >"$ATTACHED_FILE"
fi
exec "$REAL_SLEEP" "$@"
EOF
chmod 755 -- "$HOME/bin/sleep"

# The stub gh refuses GraphQL reads and answers the REST reads of pr-merge and the merge itself. Its state is in GH_STATE: head, state, mcommit and the
# pull request's files, which the files endpoint answers through the call's own --jq filter (GH_STATE/files.json). A
# head read fails while HEAD_READ_FAIL exists, and once while HEAD_READ_FAIL_ONCE exists, which that read removes.
cat >"$HOME/bin/gh" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$GH_LOG"
if [[ $1 == pr && ( $2 == view || $2 == list ) ]]; then
  printf 'GraphQL: API rate limit already exceeded\n' >&2
  exit 1
fi
head=$(<"$GH_STATE/head")
state=$(<"$GH_STATE/state")
mcommit=$(<"$GH_STATE/mcommit")
body='No screenshot is named.'
[[ ! -e $GH_STATE/body ]] || body=$(<"$GH_STATE/body")
filter=${!#}
# rest_pull: the REST pull request. An open one carries a test merge commit, as GitHub's does.
rest_pull() {
  jq -n --arg state "$state" --arg head "$head" --arg mcommit "$mcommit" --arg body "$body" '{
    number: 5, state: (if $state == "OPEN" then "open" else "closed" end),
    merged_at: (if $state == "MERGED" then "2026-01-01T00:00:00Z" else null end),
    merge_commit_sha: (if $state == "MERGED" then $mcommit else "0000000000000000000000000000000000000000" end),
    draft: false, title: "topic", body: $body, head: {sha: $head, ref: "improve/test/topic"}}'
}
case "$*" in
  *'/pulls/5/files'*) jq --raw-output "$filter" "$GH_STATE/files.json" ;;
  *'/pulls/5 --jq '*)
    if [[ $filter == .head.sha ]]; then
      if [[ -e $HEAD_READ_FAIL_ONCE ]]; then
        rm -f -- "$HEAD_READ_FAIL_ONCE"
        printf 'stub gh: the head read failed once\n' >&2
        exit 1
      fi
      if [[ -e $HEAD_READ_FAIL ]]; then
        printf 'stub gh: the head read failed\n' >&2
        exit 1
      fi
    fi
    rest_pull | jq --raw-output "$filter"
    ;;
  *'/issues/5/comments'*)
    jq -n --arg head "$REVIEWED_HEAD" '[{body: "Review verdict on \($head)\n\nCode review: no issues found."}]' \
      | jq --raw-output "$filter"
    ;;
  *'pr merge'*)
    case "$*" in
      *"--match-head-commit $head"*) ;;
      *) printf 'GitHub refused the merge: the head moved\n' >&2; exit 1 ;;
    esac
    [[ $state == OPEN ]] || { printf 'the pull request is %s\n' "$state" >&2; exit 1; }
    if [[ ${GH_NO_MERGE:-0} != 1 ]]; then
      printf '%s\n' MERGED >"$GH_STATE/state"
      printf '%s\n' "$MERGE_SHA" >"$GH_STATE/mcommit"
    fi
    ;;
  # pr-merge writes the screenshots status on the head before it merges; the case reads the list.
  *'--method POST repos/'*'/statuses/'*) printf '%s\n' "$*" >>"$GH_STATE/statuses" ;;
  *) printf 'stub gh: unexpected call: %s\n' "$*" >&2; exit 1 ;;
esac
EOF
chmod 755 -- "$HOME/bin/gh"

# The stub charliebot logs each call. The queue's acquire waits for the turn, the bound, or the release of its entry,
# whichever the case makes; a release marks RELEASED_FILE, so an acquire whose holder was stopped ends too.
cat >"$HOME/bin/charliebot" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$CALLS_LOG"
case "$*" in
  'land queue '*'--help') ;;
  'land queue acquire --pr'*)
    if [[ -e $WAIT_FAIL_FILE ]]; then
      printf "%s\\n" '{"error": "waiting for the turn of PR 5 failed: git ls-remote timed out after 60.0s"}' >&2
      exit 1
    fi
    while [[ ! -e $TURN_FILE && ! -e $BOUND_FILE && ! -e $RELEASED_FILE ]]; do
      sleep 0.2
    done
    [[ -e $TURN_FILE ]] || exit 75
    ;;
  'land queue release '*) touch -- "$RELEASED_FILE" ;;
  # The classifier's reading: CHECK_OUT is its stdout and CHECK_STATUS its exit, each case's own; unset, it passes.
  'screenshots check '*)
    [[ -z ${CHECK_OUT-} ]] || printf '%s\n' "$CHECK_OUT"
    exit "${CHECK_STATUS-0}"
    ;;
  # The live sessions check's judgement of one View line: RESOLVE_OUT is its message and RESOLVE_STATUS its exit.
  'screenshots resolve '*)
    [[ -z ${RESOLVE_OUT-} ]] || printf '%s\n' "$RESOLVE_OUT"
    exit "${RESOLVE_STATUS-0}"
    ;;
  *) printf 'stub charliebot: unexpected call: %s\n' "$*" >&2; exit 1 ;;
esac
EOF
chmod 755 -- "$HOME/bin/charliebot"

# The round's launch directory: the facts a round's pr-merge reads. Its last path part is the owner of the queue entry.
round=$TMP_ROOT/round/20261204T0400Z-merge-turn
mkdir -p -- "$round"
printf 'github.com/owner/repo\n' >"$round/repository"
: >"$round/inflight-files.txt"
: >"$round/live-sessions.tsv"
: >"$round/round-events.ndjson"
export IMPROVE_LAUNCH_DIR=$round
export OWNER=20261204T0400Z-merge-turn

case_name=
fail_case() {
  printf 'FAIL %s: %s\n' "$case_name" "$*" >&2
  for file in "$TMP_ROOT/out" "$TMP_ROOT/err"; do
    [[ -e $file ]] && { printf -- '--- %s\n' "$file" >&2; cat -- "$file" >&2; }
  done
  exit 1
}

# reset_case: origin/main is back at the base, the queue turn, bound and release are absent, the pull request is open
# at the reviewed head with changed.txt as its one file, and the logs are empty.
reset_case() {
  git -C "$CLONE" push -q -f origin "$BASE_SHA:refs/heads/main"
  rm -f -- "$TURN_FILE" "$BOUND_FILE" "$WAIT_FAIL_FILE" "$RELEASED_FILE" "$HEAD_READ_FAIL" "$HEAD_READ_FAIL_ONCE" \
    "$GH_LOG" "$CALLS_LOG" "$GH_STATE/body"
  printf '%s\n' "$REVIEWED_HEAD" >"$GH_STATE/head"
  printf '%s\n' OPEN >"$GH_STATE/state"
  : >"$GH_STATE/mcommit"
  printf '[{"filename":"changed.txt"}]\n' >"$GH_STATE/files.json"
  : >"$GH_LOG"
  : >"$CALLS_LOG"
}

# main_moves <path>: lands a commit that changes <path> on origin/main, from a second clone, as another landing does.
# The case's clone fetches it when the gate runs.
main_moves() {
  local other=$TMP_ROOT/other
  rm -rf -- "$other"
  git clone -q -b main "$ORIGIN" "$other"
  printf 'landed by another pull request\n' >"$other/$1"
  git -C "$other" add -- "$1"
  git -C "$other" "${GIT_TEST[@]}" commit -q -m "another landing changes $1"
  git -C "$other" push -q origin main
}

# wait_until <what did not happen> <command...>: waits until the command succeeds, and fails the case after 30 s.
wait_until() {
  local what=$1 tries=0
  shift
  until "$@"; do
    tries=$((tries + 1))
    (( tries <= 300 )) || fail_case "$what"
    sleep 0.1
  done
}

# The case's pr-merge call: the status goes to got, the output to $TMP_ROOT/out and $TMP_ROOT/err. The call runs
# with the foreground bound the case sets, and the holder it starts inherits the same environment. A background call
# attaches to the holder that an earlier call left waiting, and run_call returns once it has.
run_call() {  # <foreground bound in seconds> [background]
  local bound=$1 status=0
  if [[ ${2-} == background ]]; then
    rm -f -- "$TMP_ROOT/attached"
    (
      ATTACHED_FILE=$TMP_ROOT/attached MERGE_TURN_WAIT_SECS=$bound MERGE_TURN_WATCH_SECS=1 \
        "$POST" pr-merge 5 >"$TMP_ROOT/out" 2>"$TMP_ROOT/err"
    ) &
    call_pid=$!
    wait_until "the background call never attached to the holder" test -e "$TMP_ROOT/attached"
    return 0
  fi
  MERGE_TURN_WAIT_SECS=$bound MERGE_TURN_WATCH_SECS=1 "$POST" pr-merge 5 >"$TMP_ROOT/out" 2>"$TMP_ROOT/err" \
    || status=$?
  got=$status
}

# wait_for_acquire: waits until the holder has entered the queue, so a case acts on a wait that has begun.
wait_for_acquire() {
  wait_until "the holder never entered the queue" grep -qsF 'land queue acquire --pr' "$CALLS_LOG"
}

wait_background() {
  local status=0
  wait "$call_pid" || status=$?
  got=$status
}

count_lines() {  # <pattern> <file>: the number of lines in <file> that match <pattern>
  grep -c -- "$1" "$2" || true
}

lines_reach() {  # <count> <pattern> <file>: whether <file> has at least <count> lines that match <pattern>
  (( $(count_lines "$2" "$3") >= $1 ))
}

# case 1: the turn arrives after the foreground bound. The first call ends at its bound with the holder still waiting, so
# the entry stays queued; a second call attaches to that holder, the turn arrives, and the holder merges the reviewed
# head and releases the entry. The queue sees one acquire, the review's verdict is read once, and the merge is pinned.
case_name='the turn arrives after the foreground bound'
reset_case
run_call 2
(( got == 76 )) || fail_case "the first call exits $got, want 76 at its bound"
grep -qF 'Rerun this pr-merge' "$TMP_ROOT/err" || fail_case "the bound does not name the rerun"
wait_for_acquire
(( $(count_lines 'land queue acquire --pr' "$CALLS_LOG") == 1 )) || fail_case "the holder's acquire count is not 1"
(( $(count_lines 'land queue release --pr' "$CALLS_LOG") == 0 )) || fail_case "the entry was released at the bound"
sleep 1
run_call 60 background
touch -- "$TURN_FILE"
wait_background
(( got == 0 )) || fail_case "the attached call exits $got, want 0 after the merge"
(( $(count_lines 'land queue acquire --pr' "$CALLS_LOG") == 1 )) || fail_case "a second acquire: the entry was re-entered"
(( $(count_lines 'pr merge' "$GH_LOG") == 1 )) || fail_case "the merge was not sent exactly once"
grep -qF -- "--match-head-commit $REVIEWED_HEAD" "$GH_LOG" || fail_case "the merge is not pinned to the reviewed head"
(( $(count_lines 'issues/5/comments' "$GH_LOG") == 1 )) || fail_case "the verdict was read more than once: a second review"
grep -qF "Reviewed head: $REVIEWED_HEAD" "$TMP_ROOT/out" || fail_case "the merged report names no reviewed head"
grep -qF "Merge commit: $MERGE_SHA" "$TMP_ROOT/out" || fail_case "the merged report names no merge commit"
grep -qxF 'State: MERGED' "$TMP_ROOT/out" || fail_case "the merged report's state line is not MERGED"
(( $(count_lines 'land queue release --pr' "$CALLS_LOG") == 1 )) ||
  fail_case "the holder did not release its entry once"

# case 2: GitHub returns success, but its readback still says OPEN. The report carries that state and the reviewed head.
case_name='the merge readback remains open'
reset_case
export GH_NO_MERGE=1
run_call 2
(( got == 76 )) || fail_case "the first call exits $got, want 76 at its bound"
wait_for_acquire
run_call 60 background
touch -- "$TURN_FILE"
wait_background
(( got == 4 )) || fail_case "the call exits $got, want 4 for an unconfirmed merge"
grep -qF "Reviewed head: $REVIEWED_HEAD" "$TMP_ROOT/out" || fail_case "the open report names no reviewed head"
grep -qF "GitHub head: $REVIEWED_HEAD" "$TMP_ROOT/out" || fail_case "the open report names no GitHub head"
grep -qxF 'State: OPEN' "$TMP_ROOT/out" || fail_case "the report's state line is not OPEN"
grep -qF 'readback shows state OPEN' "$TMP_ROOT/err" || fail_case "the open report names no reason"
unset GH_NO_MERGE

# case 3: the head moves during the wait. The holder notices the new head, ends its queue wait and releases the entry.
# Nothing merges, and the report reads the open state back with the reason.
case_name='the head moves during the wait'
reset_case
run_call 2
(( got == 76 )) || fail_case "the first call exits $got, want 76 at its bound"
wait_for_acquire
run_call 60 background
printf '%s\n' "$MOVED_HEAD" >"$GH_STATE/head"
wait_background
(( got == 1 )) || fail_case "the call exits $got, want 1: nothing merged"
(( $(count_lines 'pr merge' "$GH_LOG") == 0 )) || fail_case "a merge was sent after the head moved"
grep -qF "GitHub head: $MOVED_HEAD" "$TMP_ROOT/out" || fail_case "the report names no new head"
grep -qxF 'State: OPEN' "$TMP_ROOT/out" || fail_case "the report's state line is not OPEN"
grep -qF 'Merge commit' "$TMP_ROOT/out" && fail_case "the report names a merge commit for an open pull request"
grep -qF 'its head moved' "$TMP_ROOT/err" || fail_case "the reason for the refusal is not named"
grep -qF "its head moved to $MOVED_HEAD" "$TMP_ROOT/err" || fail_case "the refusal does not print the moved head"
(( $(count_lines 'land queue release --pr' "$CALLS_LOG") == 1 )) || fail_case "the holder did not release its entry"

# case 4: the queue's bound. The holder ends with the queue's exit 75: nothing merged, and the report carries GitHub's
# state readback.
case_name="the queue's bound ends the holder with 75"
reset_case
run_call 2
(( got == 76 )) || fail_case "the first call exits $got, want 76 at its bound"
wait_for_acquire
run_call 60 background
touch -- "$BOUND_FILE"
wait_background
(( got == 75 )) || fail_case "the call exits $got, want 75 at the queue's bound"
(( $(count_lines 'pr merge' "$GH_LOG") == 0 )) || fail_case "a merge was sent at the bound"
(( $(count_lines 'land queue release --pr' "$CALLS_LOG") == 0 )) || fail_case "the holder released an entry the queue had removed"
grep -qF 'the landing queue bound was reached' "$TMP_ROOT/err" || fail_case "the bound is not named"
grep -qF 'no merge was sent' "$TMP_ROOT/err" || fail_case "the bound does not say that no merge was sent"
grep -qxF 'State: OPEN' "$TMP_ROOT/out" || fail_case "the queue-bound report's state line is not OPEN"
grep -qF 'GitHub reads state OPEN' "$TMP_ROOT/err" || fail_case "the queue-bound report names no readback state"

# case 5: another landing changes a file the pull request changes while the holder waits for the turn. The turn then
# arrives, and the holder refuses at its merge request: exit 77, no merge sent, the entry released, and the refusal
# names the file.
case_name='a landing that changes a PR file during the wait refuses at the merge request'
reset_case
run_call 2
(( got == 76 )) || fail_case "the first call exits $got, want 76 at its bound"
wait_for_acquire
run_call 60 background
main_moves changed.txt
touch -- "$TURN_FILE"
wait_background
(( got == 77 )) || fail_case "the attached call exits $got, want 77"
(( $(count_lines 'pr merge' "$GH_LOG") == 0 )) || fail_case "a merge was sent after origin/main moved"
grep -qF 'changes changed.txt' "$TMP_ROOT/err" || fail_case "the refusal does not name the changed file"
grep -qF 'nothing was merged' "$TMP_ROOT/err" || fail_case "the refusal does not say that nothing was merged"
(( $(count_lines 'land queue release --pr' "$CALLS_LOG") == 1 )) ||
  fail_case "the holder did not release its entry once"

# case 6: a rerun after another landing changed a PR file stops the live holder. The rerun refuses before it attaches,
# the holder releases its entry and its directory is removed, and nothing merges.
case_name='a rerun after a landing that changes a PR file stops the holder and refuses'
reset_case
run_call 2
(( got == 76 )) || fail_case "the first call exits $got, want 76 at its bound"
wait_for_acquire
main_moves changed.txt
run_call 60
(( got == 77 )) || fail_case "the rerun exits $got, want 77"
(( $(count_lines 'pr merge' "$GH_LOG") == 0 )) || fail_case "a merge was sent after origin/main moved"
(( $(count_lines 'land queue release --pr' "$CALLS_LOG") == 1 )) ||
  fail_case "the stopped holder did not release its entry once"
[[ ! -e $TMPDIR/merge-turn/$OWNER/5 ]] || fail_case "the stopped holder's directory was kept"
grep -qF 'changes changed.txt' "$TMP_ROOT/err" || fail_case "the rerun's refusal does not name the changed file"

# case 7: pr-merge writes the charliebot/screenshots success status on the merge head before it merges, which is
# the status the agent's gh gate reads on a later merge of that PR.
case_name='pr-merge writes the screenshots status on the head before it merges'
reset_case
touch -- "$TURN_FILE"
run_call 60
(( got == 0 )) || fail_case "the merge exits $got, want 0"
grep -qF "POST repos/owner/repo/statuses/$REVIEWED_HEAD -f state=success -f context=charliebot/screenshots" "$GH_LOG" ||
  fail_case "no success status on the merge head"
status_at=$(grep -nF 'statuses/' "$GH_LOG" | head -1 | cut -d: -f1)
merge_at=$(grep -nF 'pr merge' "$GH_LOG" | head -1 | cut -d: -f1)
(( status_at < merge_at )) || fail_case "the status was written after the merge"

# case 8: a classification that exits 3 with no web page line is a protected change that needs no screenshots: it merges.
case_name='a protected change without a web page line merges'
reset_case
touch -- "$TURN_FILE"
export CHECK_STATUS=3 CHECK_OUT=$'protected path: 1 path(s)\ndev/improve/web-evidence.sh'
run_call 60
unset CHECK_STATUS CHECK_OUT
(( got == 0 )) || fail_case "the merge exits $got, want 0"
(( $(count_lines 'pr merge' "$GH_LOG") == 1 )) || fail_case "the merge was not sent"

# case 9: the same exit 3 with a web page line alters a page, so pr-merge needs the evidence directory and refuses.
case_name='a protected change that alters a page needs the evidence directory'
reset_case
touch -- "$TURN_FILE"
export CHECK_STATUS=3 CHECK_OUT=$'web page change: 1 path(s)\nprotected path: 1 path(s)\ndev/improve/web-evidence.sh'
run_call 60
unset CHECK_STATUS CHECK_OUT
(( got == 2 )) || fail_case "the merge exits $got, want 2"
grep -qF 'needs --evidence-dir' "$TMP_ROOT/err" || fail_case "the refusal does not name --evidence-dir"
(( $(count_lines 'pr merge' "$GH_LOG") == 0 )) || fail_case "a merge was sent"

# case 10: a web change whose View line names a session the live sessions record does not list is refused by that check
# before the classification: nothing merges and no status is written.
case_name='a web change whose View names an unlisted session is refused by the live sessions check'
reset_case
touch -- "$TURN_FILE"
printf 'Demo: demo.png\nView: /?session=unlisted\n' >"$GH_STATE/body"
export CHECK_STATUS=1 CHECK_OUT='the changed paths alter a web page, so this check needs --dir naming the evidence directory'
export RESOLVE_STATUS=1 RESOLVE_OUT='session unlisted is not in the live sessions record'
run_call 60
unset CHECK_STATUS CHECK_OUT RESOLVE_STATUS RESOLVE_OUT
(( got == 2 )) || fail_case "the merge exits $got, want 2"
grep -qF 'session unlisted is not in the live sessions record' "$TMP_ROOT/err" || fail_case "the refusal does not name the session"
grep -qF 'nothing was merged' "$TMP_ROOT/err" || fail_case "the refusal does not say that nothing was merged"
grep -qF 'needs --evidence-dir' "$TMP_ROOT/err" && fail_case "the classification refused before the live sessions check"
(( $(count_lines 'pr merge' "$GH_LOG") == 0 )) || fail_case "a merge was sent"
(( $(count_lines 'statuses/' "$GH_LOG") == 0 )) || fail_case "a status was written"

# case 11: the queue wait fails on a git read and never reads a head. The report names the wait failure and its
# underlying error, not a moved head, and nothing merges.
case_name='a queue wait that fails with no head read names the wait failure'
reset_case
touch -- "$WAIT_FAIL_FILE"
run_call 60
rm -f -- "$WAIT_FAIL_FILE"
(( got == 1 )) || fail_case "the call exits $got, want 1 for a failed queue wait"
grep -qF 'the landing queue wait failed' "$TMP_ROOT/err" || fail_case "the failed wait is not named"
grep -qF 'git ls-remote timed out after 60.0s' "$TMP_ROOT/err" || fail_case "the underlying read error is not printed"
grep -qF 'its head moved' "$TMP_ROOT/err" && fail_case "a failed wait with no head read reports a moved head"
(( $(count_lines 'pr merge' "$GH_LOG") == 0 )) || fail_case "a merge was sent after a failed wait"

# case 12: a head read that reads empty during the wait is a failed read, not a moved head. The wait goes on: the next
# poll reads the head again, the entry keeps its place, and the turn that then arrives merges the reviewed head.
case_name='an empty head read during the wait keeps the entry and the wait'
reset_case
run_call 2
(( got == 76 )) || fail_case "the first call exits $got, want 76 at its bound"
wait_for_acquire
run_call 60 background
printf '' >"$GH_STATE/head"
# A second named read shows that the wait went on after the first.
wait_until "the holder did not name two empty head reads" \
  lines_reach 2 'Cannot read the head of PR 5' "$TMPDIR/merge-turn/$OWNER/5/err"
kill -0 "$call_pid" 2>/dev/null || fail_case "the call ended on an empty head read, before the turn"
(( $(count_lines 'land queue release --pr' "$CALLS_LOG") == 0 )) ||
  fail_case "the entry was released on an empty head read"
printf '%s\n' "$REVIEWED_HEAD" >"$GH_STATE/head"
touch -- "$TURN_FILE"
wait_background
(( got == 0 )) || fail_case "the attached call exits $got, want 0 after the merge"
(( $(count_lines 'pr merge' "$GH_LOG") == 1 )) || fail_case "the merge was not sent exactly once"
grep -qF -- "--match-head-commit $REVIEWED_HEAD" "$GH_LOG" || fail_case "the merge is not pinned to the reviewed head"
grep -qF 'its head moved' "$TMP_ROOT/err" && fail_case "an empty head read is reported as a moved head"

# case 13: a head read fails once during the wait. The next poll reads the head again and it matches the reviewed head,
# so the wait goes on, the turn arrives, and the reviewed head merges. The failed read is named once.
case_name='a head read that fails once during the wait does not end the wait'
reset_case
run_call 2
(( got == 76 )) || fail_case "the first call exits $got, want 76 at its bound"
wait_for_acquire
run_call 60 background
touch -- "$HEAD_READ_FAIL_ONCE"
wait_until "the failing head read did not run" test ! -e "$HEAD_READ_FAIL_ONCE"
# A second head read after the failed one shows that the first was answered and the wait went on.
head_reads=$(count_lines ' \.head\.sha$' "$GH_LOG")
wait_until "the holder did not go on reading the head after the failed read" \
  lines_reach "$((head_reads + 2))" ' \.head\.sha$' "$GH_LOG"
touch -- "$TURN_FILE"
wait_background
(( got == 0 )) || fail_case "the attached call exits $got, want 0 after the merge"
(( $(count_lines 'pr merge' "$GH_LOG") == 1 )) || fail_case "the merge was not sent exactly once"
grep -qF -- "--match-head-commit $REVIEWED_HEAD" "$GH_LOG" || fail_case "the merge is not pinned to the reviewed head"
(( $(count_lines 'Cannot read the head of PR 5' "$TMP_ROOT/err") == 1 )) ||
  fail_case "the failed head read is not named once"
(( $(count_lines 'land queue acquire --pr' "$CALLS_LOG") == 1 )) || fail_case "the entry was acquired more than once"
(( $(count_lines 'land queue release --pr' "$CALLS_LOG") == 1 )) ||
  fail_case "the holder did not release its entry once"

# case 14: every head read fails during the wait. The wait goes on past several polls with the entry queued, and the
# queue's bound ends it: nothing merges.
case_name='head reads that always fail leave the wait to the queue bound'
reset_case
run_call 2
(( got == 76 )) || fail_case "the first call exits $got, want 76 at its bound"
wait_for_acquire
run_call 60 background
touch -- "$HEAD_READ_FAIL"
wait_until "the failed head reads are not each named" \
  lines_reach 2 'Cannot read the head of PR 5' "$TMPDIR/merge-turn/$OWNER/5/err"
kill -0 "$call_pid" 2>/dev/null || fail_case "the call ended on failed head reads, before the queue's bound"
(( $(count_lines 'land queue release --pr' "$CALLS_LOG") == 0 )) || fail_case "the entry was released during the wait"
touch -- "$BOUND_FILE"
wait_background
(( got == 75 )) || fail_case "the call exits $got, want 75 at the queue's bound"
(( $(count_lines 'pr merge' "$GH_LOG") == 0 )) || fail_case "a merge was sent with no head read"
(( $(count_lines 'land queue release --pr' "$CALLS_LOG") == 0 )) ||
  fail_case "the holder released an entry the queue had removed"
grep -qF 'the landing queue bound was reached' "$TMP_ROOT/err" || fail_case "the queue's bound is not named"

# case 15: the head moves at GitHub while every head read fails, so the watch never sees the move. The turn then
# arrives, and GitHub's pin to the reviewed head refuses the merge: nothing merges, and the report names the moved head.
case_name='a head moved behind failed head reads is refused by the head pin at the merge'
reset_case
run_call 2
(( got == 76 )) || fail_case "the first call exits $got, want 76 at its bound"
wait_for_acquire
run_call 60 background
touch -- "$HEAD_READ_FAIL"
printf '%s\n' "$MOVED_HEAD" >"$GH_STATE/head"
# One read may already be in flight when we count. The next starts after the move.
failed_reads=$(count_lines 'Cannot read the head of PR 5' "$TMPDIR/merge-turn/$OWNER/5/err")
wait_until "no head read failed after the head moved" \
  lines_reach "$((failed_reads + 2))" 'Cannot read the head of PR 5' "$TMPDIR/merge-turn/$OWNER/5/err"
touch -- "$TURN_FILE"
wait_background
(( got == 1 )) || fail_case "the call exits $got, want 1: nothing merged"
(( $(count_lines 'pr merge' "$GH_LOG") == 1 )) || fail_case "the merge was not sent once, at the pin"
grep -qF -- "--match-head-commit $REVIEWED_HEAD" "$GH_LOG" || fail_case "the merge is not pinned to the reviewed head"
grep -qxF 'State: OPEN' "$TMP_ROOT/out" || fail_case "the report's state line is not OPEN"
grep -qF "GitHub head: $MOVED_HEAD" "$TMP_ROOT/out" || fail_case "the report names no moved head"
(( $(count_lines 'land queue release --pr' "$CALLS_LOG") == 1 )) ||
  fail_case "the holder did not release its entry once"

# case 16: the screenshot check answers before it reads the changed paths, as the stub does on every call. The list is
# longer than a pipe's buffer (64 KiB), so a pipe's writer would still be writing when the check exits. The check's exit
# 0 decides alone, and the pull request merges.
case_name='a screenshot check that exits before it reads the changed paths keeps its own status'
reset_case
jq --null-input '[range(600) | {filename: ("\(.)/" + ("long-directory-name/" * 8) + "changed.txt")}]' \
  >"$GH_STATE/files.json"
(( $(wc -c <"$GH_STATE/files.json") > 65536 )) || fail_case "the changed paths fit a pipe's buffer"
touch -- "$TURN_FILE"
run_call 60
(( got == 0 )) || fail_case "the merge exits $got, want 0"
(( $(count_lines 'pr merge' "$GH_LOG") == 1 )) || fail_case "the merge was not sent exactly once"

printf 'PASS merge-turn: the turn after the bound, open readback, a head move, the queue bound, '
printf 'the main-movement gate, the screenshots status and classification of pr-merge, the live sessions refusal, '
printf 'a failed queue wait, an empty head read, a head read that fails once or always during the wait, and a head '
printf 'moved behind failed reads, and a screenshot check that exits before it reads the changed paths\n'
