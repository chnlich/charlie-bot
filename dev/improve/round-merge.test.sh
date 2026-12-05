#!/usr/bin/env bash
# Runs the round-merge switch (round-merge.sh) and github-post.sh pr-merge against a stub gh on PATH, so no call reaches
# GitHub. A case in a round says whether the switch refuses the merge before any gh call or lets it reach gh. The stub
# answers the draft read, so a merge that passes the switch stops at the draft check with its gh call recorded.
#
# The last cases run merge-outside-round.sh on a round host built under TMP_ROOT: its push check refuses by name when no
# SSH identity is readable, and with one it gives the call the clone's SSH push URL. The stub ssh answers `ssh -G`, and
# the clone's GitHub origin is rewritten to a local bare repository, so the fetch and the live script stay local.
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

# The stub gh records each call. Its draft read answers GH_IS_DRAFT, its head read answers GH_HEAD_SHA, and its files
# read answers no path; any other call fails the case.
cat >"$HOME/bin/gh" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$GH_LOG"
case "$*" in
  *isDraft*) printf '%s\n' "${GH_IS_DRAFT:-true}" ;;
  *headRefOid*) printf '%s\n' "$GH_HEAD_SHA" ;;
  *'--json number --jq'*) printf '5\n' ;;
  */files*) ;;
  *) exit 1 ;;
esac
EOF
chmod 755 -- "$HOME/bin/gh"
# The main-movement gate fetches origin/main from the clone's origin, so the in-round cases run in a clone whose origin
# is a local repository. Its head is main's tip, so no commit of main lacks from it.
ROUND_CLONE=$TMP_ROOT/round-clone
git init -q --bare -b main "$TMP_ROOT/round-origin.git"
git init -q -b main "$ROUND_CLONE"
git -C "$ROUND_CLONE" -c user.name=test -c user.email=test@example.invalid commit -q --allow-empty -m base
git -C "$ROUND_CLONE" remote add origin "$TMP_ROOT/round-origin.git"
git -C "$ROUND_CLONE" push -q origin main
GH_HEAD_SHA=$(git -C "$ROUND_CLONE" rev-parse --verify HEAD^{commit})
export GH_HEAD_SHA
# A round's merge runs as a holder job; the job starts in place here, since this case host's user has no round cgroup
# (merge-turn.test.sh covers the holder).
printf '#!/usr/bin/env bash\nexec "$@"\n' >"$TMP_ROOT/launcher"
chmod 755 -- "$TMP_ROOT/launcher"
export MERGE_TURN_JOB_LAUNCHER=$TMP_ROOT/launcher
export TMPDIR=$TMP_ROOT/tmp
mkdir -p -- "$TMPDIR"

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
    cd -- "$ROUND_CLONE"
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

# outside_round_host <name>: build one round host under $TMP_ROOT/<name> for a merge of PR 5 outside a round. Its home
# holds the round profile home, the live revision's tools and kit (a stub github-post.sh that records its arguments and
# its GIT_CONFIG environment), the runner's checkout with the kit revision's skills, stub gh and ssh, and the evidence
# directory. The clone's origin is GitHub's URL; run_outside_merge rewrites that URL to a local bare repository.
outside_round_host() {
  local root=$TMP_ROOT/$1 home runner rev
  home=$root/home
  runner=$home/improve/runner
  mkdir -p -- "$home/bin" "$home/improve/home" "$runner/bin" "$root/evidence"
  printf 'improve-test-pattern-never-present\n' >"$home/improve/home/skills_leak_patterns.local.txt"

  git init -q "$runner/charlie-bot"
  mkdir -p -- "$runner/charlie-bot/skills"
  printf 'skill\n' >"$runner/charlie-bot/skills/readme.md"
  git -C "$runner/charlie-bot" add skills
  git -C "$runner/charlie-bot" -c user.name=test -c user.email=test@example.invalid commit -q -m kit
  rev=$(git -C "$runner/charlie-bot" rev-parse HEAD)

  # The runner lays out the live revision's charliebot as bin/charliebot -> charliebot-<rev>, and bin/<rev>/charliebot
  # -> ../charliebot-<rev>.
  printf '#!/bin/sh\nexit 0\n' >"$runner/bin/charliebot-$rev"
  chmod 755 -- "$runner/bin/charliebot-$rev"
  ln -s -- "charliebot-$rev" "$runner/bin/charliebot"
  mkdir -p -- "$runner/bin/$rev/kit/dev/improve"
  ln -s -- "../charliebot-$rev" "$runner/bin/$rev/charliebot"
  cat >"$runner/bin/$rev/kit/dev/improve/github-post.sh" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >"$LIVE_LOG"
env | sed -n '/^GIT_CONFIG_/p' >>"$LIVE_LOG"
EOF
  chmod 755 -- "$runner/bin/$rev/kit/dev/improve/github-post.sh"

  : >"$root/evidence/inflight-files.txt"
  : >"$root/evidence/round-events.ndjson"
  printf '%s\n' "$rev" >"$root/evidence/kit-revision"
  printf 'github.com/chnlich/charlie-bot\n' >"$root/evidence/repository"

  # The bare repository holds PR 5's head at refs/pull/5/head, which the clone's fetch reads.
  git init -q --bare "$root/origin.git"
  git init -q "$root/clone"
  git -C "$root/clone" -c user.name=test -c user.email=test@example.invalid commit -q --allow-empty -m pr
  git -C "$root/clone" push -q "$root/origin.git" HEAD:refs/pull/5/head
  git -C "$root/clone" remote add origin https://github.com/chnlich/charlie-bot

  cat >"$home/bin/gh" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$GH_LOG"
case "$*" in
  *"pr view 5 "*"--json number"*) printf '5\n' ;;
  *) exit 1 ;;
