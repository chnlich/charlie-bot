#!/usr/bin/env bash
# The round facts that the runner keeps in the round's evidence directory (remote-runner.sh keep_round_facts and
# release_launch_dir), run on a fixture launch directory. The functions are taken from the runner by name, so the test
# runs the runner's own code. A launch that started and whose directory the cleanup removes leaves every fact in the
# evidence directory. A fact whose copy fails keeps the launch directory and names the file, and a merge after the round
# refuses for the same file (github-post.sh pr-merge outside a round).
#
#   dev/improve/round-facts.test.sh
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
RUNNER=$SCRIPT_DIR/remote-runner.sh
POST=$SCRIPT_DIR/github-post.sh

TMP_ROOT=$(mktemp -d /tmp/round-facts.XXXXXX)
trap 'rm -rf -- "$TMP_ROOT"' EXIT

fail() {
  printf 'round-facts test: %s\n' "$*" >&2
  exit 1
}

# extract <name>: print the runner's function <name>, from its header line to the closing brace at column 0.
extract() {
  awk -v name="$1" 'index($0, name "() {") == 1 { on = 1 } on { print } on && $0 == "}" { exit }' "$RUNNER"
}

FUNCTIONS=$TMP_ROOT/functions.sh
: >"$FUNCTIONS"
printf 'source %q\n' "$(dirname -- "$RUNNER")/review-login.sh" >>"$FUNCTIONS"
for name in round_evidence_dir keep_round_fact keep_round_facts release_launch_dir; do
  body=$(extract "$name")
  [[ -n $body ]] || fail "$name is not in $RUNNER"
  printf '%s\n' "$body" >>"$FUNCTIONS"
done
# The runner's globals that these functions read.
# shellcheck disable=SC2034
STDERR_PREFIX='improve runner:'
HOME_DIR=$TMP_ROOT/home
ROUND_ROOT=$HOME_DIR/improve/code_style
IMPROVE_ROUND_START=20261218T0713Z
LAUNCH_DIR=$HOME_DIR/improve/launch/20261218T070929Z-3282626-8376
EVIDENCE=$ROUND_ROOT/evidence/$IMPROVE_ROUND_START
# shellcheck source=/dev/null
source "$FUNCTIONS"

FOUR_FACTS=(inflight-files.txt round-events.ndjson kit-revision repository)
OTHER_FACTS=(round-cleanup.txt review/option.json live-sessions.tsv launch-steps.log)

# make_launch: a fresh fixture launch that started, with the facts the runner keeps. The values are placeholders. The
# steps log holds one stamp from each side: the agent's, which the payload carries, and the host's.
make_launch() {
  rm -rf -- "$LAUNCH_DIR" "$ROUND_ROOT/evidence"
  mkdir -p -- "$LAUNCH_DIR/review"
  : >"$LAUNCH_DIR/started"
  printf 'agent-box-to-send\tstart=%s\tend=%s\tseconds=1.000\tload5=8.80\n' \
    2026-12-18T07:09:29.000Z 2026-12-18T07:09:30.000Z >"$LAUNCH_DIR/launch-steps.log"
  printf 'scope-start\tstart=%s\tend=%s\tseconds=4.000\tload5=8.80\n' \
    2026-12-18T07:12:56.000Z 2026-12-18T07:13:00.000Z >>"$LAUNCH_DIR/launch-steps.log"
  printf 'example-owner/example-repo/src/lib.rs\n' >"$LAUNCH_DIR/inflight-files.txt"
  printf '{"event":"fixture"}\n' >"$LAUNCH_DIR/round-events.ndjson"
  printf '%s\n' 0123456789abcdef0123456789abcdef01234567 >"$LAUNCH_DIR/kit-revision"
  printf 'github.com/example-owner/example-repo\n' >"$LAUNCH_DIR/repository"
  printf 'round cleanup fixture\n' >"$LAUNCH_DIR/round-cleanup.txt"
  printf '{"backend":"fixture"}\n' >"$LAUNCH_DIR/review/option.json"
  printf 'fixture-session\tidle\n' >"$LAUNCH_DIR/live-sessions.tsv"
  printf 'FIXTURE_NAME=fixture-value\n' >"$LAUNCH_DIR/member-credential"
  printf 'FIXTURE_NAME=fixture-value\n' >"$LAUNCH_DIR/review/login"
}

