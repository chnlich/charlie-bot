#!/usr/bin/env bash
# Runs the round-merge switch (round-merge.sh) and github-post.sh pr-merge against a stub gh on PATH, so no call reaches
# GitHub. A case in a round says whether the switch refuses the merge before any gh call or lets it reach gh. The stub
# answers the draft read, so a merge that passes the switch stops at the draft check with its gh call recorded.
#
#   dev/improve/round-merge.test.sh
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
POST=$SCRIPT_DIR/github-post.sh
MERGE_OUTSIDE=$SCRIPT_DIR/merge-outside-round.sh

TMP_ROOT=$(mktemp -d)
trap 'rm -rf -- "$TMP_ROOT"' EXIT
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
export HOME=$TMP_ROOT/home
export CHARLIEBOT_HOME=$TMP_ROOT/profile
export GH_LOG=$TMP_ROOT/gh.log
mkdir -p -- "$HOME/bin" "$CHARLIEBOT_HOME"
export PATH=$HOME/bin:$PATH
# The posting script requires one leak pattern before any text leaves.
printf 'improve-test-pattern-never-present\n' >"$CHARLIEBOT_HOME/skills_leak_patterns.local.txt"

# The stub gh records each call. Its draft read answers GH_IS_DRAFT; any other call fails the case.
cat >"$HOME/bin/gh" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$GH_LOG"
case "$*" in
  *isDraft*) printf '%s\n' "${GH_IS_DRAFT:-true}" ;;
  *) exit 1 ;;
esac
EOF
chmod 755 -- "$HOME/bin/gh"

# The module is sourced for its functions only; it runs nothing when sourced.
source "$SCRIPT_DIR/round-merge.sh"

case_name=
# The round's launch directory, which holds the repository fact that a round's merge reads.
round=$TMP_ROOT/round/launch
mkdir -p -- "$round"
printf 'github.com/owner/repo\n' >"$round/repository"
got=0
fail_case() {
  printf 'FAIL %s: %s\n' "$case_name" "$*" >&2
  cat -- "$TMP_ROOT/stderr" >&2 2>/dev/null || true
  exit 1
}

# run_pr_merge <ENABLE_ROUND_MERGE value, or unset>: run pr-merge for PR 5 inside the round. The status goes to got,
# the stderr to $TMP_ROOT/stderr and the gh calls to GH_LOG. The call's environment is built in a subshell, so the
# caller's own switch and round variables do not leak in.
run_pr_merge() {
  local status=0
  rm -f -- "$GH_LOG"
  (
    unset ENABLE_ROUND_MERGE IMPROVE_LAUNCH_DIR
    if [[ $1 != unset ]]; then
      export ENABLE_ROUND_MERGE=$1
    fi
    export IMPROVE_LAUNCH_DIR=$round IMPROVE_SKILLS_DIR=$TMP_ROOT/skills GH_IS_DRAFT=true
    exec "$POST" pr-merge 5
  ) >"$TMP_ROOT/stdout" 2>"$TMP_ROOT/stderr" || status=$?
  got=$status
}

# expect_refused_before_gh <value>: the switch refuses the merge inside the round, names merge-outside-round.sh as the
# merge path, and makes no gh call.
expect_refused_before_gh() {
  run_pr_merge "$1"
  (( got == 2 )) || fail_case "exit $got, want 2"
  grep -qF 'dev/improve/merge-outside-round.sh' "$TMP_ROOT/stderr" \
    || fail_case "the refusal does not name dev/improve/merge-outside-round.sh"
  if [[ -e $GH_LOG ]]; then
    fail_case "gh was called: $(<"$GH_LOG")"
  fi
}

# expect_reaches_gh <value>: the switch lets the merge through, so the call reaches its draft read and stops at the
# draft check, which is the first refusal after the switch.
expect_reaches_gh() {
  run_pr_merge "$1"
  (( got == 2 )) || fail_case "exit $got, want 2"
  grep -qF 'is a draft' "$TMP_ROOT/stderr" || fail_case "the call did not stop at the draft check"
  grep -qF 'isDraft' "$GH_LOG" || fail_case "the call made no draft read"
}