esac
EOF
  cat >"$home/bin/ssh" <<'EOF'
#!/usr/bin/env bash
# The stub answers `ssh -G <host>` with the default identity line; a host without that key file has no readable
# identity.
[[ $1 == -G ]] || exit 1
printf 'identityfile ~/.ssh/id_ed25519\n'
EOF
  chmod 755 -- "$home/bin/gh" "$home/bin/ssh"
}

# run_outside_merge <name>: run merge-outside-round.sh for PR 5 from the case's clone, with the case's home first on
# PATH. The status goes to got, the stderr to $TMP_ROOT/stderr, and the gh and live-script records to the case's logs.
# The environment is set in a subshell, so the rewrite of the origin does not reach the test's own git calls.
run_outside_merge() {
  local root=$TMP_ROOT/$1
  got=0
  rm -f -- "$root/gh.log" "$root/live.log"
  (
    cd -- "$root/clone"
    export HOME=$root/home PATH=$root/home/bin:$PATH
    export GH_LOG=$root/gh.log LIVE_LOG=$root/live.log
    export GIT_CONFIG_COUNT=1
    export GIT_CONFIG_KEY_0="url.$root/origin.git.insteadOf" GIT_CONFIG_VALUE_0=https://github.com/chnlich/charlie-bot
    unset ENABLE_ROUND_MERGE IMPROVE_LAUNCH_DIR
    "$MERGE_OUTSIDE" --evidence-dir "$root/evidence" 5
  ) >"$TMP_ROOT/stdout" 2>"$TMP_ROOT/stderr" || got=$?
}

case_name='the outside merge refuses by name when no SSH identity is readable'
outside_round_host no-identity
run_outside_merge no-identity
(( got == 2 )) || fail_case "exit $got, want 2"
grep -qF 'no SSH identity for github.com is readable' "$TMP_ROOT/stderr" \
  || fail_case "the refusal does not name the SSH identity"
[[ ! -e $TMP_ROOT/no-identity/gh.log ]] || fail_case "gh was called before the push check"
[[ ! -e $TMP_ROOT/no-identity/live.log ]] || fail_case "the live script ran after the refusal"

case_name='the outside merge gives the queue push the SSH push URL when an identity is readable'
outside_round_host identity
mkdir -p -- "$TMP_ROOT/identity/home/.ssh"
printf 'test key\n' >"$TMP_ROOT/identity/home/.ssh/id_ed25519"
run_outside_merge identity
(( got == 0 )) || fail_case "exit $got, want 0"
live=$TMP_ROOT/identity/live.log
grep -qx 'GIT_CONFIG_COUNT=2' "$live" || fail_case "the call's git environment does not count its push URL entry"
grep -qx 'GIT_CONFIG_KEY_1=remote.origin.pushurl' "$live" || fail_case "the live script lacks the push URL key"
grep -qx 'GIT_CONFIG_VALUE_1=git@github.com:chnlich/charlie-bot.git' "$live" \
  || fail_case "the push URL is not the clone's SSH URL"
# The URL lives only in the call's environment: the clone's config and the home's git config stay as they were.
if git -C "$TMP_ROOT/identity/clone" config --get remote.origin.pushurl > /dev/null; then
  fail_case "the clone's config gained a push URL"
fi
[[ ! -e $TMP_ROOT/identity/home/.gitconfig ]] || fail_case "a global git config was written"

case_name='the outside merge refuses by name when the clone origin names no GitHub repository'
outside_round_host local-origin
git -C "$TMP_ROOT/local-origin/clone" remote set-url origin "$TMP_ROOT/local-origin/origin.git"
run_outside_merge local-origin
(( got == 2 )) || fail_case "exit $got, want 2"
grep -qF 'names no GitHub repository' "$TMP_ROOT/stderr" || fail_case "the refusal does not name the origin"
[[ ! -e $TMP_ROOT/local-origin/gh.log ]] || fail_case "gh was called before the origin check"

printf 'round-merge tests passed\n'
