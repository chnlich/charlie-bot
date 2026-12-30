#!/usr/bin/env bash
# Runs dev/improve/review-run.sh on a host with cgroup v2 and a running user systemd manager, as the improve host has.
#
#   dev/improve/review-run.test.sh
#
# The launcher starts its review as a round job, so the test makes a round cgroup as a round does and runs the launcher
# under it. The review is a stub `charliebot` that the test puts first on PATH: it records its arguments, working
# directory, cgroup and git transport, then does what FAKE_MODE names. A stub `gh` answers the head sha and body
# that start reads, from the files GH_HEAD_FILE and GH_BODY_FILE name, and the heads are commits of a synthetic clone
# that start's freshness and width checks read. The cases cover those refusals, each review end, a
# second review in one evidence directory, the repeat after a renewed login, the wait limit, an ended record, a
# keeper group kill, a start-call group kill, and starts outside a round cgroup.
# Test files stay under mktemp, and the round cgroup is removed on exit.
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
LAUNCHER=$SCRIPT_DIR/review-run.sh
case_name=

die() {
  printf 'FAIL %s: %s\n' "${case_name:-setup}" "$*" >&2
  exit 1
}

# round-cgroup.sh reports a failure through the runner's fail and STDERR_PREFIX, so the test defines both before it
# sources the module.
STDERR_PREFIX='improve review test:'
fail() {
  local code=$1
  shift
  printf '%s %s\n' "$STDERR_PREFIX" "$*" >&2
  exit "$code"
}

# The test's cgroup, as /proc/self/cgroup prints it after `0::`.
current_cgroup() {
  sed -n 's/^0:://p' /proc/self/cgroup
}

# The round job moves into the round cgroup under user@<uid>.service. A process outside that tree, such as an ssh
# session's, re-execs itself in a user scope there.
uid=$(id -u)
if [[ $(current_cgroup) != *"/user@$uid.service"* ]]; then
  if [[ -n ${REVIEW_RUN_TEST_IN_SCOPE:-} ]]; then
    die "this test needs a cgroup under user@$uid.service, which systemd-run --user --scope did not give it"
  fi
  runtime=${XDG_RUNTIME_DIR:-/run/user/$uid}
  XDG_RUNTIME_DIR=$runtime REVIEW_RUN_TEST_IN_SCOPE=1 DBUS_SESSION_BUS_ADDRESS=unix:path="$runtime/bus" \
    exec systemd-run --user --scope --collect --quiet -- "$BASH" "$SCRIPT_DIR/${BASH_SOURCE[0]##*/}" "$@"
fi

TMP=$(mktemp -d)
ROUND_CGROUP=
cleanup() {
  local status=$?
  if [[ -n $ROUND_CGROUP ]]; then
    round_cgroup_remove || printf 'review run test: cannot remove the round cgroup %s\n' "$ROUND_CGROUP" >&2
  fi
  rm -rf -- "$TMP"
  return "$status"
}
trap cleanup EXIT

# The review stub: `charliebot backend run`, as the launcher runs it. It records what it received and writes its event
# stream, then does what FAKE_MODE names: a verdict, a verdict with findings, partial text with a backend error line, a
# backend error line, no verdict, or a wait on a grandchild that the case ends.
mkdir -p -- "$TMP/bin"
cat >"$TMP/bin/charliebot" <<'STUB'
#!/usr/bin/env bash
printf '%s\n' "$@" >"$FAKE_ARGV"
pwd >"$FAKE_CWD"
sed -n 's/^0:://p' /proc/self/cgroup >"$FAKE_CGROUP"
printf '%s\n' "${GIT_SSH_COMMAND-unset}" >"$FAKE_GIT_SSH"
printf '%s\n' "$$" >"$FAKE_STUB_PID"
printf '{"event": "start", "mode": "%s"}\n' "$FAKE_MODE" >events.ndjson
case $FAKE_MODE in
  verdict)
    printf 'Code review: no issues found.\n'
    ;;
  findings)
    printf 'Code review: one finding.\n'
    ;;
  partial)
    printf 'Code review: a verdict cut short\n'
    printf '%s\n' '{"error": "the run ended with no final text"}' >&2
    exit 1
    ;;
  error)
    printf 'backend run: synthetic-option (synthetic) session S1\n' >&2
    printf '%s\n' '{"error": "the run ended with no final text\nresume handle: synthetic-option:S1"}' >&2
    exit 1
    ;;
  empty) ;;
  revoked*)
    # One line for each run of this case. The first run ends on a revoked token, as a recorded review did; the mode's
    # suffix says what happens to the login meanwhile and how a repeat ends.
    printf 'run\n' >>"$FAKE_RUNS"
    runs=$(wc -l <"$FAKE_RUNS")
    if [[ $runs == 1 && $FAKE_MODE != revoked_kept && $FAKE_MODE != revoked_late ]]; then
      printf 'CLAUDE_CODE_OAUTH_TOKEN=synthetic-new\n' >"$IMPROVE_LAUNCH_DIR/review/login"
    fi
    if [[ $runs == 2 && $FAKE_MODE == revoked ]]; then
      printf 'Code review: no issues found.\n'
      exit 0
    fi
    if [[ $FAKE_MODE != revoked_other ]]; then
      printf '%s\n' '{"type":"assistant","parent_tool_use_id":null,"error":"authentication_failed","is_api_error_message":true,"api_error_status":401,"api_error":"token_revoked"}' >>events.ndjson
    fi
    printf '%s\n' '{"error": "Warning: could not save the transcript"}' >&2
    exit 1
    ;;
  slow)
    sleep 3
    printf 'Code review: no issues found.\n'
    ;;
  wait)
    sleep 300 &
    printf '%s\n' "$!" >"$FAKE_GRANDCHILD"
    wait
    printf 'Code review: no issues found.\n'
    ;;
  codex)
    printf '{"type":"thread.started","thread_id":"%s"}\n' "$FAKE_THREAD_ID" >events.ndjson
    printf 'Code review: no issues found.\n'
    ;;
  codex_missing)
    printf '{"type":"thread.started","thread_id":"%s"}\n' "$FAKE_THREAD_ID" >events.ndjson
    printf 'Code review: no issues found.\n'
    ;;