# Case 1: the cleanup removes the launch directory, and every fact is in the evidence directory byte for byte.
make_launch
SOURCE_COPY=$TMP_ROOT/case1-source
cp -r -- "$LAUNCH_DIR" "$SOURCE_COPY"
release_launch_dir
[[ ! -e $LAUNCH_DIR ]] || fail "case 1: the launch directory was not removed"
for fact in "${FOUR_FACTS[@]}" "${OTHER_FACTS[@]}"; do
  cmp -s -- "$SOURCE_COPY/$fact" "$EVIDENCE/$fact" || fail "case 1: $EVIDENCE/$fact differs from its launch copy"
done
[[ -z $(find "$EVIDENCE" -name '*.partial') ]] || fail "case 1: a partial copy was left in $EVIDENCE"

# Case 2: kit-revision cannot be copied. The launch directory stays, the stderr names the file, and no file stands in
# the evidence directory under the fact's name.
make_launch
rm -f -- "$LAUNCH_DIR/kit-revision"
STDERR_2=$TMP_ROOT/case2.err
release_launch_dir 2>"$STDERR_2"
[[ -d $LAUNCH_DIR ]] || fail "case 2: the launch directory was removed although a fact is not kept"
grep -qF -- "$LAUNCH_DIR/kit-revision" "$STDERR_2" || fail "case 2: the stderr does not name $LAUNCH_DIR/kit-revision"
[[ ! -e $LAUNCH_DIR/member-credential && ! -e $LAUNCH_DIR/review/login ]] \
  || fail "case 2: a kept launch directory still holds a login record"
[[ ! -e $EVIDENCE/kit-revision && ! -e $EVIDENCE/kit-revision.partial ]] \
  || fail "case 2: a kit-revision copy stands in the evidence directory"

# The merge after the round reads the evidence directory, so it refuses on the same file before any GitHub call. The
# posting script requires the leak patterns of the profile home, so the test gives itself a profile home with one
# pattern and reads no host's file.
export CHARLIEBOT_HOME=$TMP_ROOT/profile
mkdir -p -- "$CHARLIEBOT_HOME"
printf 'improve-test-pattern-never-present\n' >"$CHARLIEBOT_HOME/skills_leak_patterns.local.txt"
STUB_BIN=$TMP_ROOT/stub-bin
GH_LOG=$TMP_ROOT/gh.log
mkdir -- "$STUB_BIN"
cat >"$STUB_BIN/gh" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$GH_LOG"
exit 1
EOF
chmod +x -- "$STUB_BIN/gh"
MERGE_ERR=$TMP_ROOT/merge.err
set +e
env -u IMPROVE_LAUNCH_DIR -u IMPROVE_SKILLS_DIR PATH="$STUB_BIN:$PATH" GH_LOG="$GH_LOG" \
  "$POST" pr-merge 1 --evidence-dir "$EVIDENCE" >"$TMP_ROOT/merge.out" 2>"$MERGE_ERR"
MERGE_STATUS=$?
set -e
[[ $MERGE_STATUS -eq 2 ]] || fail "case 2: pr-merge exited $MERGE_STATUS, not 2"
grep -qF -- "$EVIDENCE/kit-revision" "$MERGE_ERR" || fail "case 2: the merge refusal does not name $EVIDENCE/kit-revision"
[[ ! -e $GH_LOG ]] || fail "case 2: pr-merge called gh after the refusal"

# Case 3: the launch sent a live sessions record, and keep_round_facts keeps it before launch-steps.log, which goes
# last. The evidence copy settles a round once launch-steps.log is in the evidence directory, so every other fact must
# be in place before that file appears. The real copy runs; each fact is logged once its copy succeeds, so the log holds
# the order in which the facts reached the evidence directory.
make_launch
eval "real_$(declare -f keep_round_fact)"
KEPT_ORDER=$TMP_ROOT/case3.order
: >"$KEPT_ORDER"
keep_round_fact() {
  real_keep_round_fact "$1" || return 1
  printf '%s\n' "$1" >>"$KEPT_ORDER"
}
keep_round_facts || fail "case 3: keep_round_facts failed"
EXPECTED_ORDER=$TMP_ROOT/case3.expected
printf '%s\n' inflight-files.txt round-events.ndjson kit-revision repository round-cleanup.txt review/option.json \
  live-sessions.tsv launch-steps.log >"$EXPECTED_ORDER"
cmp -s -- "$EXPECTED_ORDER" "$KEPT_ORDER" \
  || fail "case 3: the facts were kept in another order: $(tr '\n' ' ' <"$KEPT_ORDER")"

printf 'round-facts test: all cases pass\n'