case_name='switch off refuses in a round'
for value in 0 false; do
  expect_refused_before_gh "$value"
done

case_name='an unparseable switch value refuses in a round'
run_pr_merge maybe
(( got == 2 )) || fail_case "exit $got, want 2"
grep -qF 'is not 0, 1, false or true' "$TMP_ROOT/stderr" || fail_case "the bad value is not named"
[[ ! -e $GH_LOG ]] || fail_case "gh was called"

case_name='switch on or unset reaches gh in a round'
for value in 1 true unset; do
  expect_reaches_gh "$value"
done

case_name='the kit direction list maps a direction to its switch'
list=$TMP_ROOT/round-merge-off.txt
: >"$list"
[[ $(round_merge_switch test_perf "$list") == 1 ]] || fail_case "an empty list does not keep the switch on"
printf 'other_direction\n' >"$list"
[[ $(round_merge_switch test_perf "$list") == 1 ]] \
  || fail_case "a list that names another direction turns the switch off"
printf 'test_perf\n' >"$list"
[[ $(round_merge_switch test_perf "$list") == 0 ]] || fail_case "a listed direction does not turn the switch off"
if round_merge_switch test_perf "$TMP_ROOT/no-such-round-merge-list" >/dev/null; then
  fail_case "a missing list maps to a switch"
fi

case_name='the runner exports the launch switch'
launch_dir=$TMP_ROOT/launch
mkdir -p -- "$launch_dir"
printf '0\n' >"$launch_dir/enable-round-merge"
unset ENABLE_ROUND_MERGE
round_merge_export "$launch_dir" || fail_case "a 0 file is refused"
[[ $ENABLE_ROUND_MERGE == 0 ]] || fail_case "the export is $ENABLE_ROUND_MERGE, want 0"
printf '2\n' >"$launch_dir/enable-round-merge"
if round_merge_export "$launch_dir"; then
  fail_case "a file that holds 2 is exported"
fi
rm -f -- "$launch_dir/enable-round-merge"
if round_merge_export "$launch_dir"; then
  fail_case "a missing file is exported"
fi

case_name='outside a round the switch does nothing'
evidence=$TMP_ROOT/evidence
mkdir -p -- "$evidence"
rm -f -- "$GH_LOG"
got=0
env -u ENABLE_ROUND_MERGE -u IMPROVE_LAUNCH_DIR ENABLE_ROUND_MERGE=0 "$POST" pr-merge --evidence-dir "$evidence" 5 \
  >"$TMP_ROOT/stdout" 2>"$TMP_ROOT/stderr" || got=$?
(( got == 2 )) || fail_case "exit $got, want 2"
grep -qF 'outside a round' "$TMP_ROOT/stderr" || fail_case "the call did not reach its own outside-round check"
grep -qF 'round merges are off' "$TMP_ROOT/stderr" && fail_case "the switch refused outside a round"
[[ ! -e $GH_LOG ]] || fail_case "gh was called before the evidence check"

case_name='merge-outside-round.sh keeps its own refusals with the switch off'
got=0
env -u ENABLE_ROUND_MERGE -u IMPROVE_LAUNCH_DIR ENABLE_ROUND_MERGE=0 "$MERGE_OUTSIDE" --evidence-dir "$evidence" 5 \
  >"$TMP_ROOT/stdout" 2>"$TMP_ROOT/stderr" || got=$?
(( got == 2 )) || fail_case "exit $got, want 2"
grep -qF 'round profile home is missing' "$TMP_ROOT/stderr" \
  || fail_case "the outside merge did not reach its own setup check"
grep -qF 'round merges are off' "$TMP_ROOT/stderr" && fail_case "the switch refused the outside merge"

printf 'round-merge tests passed\n'