esac
STUB
chmod +x -- "$TMP/bin/charliebot"
# The stub gh: start reads the pull request's head, head branch and body with exactly this call. GH_HEAD_SEQ,
# GH_BODY_SEQ and the git stub's sequences name per-call values: the count-th line, its last line past the end.
# Without a sequence the stub answers the single file every call.
cat >"$TMP/bin/gh" <<'STUB'
#!/usr/bin/env bash
seq_value() {
  local seq=$1 single=$2 count=$3 value
  if [[ -n $seq ]]; then
    value=$(sed -n "${count}p" "$seq")
    [[ -n $value ]] || value=$(tail -n 1 "$seq")
  else
    value=$(cat -- "$single")
  fi
  printf '%s\n' "$value"
}
[[ $1 == api && $* == *'--hostname github.com repos/example/charlie-bot/pulls/7 --jq '* ]] \
  || { printf 'gh stub: unexpected arguments: %s\n' "$*" >&2; exit 1; }
count=0
[[ -f $GH_COUNT_FILE ]] && count=$(<"$GH_COUNT_FILE")
count=$((count + 1))
printf '%s\n' "$count" >"$GH_COUNT_FILE"
head=$(seq_value "$GH_HEAD_SEQ" "$GH_HEAD_FILE" "$count")
branch=$(cat -- "$GH_BRANCH_FILE")
body=$(seq_value "$GH_BODY_SEQ" "$GH_BODY_FILE" "$count")
printf '%s\n' "$body" >"${GH_COUNT_FILE}.body"
jq -n --arg head "$head" --arg branch "$branch" --rawfile body "${GH_COUNT_FILE}.body" \
  '{head: {sha: $head, ref: $branch}, body: $body}' | jq -c "${!#}"
STUB
chmod +x -- "$TMP/bin/gh"
# The stub git: start's head agreement reads the head branch tip and refs/pull/7/head with one ls-remote of the
# round clone's origin. Every other git call goes to the real git.
cat >"$TMP/bin/git" <<'STUB'
#!/usr/bin/env bash
seq_value() {
  local seq=$1 single=$2 count=$3 value
  if [[ -n $seq ]]; then
    value=$(sed -n "${count}p" "$seq")
    [[ -n $value ]] || value=$(tail -n 1 "$seq")
  else
    value=$(cat -- "$single")
  fi
  printf '%s\n' "$value"
}
args=("$@")
if [[ ${args[0]-} == -C ]]; then args=("${args[@]:2}"); fi
if [[ ${args[0]-} != ls-remote ]]; then
  exec "$FAKE_REAL_GIT" "$@"
fi
[[ ${args[1]-} == origin ]] || { printf 'git stub: unexpected remote: %s\n' "${args[1]-}" >&2; exit 1; }
count=0
[[ -f $GIT_COUNT_FILE ]] && count=$(<"$GIT_COUNT_FILE")
count=$((count + 1))
printf '%s\n' "$count" >"$GIT_COUNT_FILE"
if [[ -n ${FAKE_REMOTE_ERROR:-} ]] && (( count <= ${FAKE_REMOTE_ERROR_CALLS:-count} )); then
  printf '%s\n' "$FAKE_REMOTE_ERROR" >&2
  exit 128
fi
branch=
pull=
for pattern in "${args[@]:2}"; do
  case $pattern in
    refs/heads/*) branch=${pattern#refs/heads/} ;;
    refs/pull/*/head) pull=${pattern#refs/pull/}; pull=${pull%/head} ;;
  esac
done
branch_file=${GIT_BRANCH_FILE:-$GH_HEAD_FILE}
pull_file=${GIT_PULL_FILE:-$GH_HEAD_FILE}
[[ -n $branch ]] \
  && printf '%s\t%s\n' "$(seq_value "$GIT_BRANCH_SEQ" "$branch_file" "$count")" "refs/heads/$branch"
printf '%s\t%s\n' "$(seq_value "$GIT_PULL_SEQ" "$pull_file" "$count")" "refs/pull/$pull/head"
STUB
chmod +x -- "$TMP/bin/git"
export FAKE_REAL_GIT=$(command -v git)
export PATH="$TMP/bin:$PATH"
# The round clone and its origin. start's checks read the head and origin/main there; the git stub answers only the
# ls-remote of the agreement read.
export CHARLIEBOT_REPO_ROOT=$TMP/repo
repo_git() {
  "$FAKE_REAL_GIT" -C "$CHARLIEBOT_REPO_ROOT" -c user.name=test -c user.email=test@example.invalid "$@"
}
"$FAKE_REAL_GIT" init -q --bare -b main "$TMP/origin.git"
"$FAKE_REAL_GIT" clone -q "$TMP/origin.git" "$CHARLIEBOT_REPO_ROOT" 2>/dev/null
mkdir -p -- "$CHARLIEBOT_REPO_ROOT/rust/src"
printf 'max_width = 100\n' >"$CHARLIEBOT_REPO_ROOT/rust/rustfmt.toml"
repeat() {
  local out
  printf -v out '%*s' "$2" ''
  printf '%s' "${out// /$1}"
}
# A wide line the base already holds, for the case that moves it.
MOVED="// $(repeat 'word ' 24)"
printf '%s\nfn a() {}\n' "$MOVED" >"$CHARLIEBOT_REPO_ROOT/rust/src/old.rs"
repo_git add -A
repo_git commit -qm base
repo_git push -q origin main
BASE=$(repo_git rev-parse HEAD)

# commit_head <path> <line>...: a commit on the base that writes the lines to the path; prints its sha.
commit_head() {
  local path=$1
  shift
  repo_git checkout -q --detach "$BASE"
  printf '%s\n' "$@" >"$CHARLIEBOT_REPO_ROOT/$path"
  repo_git add -A
  repo_git commit -qm "head $path"
  repo_git rev-parse HEAD
}
HEAD_A=$(commit_head rust/src/a.rs 'fn one() {}')
HEAD_B=$(commit_head rust/src/b.rs 'fn two() {}')
HEAD_C=3333333333333333333333333333333333333333
PR_BRANCH='improve/test/topic'
GH_DEFAULT_BODY=$'Demo: demo-home.png\nAfter: `after.png`'
export GH_HEAD_FILE=$TMP/gh-head GH_BODY_FILE=$TMP/gh-body GH_BRANCH_FILE=$TMP/gh-branch
printf '%s\n' "$HEAD_A" >"$GH_HEAD_FILE"
printf '%s\n' "$GH_DEFAULT_BODY" >"$GH_BODY_FILE"
printf '%s\n' "$PR_BRANCH" >"$GH_BRANCH_FILE"
export IMPROVE_LAUNCH_DIR=$TMP/launch
mkdir -p -- "$IMPROVE_LAUNCH_DIR/review"
printf '{}\n' >"$IMPROVE_LAUNCH_DIR/review/option.json"
printf 'github.com/example/charlie-bot\n' >"$IMPROVE_LAUNCH_DIR/repository"
# A case whose review does not end fails within this many seconds, not the default 600.
export REVIEW_RUN_WAIT_SECONDS=60

# The round cgroup and its removal are the runner's functions, read from the module the round sources. The removal's
# serve unit stop comes from its own module, sourced first.
source "$SCRIPT_DIR/trial-serve-units.sh"
source "$SCRIPT_DIR/round-cgroup.sh"
case_name='the round cgroup'
round_cgroup_create "review-run-test-$$"

# new_case <name> <stub mode>: the case's scratch and evidence directories, and the stub's record files. The gh and
# git stubs count their calls in the case's own files, a case's sequences start empty, and the pull request's served
# head, branch and body return to their defaults; a case that moves the served head writes the files again.
new_case() {
  case_name=$1
  case_dir=$TMP/$1
  scratch=$case_dir/scratch
  evidence=$case_dir/evidence
  mkdir -p -- "$scratch" "$evidence"
  printf '%s\n' "$HEAD_A" >"$GH_HEAD_FILE"
  printf '%s\n' "$GH_DEFAULT_BODY" >"$GH_BODY_FILE"
  printf '%s\n' "$PR_BRANCH" >"$GH_BRANCH_FILE"
  export FAKE_MODE=$2 FAKE_ARGV=$case_dir/argv FAKE_CWD=$case_dir/cwd FAKE_CGROUP=$case_dir/cgroup \
    FAKE_GIT_SSH=$case_dir/git-ssh FAKE_RUNS=$case_dir/runs FAKE_STUB_PID=$case_dir/stub.pid FAKE_GRANDCHILD=$case_dir/grandchild.pid \
    GH_COUNT_FILE=$case_dir/gh.count GIT_COUNT_FILE=$case_dir/git.count \
    GH_HEAD_SEQ= GH_BODY_SEQ= GIT_BRANCH_SEQ= GIT_PULL_SEQ= GIT_BRANCH_FILE= GIT_PULL_FILE=
  unset FAKE_REMOTE_ERROR FAKE_REMOTE_ERROR_CALLS
}

# start_review: start the case's review. start returns once the review's job has written its pid.
start_review() {
  "$LAUNCHER" start "$scratch" 7 "$evidence" >"$case_dir/start.out" 2>"$case_dir/start.err" \
    || die "start exited $?: $(cat -- "$case_dir/start.err")"
}

# short_window_kit: a copy of the kit with a short agreement window, so a refusal does not wait the real one.
short_window_kit() {
  cp -r -- "$SCRIPT_DIR" "$case_dir/kit"
  sed -i 's/^readonly HEAD_AGREE_SECONDS=60$/readonly HEAD_AGREE_SECONDS=4/' "$case_dir/kit/review-run.sh"
  grep -qx 'readonly HEAD_AGREE_SECONDS=4' "$case_dir/kit/review-run.sh" || die 'the agreement window was not shortened'
}

# wait_review <exit status wanted>: run wait for the case, and check its exit status.
wait_review() {
  local want=$1 got=0
  "$LAUNCHER" wait "$scratch" "$evidence" >"$case_dir/wait.out" 2>"$case_dir/wait.err" || got=$?
  (( got == want )) || die "wait exited $got, want $want; stdout: $(cat -- "$case_dir/wait.out")" \
    "stderr: $(cat -- "$case_dir/wait.err")"
}

# status_line <key>: the value of one line of the case's review.status.
status_line() {
  sed -n "s/^$1=//p" "$evidence/review.status"
}

# record_has <file> <line>: the file holds the line, read whole.
record_has() {
  grep -qxF -- "$2" "$1" || die "$1 lacks the line $2: $(<"$1")"
}

# wait_for_file <path>: poll for a non-empty file, up to 10 s.
wait_for_file() {
  local i
  for (( i = 0; i < 100; i++ )); do
    [[ -s $1 ]] && return 0
    sleep 0.1
  done
  return 1
}

# alive <pid>: whether the process runs. A zombie does not count.
alive() {
  local stat rest
  stat=$(cat "/proc/$1/stat" 2>/dev/null) || return 1
  rest=${stat##*\)}
  [[ ${rest:1:1} != Z ]]
}

# wait_gone <pid>: poll until the process no longer runs, up to 5 s.
wait_gone() {
  local i
  for (( i = 0; i < 50; i++ )); do
    alive "$1" || return 0
    sleep 0.1
  done
  return 1
}

# stop_case <signal> <exit status>: a review that a stop signal ends records the status and the signal, and its
# child's group is gone.
stop_case() {
  local signal=$1 want_status=$2 pid grandchild
  new_case "stop-$signal" wait
  start_review
  pid=$(<"$scratch/review.pid")
  wait_for_file "$FAKE_GRANDCHILD" || die 'the review wrote no grandchild pid'
  grandchild=$(<"$FAKE_GRANDCHILD")
  kill -s "$signal" "$pid"
  wait_review 1
  [[ $(status_line exit_status) == "$want_status" ]] \
    || die "exit_status is $(status_line exit_status), want $want_status"
  [[ $(status_line cause) == *"SIG$signal"* ]] || die "cause does not name SIG$signal: $(status_line cause)"
  wait_gone "$grandchild" || die "the review's grandchild $grandchild outlived the stop"
  wait_gone "$pid" || die "the job $pid outlived the stop"
}

case_name='a verdict'
new_case verdict verdict
start_review
[[ $(<"$case_dir/start.out") == "review started: pid $(<"$scratch/review.pid")" ]] \
  || die "start printed $(<"$case_dir/start.out")"
wait_review 0
[[ $(<"$case_dir/wait.out") == *'exit_status=0'* && $(<"$case_dir/wait.out") == *'cause=verdict written'* ]] \
  || die "wait printed $(<"$case_dir/wait.out"), want the status"
[[ $(status_line exit_status) == 0 && $(status_line cause) == 'verdict written' ]] \
  || die "review.status reads $(<"$evidence/review.status")"
[[ $(<"$scratch/verdict.txt") == 'Code review: no issues found.' ]] || die "the verdict is $(<"$scratch/verdict.txt")"
[[ -s $evidence/review-events.ndjson ]] || die 'the event stream was not kept in the evidence directory'
[[ $(<"$evidence/review-1-verdict.txt") == 'Code review: no issues found.' ]] \
  || die "the verdict is not kept under its order: $(<"$evidence/review-1-verdict.txt")"
cmp -s "$evidence/review-1.status" "$evidence/review.status" || die 'review-1.status differs from review.status'
cmp -s "$evidence/review-1-events.ndjson" "$evidence/review-events.ndjson" \
  || die 'review-1-events.ndjson differs from review-events.ndjson'
record_has "$evidence/review-1.status" 'review=1'
record_has "$evidence/review-1.status" "head=$HEAD_A"
record_has "$evidence/review-1.status" 'exit_status=0'
real_scratch=$(realpath -- "$scratch")
real_evidence=$(realpath -- "$evidence")
want_argv=$(printf '%s\n' backend run --launch "$IMPROVE_LAUNCH_DIR/review" --task-file "$real_scratch/task.md")
[[ $(<"$case_dir/argv") == "$want_argv" ]] || die "the review received $(<"$case_dir/argv")"
[[ $(<"$case_dir/cwd") == "$real_scratch" ]] || die "the review ran in $(<"$case_dir/cwd"), not its scratch directory"
[[ $(<"$case_dir/cgroup") == "${ROUND_CGROUP#/sys/fs/cgroup}" ]] \
  || die "the review ran in $(<"$case_dir/cgroup"), not the round cgroup $ROUND_CGROUP"
[[ $(head -n 1 -- "$scratch/task.md") == '# Code review task' ]] || die 'the task file lacks the review prompt'
grep -qx 'PR: 7' "$scratch/task.md" || die 'the task file does not name the pull request'
grep -qxF "EVIDENCE: $real_evidence" "$scratch/task.md" || die 'the task file does not name the evidence directory'
grep -qxF "IMAGE: $real_evidence/demo-home.png" "$scratch/task.md" || die 'the task file does not list the images of the body'
grep -q 'ConnectTimeout=10' "$case_dir/git-ssh" && grep -q 'ServerAliveInterval=15' "$case_dir/git-ssh" \
  || die "the review's git transport has no timeout: $(<"$case_dir/git-ssh")"
case_name='a verdict, started again in the same scratch directory'
status=0
"$LAUNCHER" start "$scratch" 7 "$evidence" 2>"$case_dir/again.err" || status=$?
(( status == 1 )) || die "a second start exited $status, want 1"
grep -q 'already started' "$case_dir/again.err" || die 'the refusal does not say the review already started'

case_name='two reviews in one round keep both records'
new_case two-reviews verdict
start_review
wait_review 0
cp -- "$evidence/review-1.status" "$case_dir/review-1.status.before"
cp -- "$evidence/review-1-verdict.txt" "$case_dir/review-1-verdict.before"
cp -- "$evidence/review-1-events.ndjson" "$case_dir/review-1-events.before"
scratch=$case_dir/scratch-2
mkdir -p -- "$scratch"
printf '%s\n' "$HEAD_B" >"$GH_HEAD_FILE"
export FAKE_MODE=findings
start_review
wait_review 0
cmp -s "$case_dir/review-1.status.before" "$evidence/review-1.status" || die 'the second review changed review-1.status'
cmp -s "$case_dir/review-1-verdict.before" "$evidence/review-1-verdict.txt" \
  || die 'the second review changed the first verdict'
cmp -s "$case_dir/review-1-events.before" "$evidence/review-1-events.ndjson" \
  || die 'the second review changed the first event copy'
record_has "$evidence/review-1.status" 'review=1'
record_has "$evidence/review-1.status" "head=$HEAD_A"
record_has "$evidence/review-2.status" 'review=2'
record_has "$evidence/review-2.status" "head=$HEAD_B"
record_has "$evidence/review-2.status" 'exit_status=0'
[[ $(<"$evidence/review-2-verdict.txt") == 'Code review: one finding.' ]] \
  || die "the second verdict is not kept under its order: $(<"$evidence/review-2-verdict.txt")"
grep -q '"mode": "verdict"' "$evidence/review-1-events.ndjson" || die 'review-1-events.ndjson is not the first review'
grep -q '"mode": "findings"' "$evidence/review-2-events.ndjson" || die 'review-2-events.ndjson is not the second review'
cmp -s "$evidence/review.status" "$evidence/review-2.status" || die 'review.status does not hold the second review'
cmp -s "$evidence/review-events.ndjson" "$evidence/review-2-events.ndjson" \
  || die 'review-events.ndjson does not hold the second review'

case_name='a failed review keeps the verdict text it wrote'
new_case partial partial
start_review
wait_review 1
[[ $(<"$evidence/review-1-verdict.txt") == 'Code review: a verdict cut short' ]] \
  || die "the failed review's verdict is not kept: $(<"$evidence/review-1-verdict.txt")"
record_has "$evidence/review-1.status" 'review=1'
record_has "$evidence/review-1.status" 'exit_status=1'
record_has "$evidence/review-1.status" 'cause={"error": "the run ended with no final text"}'
cmp -s "$evidence/review.status" "$evidence/review-1.status" || die 'review.status does not hold the failed review'

case_name='a backend error line'
new_case error error
start_review
wait_review 1
[[ $(status_line exit_status) == 1 ]] || die "exit_status is $(status_line exit_status), want 1"
want_cause='cause={"error": "the run ended with no final text\nresume handle: synthetic-option:S1"}'
grep -qxF "$want_cause" "$evidence/review.status" \
  || die "review.status does not carry the error line: $(<"$evidence/review.status")"
grep -q 'no verdict or a non-zero status' "$case_dir/wait.err" || die 'wait does not name the failure'

# revoked_case <name> <mode>: a case whose review holds a login; the mode drives the stub's runs.
revoked_case() {
  new_case "$1" "$2"
  printf 'CLAUDE_CODE_OAUTH_TOKEN=synthetic-old\n' >"$IMPROVE_LAUNCH_DIR/review/login"
}

# runs_are <count>: the review ran that many times.
runs_are() {
  [[ $(wc -l <"$case_dir/runs") == "$1" ]] || die "the review ran $(wc -l <"$case_dir/runs") times, want $1"
}

# no_token_kept: no record or log of the case holds a token.
no_token_kept() {
  ! grep -rqE 'synthetic-(old|new)' "$evidence" "$scratch/review.log" "$case_dir/wait.out" "$case_dir/wait.err" \
    || die 'a token reached a record or a log'
}

AUTH_CAUSE='cause=authentication failure: token_revoked (HTTP 401)'

case_name='a review cut off by a renewed login runs again and keeps its order'
revoked_case revoked revoked
start_review
wait_review 0
runs_are 2
[[ $(<"$evidence/review-1-verdict.txt") == 'Code review: no issues found.' ]] \
  || die "the verdict is $(<"$evidence/review-1-verdict.txt")"
record_has "$evidence/review-1.status" 'exit_status=0'
! grep -q authentication_failed "$evidence/review-1-events.ndjson" || die 'the events hold the first run'
[[ $(grep -c 'review 1 runs again' "$scratch/review.log") == 1 ]] || die "review.log reads $(<"$scratch/review.log")"
no_token_kept
scratch=$case_dir/scratch-2
mkdir -p -- "$scratch"
export FAKE_MODE=verdict
start_review
wait_review 0
record_has "$evidence/review-2.status" 'review=2'

case_name='the repeat fails the same way: two runs, failed'
revoked_case revoked-twice revoked_twice
start_review
wait_review 1
runs_are 2
record_has "$evidence/review-1.status" "$AUTH_CAUSE"
no_token_kept

case_name='another failure while the login changes: one run'
revoked_case revoked-other revoked_other
start_review
wait_review 1
runs_are 1
record_has "$evidence/review-1.status" 'cause={"error": "Warning: could not save the transcript"}'

case_name='the login never changes: one run, failed, the cause names the authentication failure'
revoked_case revoked-kept revoked_kept
cp -r -- "$SCRIPT_DIR" "$case_dir/kit"
sed -i 's/^readonly REVIEW_LOGIN_WAIT_SECONDS=60$/readonly REVIEW_LOGIN_WAIT_SECONDS=3/' "$case_dir/kit/review-run.sh"
grep -qx 'readonly REVIEW_LOGIN_WAIT_SECONDS=3' "$case_dir/kit/review-run.sh" || die 'the login wait was not shortened'
LAUNCHER=$case_dir/kit/review-run.sh start_review
wait_review 1
runs_are 1
record_has "$evidence/review-1.status" "$AUTH_CAUSE"
no_token_kept

for signal in TERM INT; do
  case_name="a stop by $signal during the wait for a new login"
  revoked_case "revoked-stop-$signal" revoked_late
  start_review
  wait_for_file "$case_dir/runs" || die 'the review did not run'
  wait_gone "$(<"$FAKE_STUB_PID")" || die 'the first run did not end'
  status=0
  REVIEW_RUN_WAIT_SECONDS=2 "$LAUNCHER" wait "$scratch" "$evidence" >"$case_dir/still.out" 2>&1 || status=$?
  (( status == 3 )) || die "wait exited $status while the run waits for the login, want 3"
  kill -s "$signal" "$(<"$scratch/review.pid")"
  REVIEW_RUN_WAIT_SECONDS=10 wait_review 1
  [[ $(status_line cause) == "stopped by SIG$signal "* ]] || die "cause is $(status_line cause)"
  runs_are 1
done
rm -f -- "$IMPROVE_LAUNCH_DIR/review/login"

case_name='an empty verdict'
new_case empty empty
start_review
wait_review 1
[[ $(status_line exit_status) == 0 ]] || die "exit_status is $(status_line exit_status), want 0"
[[ $(status_line cause) == 'empty verdict: '* ]] || die "cause is $(status_line cause), want the empty verdict"

case_name='a stop by TERM'
stop_case TERM 143

case_name='a stop by INT'
stop_case INT 130

case_name='a stop by HUP'
stop_case HUP 129

case_name='a review still running at the wait limit exits 3, and a later wait reads its end'
new_case still-running wait
start_review
pid=$(<"$scratch/review.pid")
status=0
REVIEW_RUN_WAIT_SECONDS=1 "$LAUNCHER" wait "$scratch" "$evidence" >"$case_dir/still.out" 2>"$case_dir/still.err" \
  || status=$?
(( status == 3 )) || die "wait exited $status, want 3"
grep -q 'still runs' "$case_dir/still.out" || die 'the still-running answer does not say so'
kill -s TERM "$pid"
wait_review 1
[[ $(status_line exit_status) == 143 ]] || die "exit_status is $(status_line exit_status), want 143"

case_name='a killed job records its signal, times and log in evidence'
new_case job-killed wait
start_review
pid=$(<"$scratch/review.pid")
wait_for_file "$FAKE_GRANDCHILD" || die 'the review wrote no grandchild pid'
kill -s KILL "$pid"
status=0
"$LAUNCHER" wait "$scratch" "$evidence" 2>"$case_dir/killed.err" || status=$?
(( status == 1 )) || die "wait exited $status, want 1"
grep -q 'ended with no review.status' "$case_dir/killed.err" || die 'the wait does not name the missing status'
grep -qF "$evidence/review-1-ended.txt" "$case_dir/killed.err" \
  || die 'wait does not name the ended record'
[[ ! -e $evidence/review.status ]] || die 'a killed review wrote review.status'
record_has "$evidence/review-1-ended.txt" 'review=1'
record_has "$evidence/review-1-ended.txt" "head=$(<"$GH_HEAD_FILE")"
record_has "$evidence/review-1-ended.txt" 'exit_status=137'
record_has "$evidence/review-1-ended.txt" 'cause=killed by SIGKILL'
if ! grep -q '^start=20[0-9][0-9]-' "$evidence/review-1-ended.txt" \
  || ! grep -q '^end=20[0-9][0-9]-' "$evidence/review-1-ended.txt"; then
  die "record lacks times: $(<"$evidence/review-1-ended.txt")"
fi
[[ -e $evidence/review-1-review.log ]] \
  || die 'ended record does not keep review.log'
cp -- "$evidence/review-1-ended.txt" "$case_dir/ended.before"

# A partial status and ended record share an order. The next review takes
# order 2, and the first record stays unchanged.
first_stub=$(<"$FAKE_STUB_PID")
printf 'review=1\n' >"$evidence/review-1.status"
scratch=$case_dir/scratch-2
mkdir -p -- "$scratch"
export FAKE_MODE=verdict
start_review
wait_review 0
record_has "$evidence/review-2.status" 'review=2'
cmp -s "$case_dir/ended.before" "$evidence/review-1-ended.txt" \
  || die 'the second review changed the first ended record'
kill -s KILL -- "-$first_stub" 2>/dev/null || true

case_name='keeper group kill leaves the review to write status'
new_case keeper-killed wait
start_review
keeper=$(<"$scratch/keeper.pid")
wait_for_file "$FAKE_STUB_PID" || die 'the review did not start its backend'
wait_for_file "$FAKE_GRANDCHILD" || die 'the review wrote no backend grandchild pid'
grandchild=$(<"$FAKE_GRANDCHILD")
# round-job.sh calls setsid --wait from a group leader here, so keeper.pid names its waiter.
# The review form's parent is the keeper running in the new session.
review_pid=$(<"$scratch/review.pid")
stub_pid=$(<"$FAKE_STUB_PID")
real_keeper=$(ps -o ppid= -p "$review_pid" | tr -d '[:space:]')
[[ $real_keeper =~ ^[0-9]+$ ]] || die "review pid $review_pid has no keeper parent"
[[ $real_keeper != "$keeper" ]] || die "keeper.pid names the setsid --wait parent $keeper"
keeper_group=$(ps -o pgid= -p "$real_keeper" | tr -d '[:space:]')
[[ $keeper_group == "$real_keeper" ]] \
  || die "the keeper $real_keeper is not the leader of its process group $keeper_group"
review_group=$(ps -o pgid= -p "$review_pid" | tr -d '[:space:]')
[[ $review_group != "$keeper_group" ]] \
  || die "the review $review_pid shares the keeper's process group $keeper_group"
real_scratch=$(realpath -- "$scratch")
real_evidence=$(realpath -- "$evidence")
keeper_command=$(ps -o args= -p "$real_keeper")
[[ $keeper_command == *"$LAUNCHER keep $real_scratch $real_evidence "* ]] \
  || die "review pid $review_pid has unexpected parent $real_keeper: $keeper_command"
alive "$real_keeper" || die "the real keeper $real_keeper is not alive before the group kill"
alive "$stub_pid" || die "the backend stub $stub_pid is not alive when the keeper group is killed"
kill -s KILL -- "-$keeper_group"
wait_gone "$real_keeper" || die "the real keeper $real_keeper survived its group kill"
wait_gone "$keeper" || die "the setsid --wait parent $keeper outlived the keeper"
alive "$stub_pid" || die "the backend stub $stub_pid did not survive the keeper group kill"
kill -s TERM "$grandchild"
wait_gone "$grandchild" || die "the backend grandchild $grandchild survived its stop"
wait_review 0
record_has "$evidence/review-1.status" 'exit_status=0'
[[ ! -e $evidence/review-1-ended.txt ]] \
  || die 'a surviving review wrote an ended record'

case_name='the review survives when the start-call group is killed'
new_case call-group slow
set -m
(
  "$LAUNCHER" start "$scratch" 7 "$evidence" \
    >"$case_dir/start.out" 2>"$case_dir/start.err"
) &
call=$!
set +m
if ! wait "$call"; then
  die "start call failed: $(<"$case_dir/start.err")"
fi
kill -s KILL -- "-$call" 2>/dev/null || true
wait_review 0
if [[ $(status_line exit_status) != 0 ]] || \
  [[ $(status_line cause) != 'verdict written' ]]; then
  die "review.status reads $(<"$evidence/review.status")"
fi

case_name='a start outside a round cgroup names the variable and starts nothing'
new_case refused verdict
status=0
env -u CHARLIEBOT_SESSION_CGROUP "$LAUNCHER" start "$scratch" 7 "$evidence" 2>"$case_dir/refused.err" || status=$?
(( status == 1 )) || die "start exited $status, want 1"
grep -q CHARLIEBOT_SESSION_CGROUP "$case_dir/refused.err" || die 'the refusal does not name CHARLIEBOT_SESSION_CGROUP'
[[ ! -e $scratch/review.pid ]] || die 'a review started outside the round cgroup'

case_name='a start whose cgroup has no memory.events names the file and starts nothing'
new_case no-events verdict
status=0
CHARLIEBOT_SESSION_CGROUP=$TMP/not-a-cgroup "$LAUNCHER" start "$scratch" 7 "$evidence" 2>"$case_dir/no-events.err" \
  || status=$?
(( status == 1 )) || die "start exited $status, want 1"
grep -q 'memory.events' "$case_dir/no-events.err" || die 'the refusal does not name memory.events'
[[ ! -e $scratch/review.pid ]] || die 'a review started without its cgroup'

case_name='a Codex review keeps its rollout under evidence/review-codex and clears it on the next review'
new_case codex-rollout codex
export FAKE_THREAD_ID='01a26861-85cc-7290-bee1-b3237d236dac'
review_codex_home=$case_dir/review-codex-home
mkdir -p -- "$review_codex_home/sessions/2026/12/11"
rollout_name="rollout-2026-12-11T19-52-31-${FAKE_THREAD_ID}.jsonl"
printf '{"type":"event_msg"}\n' >"$review_codex_home/sessions/2026/12/11/$rollout_name"
printf 'CODEX_HOME=%s\n' "$review_codex_home" >"$IMPROVE_LAUNCH_DIR/review/login"
start_review
wait_review 0
cmp -s "$review_codex_home/sessions/2026/12/11/$rollout_name" "$evidence/review-1-rollout.jsonl" \
  || die 'the kept numbered rollout does not match'
cmp -s "$review_codex_home/sessions/2026/12/11/$rollout_name" "$evidence/review-codex/sessions/$rollout_name" \
  || die 'evidence/review-codex lacks the kept rollout'
rm -f -- "$IMPROVE_LAUNCH_DIR/review/login"
scratch=$case_dir/scratch-2
mkdir -p -- "$scratch"
export FAKE_MODE=verdict
start_review
wait_review 0
[[ ! -e $evidence/review-codex ]] || die 'a second review did not clear the prior review-codex directory'

case_name='a Codex review with a missing rollout records an error status'
new_case codex-missing codex_missing
export FAKE_THREAD_ID='01a26861-85cc-7290-bee1-000000000000'
printf 'CODEX_HOME=%s\n' "$case_dir/empty-codex-home" >"$IMPROVE_LAUNCH_DIR/review/login"
start_review
wait_review 1
rm -f -- "$IMPROVE_LAUNCH_DIR/review/login"
grep -q 'no rollout was found' "$case_dir/wait.err" || die "wait.err lacks missing rollout cause: $(<"$case_dir/wait.err")"

case_name='the three head readings agree at once, with no re-read'
new_case heads-agree verdict
start_review
wait_review 0
record_has "$evidence/review-1.status" "head=$HEAD_A"
[[ $(<"$case_dir/gh.count") == 1 && $(<"$case_dir/git.count") == 1 ]] \
  || die "the agreeing start read more than once: gh $(<"$case_dir/gh.count"), git $(<"$case_dir/git.count")"

case_name="the pull request's headRefOid lags, then the readings agree on the new head and body"
new_case pr-head-lags verdict
printf '%s\n%s\n' "$HEAD_C" "$HEAD_A" >"$case_dir/gh-head.seq"
printf 'Demo: old-home.png\nDemo: demo-home.png\n' >"$case_dir/gh-body.seq"
export GH_HEAD_SEQ=$case_dir/gh-head.seq GH_BODY_SEQ=$case_dir/gh-body.seq
start_review
wait_review 0
record_has "$evidence/review-1.status" "head=$HEAD_A"
[[ $(<"$case_dir/gh.count") == 2 ]] \
  || die "the lagging head was read $(<"$case_dir/gh.count") times, want 2"
[[ $(<"$scratch/body.md") == 'Demo: demo-home.png' ]] \
  || die "body.md holds the lagging body: $(<"$scratch/body.md")"
real_evidence=$(realpath -- "$evidence")
grep -qxF "IMAGE: $real_evidence/demo-home.png" "$scratch/task.md" \
  || die 'the task file does not name the agreed body image'
! grep -q 'old-home' "$scratch/task.md" || die 'the task file names the lagging body'

case_name='refs/pull/7/head alone lags, then the readings agree'
new_case pull-head-lags verdict
printf '%s\n%s\n' "$HEAD_C" "$HEAD_A" >"$case_dir/git-pull.seq"
export GIT_PULL_SEQ=$case_dir/git-pull.seq
start_review
wait_review 0
record_has "$evidence/review-1.status" "head=$HEAD_A"
[[ $(<"$case_dir/git.count") == 2 && $(<"$case_dir/gh.count") == 2 ]] \
  || die "the lagging pull ref was not re-read: git $(<"$case_dir/git.count"), gh $(<"$case_dir/gh.count")"

case_name='the readings never agree: start fails, names the three values and writes no record'
new_case heads-never-agree verdict
printf '%s\n' "$HEAD_C" >"$case_dir/git-pull"
export GIT_PULL_FILE=$case_dir/git-pull
short_window_kit
status=0
"$case_dir/kit/review-run.sh" start "$scratch" 7 "$evidence" \
  >"$case_dir/start.out" 2>"$case_dir/start.err" || status=$?
(( status == 1 )) || die "start exited $status, want 1"
grep -qF "headRefOid=$HEAD_A" "$case_dir/start.err" || die "the refusal lacks headRefOid: $(<"$case_dir/start.err")"
grep -qF "refs/heads/improve/test/topic=$HEAD_A" "$case_dir/start.err" \
  || die "the refusal lacks the head branch tip: $(<"$case_dir/start.err")"
grep -qF "refs/pull/7/head=$HEAD_C" "$case_dir/start.err" \
  || die "the refusal lacks the pull ref: $(<"$case_dir/start.err")"
grep -q 'no review started' "$case_dir/start.err" || die 'the refusal does not say no review started'
[[ ! -s $case_dir/start.out ]] || die 'a refused start printed output'
[[ ! -e $scratch/review.pid && ! -e $scratch/review.start && ! -e $scratch/task.md \
  && ! -e $scratch/body.md && ! -e $evidence/review-1.status && ! -e $evidence/review.status ]] \
  || die 'a refused start wrote a record'

SERVER_ERROR="fatal: unable to access 'https://github.com/example/charlie-bot/': The requested URL returned error: 500"

case_name='a head read fails with a server error, then the next one answers'
new_case heads-error-once verdict
export FAKE_REMOTE_ERROR=$SERVER_ERROR FAKE_REMOTE_ERROR_CALLS=1
start_review
wait_review 0
record_has "$evidence/review-1.status" "head=$HEAD_A"
[[ $(<"$case_dir/git.count") == 2 ]] || die "the failed head read was not re-read: git $(<"$case_dir/git.count")"

case_name='every head read fails: start reads to the end of the window and names the git error'
new_case heads-error-always verdict
export FAKE_REMOTE_ERROR=$SERVER_ERROR
short_window_kit
status=0
"$case_dir/kit/review-run.sh" start "$scratch" 7 "$evidence" \
  >"$case_dir/start.out" 2>"$case_dir/start.err" || status=$?
(( status == 1 )) || die "start exited $status, want 1"
(( $(<"$case_dir/git.count") > 1 )) || die 'the failed head read was not re-read'
grep -qF 'did not settle within 4 s' "$case_dir/start.err" || die "start ended early: $(<"$case_dir/start.err")"
grep -qF "$SERVER_ERROR" "$case_dir/start.err" || die "the refusal lacks the git error: $(<"$case_dir/start.err")"
[[ ! -e $scratch/review.start ]] || die 'a refused start wrote a record'

# refused_case <name> <head> <stderr text>...: start refuses the head, naming each text, and leaves nothing behind.
refused_case() {
  local head=$2 status=0 text
  new_case "$1" verdict
  shift 2
  printf '%s\n' "$head" >"$GH_HEAD_FILE"
  "$LAUNCHER" start "$scratch" 7 "$evidence" >"$case_dir/start.out" 2>"$case_dir/start.err" || status=$?
  (( status == 1 )) || die "start exited $status, want 1: $(<"$case_dir/start.err")"
  for text; do
    grep -qF -- "$text" "$case_dir/start.err" || die "the refusal lacks '$text': $(<"$case_dir/start.err")"
  done
  [[ -z $(ls -A "$scratch") && -z $(ls -A "$evidence") ]] || die 'a refused start wrote a file'
}

# passed_case <name> <head>: the review of the head starts and ends.
passed_case() {
  new_case "$1" verdict
  printf '%s\n' "$2" >"$GH_HEAD_FILE"
  start_review
  wait_review 0
}

WIDE="// $(repeat 'word ' 19)abc"
[[ ${#WIDE} == 101 ]] || die "the wide line has ${#WIDE} columns"
wide_head=$(commit_head rust/src/a.rs 'fn one() {}' "$WIDE")
refused_case wide-comment "$wide_head" 'rust/src/a.rs:2: 101 columns'
passed_case exact-width "$(commit_head rust/src/a.rs "${WIDE%c}")"
repo_git checkout -q --detach "$BASE"
repo_git mv rust/src/old.rs rust/src/new.rs
printf '  %s\n' "$MOVED" >"$CHARLIEBOT_REPO_ROOT/rust/src/new.rs"
repo_git commit -qam moved
passed_case moved-line "$(repo_git rev-parse HEAD)"
passed_case long-url "$(commit_head rust/src/a.rs "/// See https://example.invalid/$(repeat a 90)")"
passed_case multi-byte "$(commit_head rust/src/a.rs "// $(repeat '界 ' 40)")"

# The evidence of an earlier review stays through a refusal, and the next start of a repaired head takes order 1.
refused_case refused-then-started "$wide_head" 'wrap these added comment lines'
printf '%s\n' "$HEAD_A" >"$GH_HEAD_FILE"
start_review
wait_review 0
record_has "$evidence/review-1.status" 'review=1'
cp -- "$evidence/review.status" "$case_dir/status.before"
scratch=$case_dir/scratch-2
mkdir -p -- "$scratch"
printf '%s\n' "$wide_head" >"$GH_HEAD_FILE"
status=0
"$LAUNCHER" start "$scratch" 7 "$evidence" 2>"$case_dir/later.err" || status=$?
(( status == 1 )) || die "the later start exited $status, want 1"
cmp -s "$case_dir/status.before" "$evidence/review.status" || die 'a refusal changed the earlier review.status'
[[ -s $evidence/review-events.ndjson && -z $(ls -A "$scratch") ]] || die 'a refusal changed the records'

# origin/main moves into a file that HEAD_A adds.
repo_git checkout -q --detach "$BASE"
printf 'fn other() {}\n' >"$CHARLIEBOT_REPO_ROOT/rust/src/a.rs"
repo_git add -A
repo_git commit -qm moved-main
repo_git push -q origin HEAD:main
refused_case needs-rebase "$HEAD_A" 'rebase the head' 'conflict on rust/src/a.rs'
refused_case both-faults "$wide_head" 'rebase the head' 'rust/src/a.rs:2: 101 columns'
mv -- "$TMP/origin.git" "$TMP/origin.gone"
refused_case cannot-decide "$HEAD_B" 'the freshness check could not decide (exit 2)' 'cannot fetch origin/main'
mv -- "$TMP/origin.gone" "$TMP/origin.git"

printf 'review-run tests: all cases pass\n'
