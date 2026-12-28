#!/usr/bin/env bash
# Runs the round-merge switch (round-merge.sh) and github-post.sh pr-merge against a stub gh on PATH, so no call reaches
# GitHub. A case in a round says whether the switch refuses the merge before any gh call or lets it reach gh. The stub
# answers the draft read, so a merge that passes the switch stops at the draft check with its gh call recorded.
#
# The last cases run merge-outside-round.sh on a round host built under TMP_ROOT: its push check refuses by name when no
# SSH identity is readable, and with one it gives the call the clone's SSH push URL. The stub ssh answers `ssh -G`, and
# the clone's GitHub origin is rewritten to a local bare repository, so the fetch and the live script stay local.
#
# The last cases run merge-outside-round-fresh.sh, which builds the claim list at merge time from a checkout and ships
# it to the round host's merge-outside-round.sh: a claim that the launch list named and that a merged pull request has
# dropped does not refuse the merge, a claim made after the launch does, and a failed build sends nothing. The merge
# runs the kit of the checkout's revision: when the runner's live link names an older revision, the merge runs the
# checkout's kit or refuses by name, and it never runs the older kit or moves the link.
#
#   dev/improve/round-merge.test.sh
set -euo pipefail

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
POST=$SCRIPT_DIR/github-post.sh
MERGE_OUTSIDE=$SCRIPT_DIR/merge-outside-round.sh

TMP_ROOT=$(mktemp -d)
trap 'rm -rf -- "$TMP_ROOT"' EXIT
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
# A CharlieBot run injects its push-guard hook path as GIT_CONFIG_COUNT entries. The fixture pushes below go to
# temporary origins and this profile holds no credentials, so the injected hook must not run for them.
unset GIT_CONFIG_COUNT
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
  */files*) ;;
  *' .draft') printf '%s\n' "${GH_IS_DRAFT:-true}" ;;
  *' .head.sha') printf '%s\n' "$GH_HEAD_SHA" ;;
  *' .number') printf '5\n' ;;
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
  grep -qF 'dev/improve/merge-outside-round-fresh.sh' "$TMP_ROOT/stderr" \
    || fail_case "the refusal does not name dev/improve/merge-outside-round-fresh.sh"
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
  grep -qF -- '--jq .draft' "$GH_LOG" || fail_case "the call made no draft read"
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
# A run from a checkout is refused by name: the kit names its revision by its place in the runner's bin.
got=0
env -u ENABLE_ROUND_MERGE -u IMPROVE_LAUNCH_DIR ENABLE_ROUND_MERGE=0 \
  "$MERGE_OUTSIDE" --claims-dir "$TMP_ROOT/no-such-claims" --evidence-dir "$evidence" 5 \
  >"$TMP_ROOT/stdout" 2>"$TMP_ROOT/stderr" || got=$?
(( got == 2 )) || fail_case "exit $got, want 2"
grep -qF 'the kit runs only from' "$TMP_ROOT/stderr" || fail_case "a run from the checkout is not refused by name"
grep -qF 'round merges are off' "$TMP_ROOT/stderr" && fail_case "the switch refused the outside merge"
# A runner kit whose home has no round profile home refuses at that check.
bare=$TMP_ROOT/bare-home
kit=$bare/improve/runner/bin/0123456789abcdef0123456789abcdef01234567/kit/dev/improve
mkdir -p -- "$kit"
for name in merge-outside-round.sh outside-round.sh side-env.sh kit-skills.sh github-repo.sh github-read.sh git-remote.sh fresh-claims.sh; do
  ln -s -- "$SCRIPT_DIR/$name" "$kit/$name"
done
got=0
env -u ENABLE_ROUND_MERGE -u IMPROVE_LAUNCH_DIR ENABLE_ROUND_MERGE=0 HOME=$bare \
  "$kit/merge-outside-round.sh" --claims-dir "$TMP_ROOT/no-such-claims" --evidence-dir "$evidence" 5 \
  >"$TMP_ROOT/stdout" 2>"$TMP_ROOT/stderr" || got=$?
(( got == 2 )) || fail_case "exit $got, want 2"
grep -qF 'round profile home is missing' "$TMP_ROOT/stderr" \
  || fail_case "the outside merge did not reach its own setup check"

# A link entry refuses a live charliebot that is not the link's target before it runs that charliebot. The link names one
# revision, whose charliebot points at another revision's stub; the stub leaves a marker when it runs.
case_name='the link entry refuses before it runs a live charliebot that is not the link target'
link_home=$TMP_ROOT/link-home
runner=$link_home/improve/runner
link_rev=1111111111111111111111111111111111111111
other_rev=2222222222222222222222222222222222222222
mkdir -p -- "$link_home/improve/home" "$runner/bin/$link_rev/kit/dev/improve" "$runner/bin/$other_rev"
cp -- "$CHARLIEBOT_HOME/skills_leak_patterns.local.txt" "$link_home/improve/home/"
printf '#!/bin/sh\nexit 0\n' >"$runner/bin/charliebot-$link_rev"
printf '#!/bin/sh\n: >"%s"\n' "$TMP_ROOT/link-ran" >"$runner/bin/charliebot-$other_rev"
printf '#!/bin/sh\nexit 0\n' >"$runner/bin/$link_rev/kit/dev/improve/github-post.sh"
chmod 755 -- "$runner/bin/charliebot-$link_rev" "$runner/bin/charliebot-$other_rev" \
  "$runner/bin/$link_rev/kit/dev/improve/github-post.sh"
ln -s -- "charliebot-$link_rev" "$runner/bin/charliebot"
ln -s -- "../charliebot-$other_rev" "$runner/bin/$link_rev/charliebot"
got=0
env -u IMPROVE_LAUNCH_DIR HOME=$link_home "$SCRIPT_DIR/github-post-outside-round.sh" pr-comment 5 \
  >"$TMP_ROOT/stdout" 2>"$TMP_ROOT/stderr" || got=$?
(( got == 2 )) || fail_case "exit $got, want 2"
grep -qF 'does not resolve to the live link' "$TMP_ROOT/stderr" || fail_case "the refusal is not named"
[[ ! -e $TMP_ROOT/link-ran ]] || fail_case "the live charliebot ran before the refusal"

# claim_dir_from <dir> <list> <packs>: write the claim directory that merge-outside-round-fresh.sh sends for a list: the
# list, its local-only packs, the repository fact and the record of the list's sha256.
claim_dir_from() {
  local dir=$1 list=$2 packs=$3 sha
  mkdir -p -- "$dir/local-only"
  cp -- "$list" "$dir/inflight-files.txt"
  if compgen -G "$packs/*.pack" > /dev/null; then
    cp -- "$packs"/*.pack "$dir/local-only/"
  fi
  printf 'github.com/chnlich/charlie-bot\n' >"$dir/repository"
  sha=$(sha256sum -- "$dir/inflight-files.txt" | cut -d' ' -f1)
  printf 'sha256 %s\nbuilt 2026-12-10T10:00:00Z\n' "$sha" >"$dir/inflight-files.record"
}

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
  # The kit runs its own merge script, which sources the repository's files beside it.
  local name
  for name in merge-outside-round.sh outside-round.sh side-env.sh kit-skills.sh github-repo.sh github-read.sh git-remote.sh fresh-claims.sh; do
    ln -s -- "$SCRIPT_DIR/$name" "$runner/bin/$rev/kit/dev/improve/$name"
  done

  : >"$root/evidence/inflight-files.txt"
  : >"$root/evidence/round-events.ndjson"
  printf '%s\n' "$rev" >"$root/evidence/kit-revision"
  printf 'github.com/chnlich/charlie-bot\n' >"$root/evidence/repository"
  claim_dir_from "$root/claims" "$root/evidence/inflight-files.txt" "$root/evidence/local-only"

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
  *'/pulls/5 --jq .number') printf '5\n' ;;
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
# PATH. The script is the kit of the case's revision in the runner, as the fresh entry runs it. The status goes to got,
# the stderr to $TMP_ROOT/stderr, and the gh and live-script records to the case's logs. The environment is set in a
# subshell, so the rewrite of the origin does not reach the test's own git calls.
run_outside_merge() {
  local root=$TMP_ROOT/$1 kit
  kit=$(<"$root/evidence/kit-revision")
  got=0
  rm -f -- "$root/gh.log" "$root/live.log"
  (
    cd -- "$root/clone"
    export HOME=$root/home PATH=$root/home/bin:$PATH
    export GH_LOG=$root/gh.log LIVE_LOG=$root/live.log
    export GIT_CONFIG_COUNT=1
    export GIT_CONFIG_KEY_0="url.$root/origin.git.insteadOf" GIT_CONFIG_VALUE_0=https://github.com/chnlich/charlie-bot
    unset ENABLE_ROUND_MERGE IMPROVE_LAUNCH_DIR
    "$root/home/improve/runner/bin/$kit/kit/dev/improve/merge-outside-round.sh" \
      --claims-dir "$root/claims" --evidence-dir "$root/evidence" 5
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
grep -qxF "kit revision: $(<"$TMP_ROOT/identity/evidence/kit-revision")" "$TMP_ROOT/stdout" \
  || fail_case "the readback does not name the kit revision the merge ran"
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

# The fresh-list cases run merge-outside-round-fresh.sh from a checkout of this host, and the round host's real
# merge-outside-round.sh and github-post.sh, in one world under $TMP_ROOT/<name>. ssh is a stub that runs its remote
# command on this machine with HOME set to the round host's home. gh is a stub that answers the merge's reads.
# origin.git stands in for GitHub: main holds f.txt, and PR 5's head changes f.txt.
DEV_DIR=$(cd -- "$SCRIPT_DIR/.." && pwd)
MERGE_COMMIT=1234567890123456789012345678901234567890
# A kit revision older than the checkout's: the runner's live link names it in the stale-link cases.
OLDER_REVISION=0123456789abcdef0123456789abcdef01234567
world=

# test_commit <repo> <message>: commit every change under a fixed identity.
test_commit() {
  git -C "$1" add -A
  git -C "$1" -c user.name=test -c user.email=test@example.invalid commit -q -m "$2"
}

# fresh_world <name>: build one world under $TMP_ROOT/<name> and set world to it. The round host's home holds the
# profile home, the runner's live revision whose kit's dev/ is this worktree's dev/, the perf round's evidence
# directory, and the direction clone of PR 5. This host's checkout holds the fresh entry and the two kit files it runs.
fresh_world() {
  local root=$TMP_ROOT/$1 home host runner rev ev
  world=$root
  home=$root/home
  host=$root/host/charlie-bot
  runner=$home/improve/runner
  ev=$home/improve/perf/evidence/R1
  mkdir -p -- "$root/bin" "$root/state" "$root/profile/sessions" "$root/host-home" "$host/dev/improve" \
    "$home/bin" "$home/.ssh" "$home/improve/home" "$runner/bin" "$ev/local-only"
  : >"$home/.ssh/id_ed25519"
  printf 'improve-test-pattern-never-present\n' >"$home/improve/home/skills_leak_patterns.local.txt"
  printf '## Evidence\nno screenshot needed.\n' >"$root/body"
  printf 'f.txt\n' >"$root/pr-files"
  : >"$root/merged-branches"

  git init -q --bare -b main "$root/origin.git"
  git init -q -b main "$host"
  printf 'base\n' >"$host/f.txt"
  mkdir -p -- "$host/skills"
  printf 'skill\n' >"$host/skills/readme.md"
  cp -- "$SCRIPT_DIR/merge-outside-round-fresh.sh" "$SCRIPT_DIR/create-outside-round-fresh.sh" \
    "$SCRIPT_DIR/fresh-claims.sh" "$SCRIPT_DIR/inflight-files.sh" "$SCRIPT_DIR/inflight-owners.sh" \
    "$SCRIPT_DIR/github-repo.sh" "$SCRIPT_DIR/github-read.sh" "$SCRIPT_DIR/launch-parallel.sh" "$SCRIPT_DIR/open-tasks.sh" \
    "$SCRIPT_DIR/tree-read.sh" "$SCRIPT_DIR/git-remote.sh" "$host/dev/improve/"
  test_commit "$host" base
  git -C "$host" remote add origin https://github.com/chnlich/charlie-bot
  git -C "$host" push -q "$root/origin.git" main
  git -C "$host" switch -q -c pr5
  printf 'pr\n' >"$host/f.txt"
  test_commit "$host" pr
  git -C "$host" push -q "$root/origin.git" HEAD:refs/pull/5/head
  git -C "$host" switch -q main
  git -C "$host" branch -q -D pr5
  git clone -q -- "$root/origin.git" "$home/improve/perf/charlie-bot"
  git -C "$home/improve/perf/charlie-bot" remote set-url origin https://github.com/chnlich/charlie-bot

  # The runner's checkout is a clone of the launcher's checkout, so the launcher's HEAD is a kit revision that the
  # runner holds, with its skills tree.
  git clone -q -- "$host" "$runner/charlie-bot"
  rev=$(git -C "$runner/charlie-bot" rev-parse HEAD)
  printf '#!/bin/sh\nexit 0\n' >"$runner/bin/charliebot-$rev"
  chmod 755 -- "$runner/bin/charliebot-$rev"
  ln -s -- "charliebot-$rev" "$runner/bin/charliebot"
  mkdir -p -- "$runner/bin/$rev/kit"
  ln -s -- "../charliebot-$rev" "$runner/bin/$rev/charliebot"
  ln -s -- "$DEV_DIR" "$runner/bin/$rev/kit/dev"
  printf '%s\n' "$rev" >"$ev/kit-revision"
  printf 'github.com/chnlich/charlie-bot\n' >"$ev/repository"
  : >"$ev/round-events.ndjson"
  : >"$ev/inflight-files.txt"

  cat >"$root/bin/gh" <<'EOF'
#!/usr/bin/env bash
# The stub refuses GraphQL reads, and answers the REST reads and the merge of PR 5 and the merged pull requests of a
# branch. Any other call fails.
printf '%s\n' "$*" >>"$GH_LOG"
if [[ $1 == pr && ( $2 == view || $2 == list ) ]]; then
  printf 'GraphQL: API rate limit already exceeded\n' >&2
  exit 1
fi
filter=
previous=
head_branch=
for argument in "$@"; do
  [[ $previous != --jq ]] || filter=$argument
  [[ $argument != head=* ]] || head_branch=${argument#head=chnlich:}
  previous=$argument
done
state=OPEN
[[ ! -e $GH_STATE/merged ]] || state=MERGED
case "$*" in
  'pr merge'*) : >"$GH_STATE/merged" ;;
  'pr create'*) printf 'https://github.com/chnlich/charlie-bot/pull/9\n' ;;
  *'--method POST repos/'*'/statuses/'*) printf '%s\n' "$*" >>"$GH_STATE/statuses" ;;
  *'/pulls -X GET -f state=open '*) ;;
  *'/pulls -X GET -f state=closed '*)
    awk -F '\t' -v h="$head_branch" '$1 == h { print $2 "\t" $3 }' "$GH_MERGED"
    ;;
  *'/pulls/5/files'*) cat -- "$GH_PR_FILES" ;;
  *'/pulls/5 --jq '*)
    jq -n --arg state "$state" --arg head "$GH_HEAD" --arg mcommit "$GH_MERGE_COMMIT" --arg ref "$GH_PR_BRANCH" \
      --rawfile body "$GH_BODY" '{number: 5, state: (if $state == "OPEN" then "open" else "closed" end),
      merged_at: (if $state == "MERGED" then "2026-01-01T00:00:00Z" else null end),
      merge_commit_sha: (if $state == "MERGED" then $mcommit else null end), draft: false, title: "topic",
      body: $body, head: {sha: $head, ref: $ref}}' | jq --raw-output "$filter"
    ;;
  *'/issues/5/comments'*)
    jq -n --arg head "$GH_HEAD" '[{body: "Review verdict on \($head)\n\nCode review: no issues found."}]' \
      | jq --raw-output "$filter"
    ;;
  *) exit 1 ;;
esac
EOF
  cat >"$root/bin/ssh" <<'EOF'
#!/usr/bin/env bash
# The stub records each call. It answers `ssh -G <host>` with the identity line of a host whose key is readable, and
# runs the call's last argument, the remote command, here with HOME set to the round host's home.
printf '%s\n' "$*" >>"$SSH_LOG"
if [[ $1 == -G ]]; then
  printf 'identityfile ~/.ssh/id_ed25519\n'
  exit 0
fi
HOME=$SSH_REMOTE_HOME exec bash -c "${@: -1}"
EOF
  chmod 755 -- "$root/bin/gh" "$root/bin/ssh"
}

# fresh_env <world>: the environment of a call in a world: this host's home and profile, the stubs, and the rewrite of
# GitHub's URL to origin.git for every git call of either side.
fresh_env() {
  local root=$1
  export HOME=$root/host-home PATH=$root/bin:$PATH
  export CHARLIEBOT_HOME=$root/profile CHARLIEBOT_LAND_TURN=1 IMPROVE_REMOTE_HOST=round-host.test
  export SSH_REMOTE_HOME=$root/home SSH_LOG=$root/ssh.log GH_LOG=$root/gh.log GH_STATE=$root/state
  export GH_MERGED=$root/merged-branches GH_PR_FILES=$root/pr-files GH_BODY=$root/body GH_PR_BRANCH=charliebot/task-pr5
  export GH_MERGE_COMMIT=$MERGE_COMMIT
  GH_HEAD=$(git -C "$root/origin.git" rev-parse refs/pull/5/head)
  export GH_HEAD
  export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0="url.$root/origin.git.insteadOf"
  export GIT_CONFIG_VALUE_0=https://github.com/chnlich/charlie-bot
  unset IMPROVE_LAUNCH_DIR ENABLE_ROUND_MERGE
}

# launch_list <world>: write the perf round's launch list as a launch on this host builds it, with the local-only packs
# beside the list in the round's evidence directory.
launch_list() {
  local ev=$1/home/improve/perf/evidence/R1
  (
    fresh_env "$1"
    cd -- "$1/host/charlie-bot"
    INFLIGHT_LOCAL_ONLY_DIR="$ev/local-only" ./dev/improve/inflight-files.sh "improve/perf/" >"$ev/inflight-files.txt"
  ) 2>"$TMP_ROOT/stderr" || fail_case "the launch list could not be built: $(<"$TMP_ROOT/stderr")"
}

# claimant <world> <branch> <content> <date>: commit a change to f.txt on a new branch in a worktree of this host's
# checkout. origin lacks the commit, so the in-flight list marks the branch's claim local-only.
claimant() {
  local root=$1 branch=$2 content=$3 when=$4 wt
  wt=$root/worktrees/${branch//\//_}
  mkdir -p -- "$root/worktrees"
  git -C "$root/host/charlie-bot" worktree add -q -b "$branch" "$wt" main
  printf '%s\n' "$content" >"$wt/f.txt"
  GIT_AUTHOR_DATE=$when GIT_COMMITTER_DATE=$when test_commit "$wt" "claim $branch"
}

# run_host_merge <world> <claims dir> [option...]: run the round host's merge-outside-round.sh for PR 5 in its direction
# clone, as the remote side of the fresh entry runs it. The status goes to got, the streams to the test's files.
run_host_merge() {
  local root=$1 claims=$2 ev
  shift 2
  ev=$root/home/improve/perf/evidence/R1
  got=0
  rm -f -- "$root/gh.log"
  (
    fresh_env "$root"
    export HOME=$root/home
    cd -- "$root/home/improve/perf/charlie-bot"
    "$root/home/improve/runner/bin/$(<"$ev/kit-revision")/kit/dev/improve/merge-outside-round.sh" \
      --claims-dir "$claims" --evidence-dir "$ev" "$@" 5
  ) >"$TMP_ROOT/stdout" 2>"$TMP_ROOT/stderr" || got=$?
}

# fresh_call <world> <entry argument...>: run the fresh entry from this host's checkout, as a line runs it.
fresh_call() {
  local root=$1
  shift
  got=0
  rm -f -- "$root/gh.log" "$root/ssh.log"
  (
    fresh_env "$root"
    cd -- "$root/host/charlie-bot"
    ./dev/improve/merge-outside-round-fresh.sh "$@"
  ) >"$TMP_ROOT/stdout" 2>"$TMP_ROOT/stderr" || got=$?
}

# host_revision <world>: the checkout's revision, which the fresh entry runs the kit of.
host_revision() {
  git -C "$1/host/charlie-bot" rev-parse HEAD
}

# stale_link <world>: point the runner's live link at OLDER_REVISION, whose kit fails loudly when a merge runs it: its
# merge script and github-post.sh print a marker and exit 9.
stale_link() {
  local runner=$1/home/improve/runner name
  mkdir -p -- "$runner/bin/$OLDER_REVISION/kit/dev/improve"
  printf '#!/bin/sh\nexit 0\n' >"$runner/bin/charliebot-$OLDER_REVISION"
  chmod 755 -- "$runner/bin/charliebot-$OLDER_REVISION"
  ln -sfn -- "charliebot-$OLDER_REVISION" "$runner/bin/charliebot"
  ln -s -- "../charliebot-$OLDER_REVISION" "$runner/bin/$OLDER_REVISION/charliebot"
  for name in merge-outside-round.sh github-post.sh; do
    printf '#!/bin/sh\necho "OLD KIT RAN: $0" >&2\nexit 9\n' >"$runner/bin/$OLDER_REVISION/kit/dev/improve/$name"
    chmod 755 -- "$runner/bin/$OLDER_REVISION/kit/dev/improve/$name"
  done
}

case_name='a claim of a merged branch that the launch list still names does not refuse the fresh merge'
fresh_world reproduce
ev=$world/home/improve/perf/evidence/R1
claimant "$world" charliebot/task-1796867065-f5c6cc16 claim "$(date -u -d '4 days ago' +%Y-%m-%dT%H:%M:%SZ)"
launch_list "$world"
grep -qF $'\tcharliebot/task-1796867065-f5c6cc16\tlocal-only\t' "$ev/inflight-files.txt" \
  || fail_case "the launch list does not hold the local-only claim"
launch_sha=$(sha256sum -- "$ev/inflight-files.txt" | cut -d' ' -f1)
# PR 6498 of that branch merged three days ago, after its commit of four days ago: the fresh list drops the claim.
printf 'charliebot/task-1796867065-f5c6cc16\t6498\t%s\n' "$(date -u -d '3 days ago' +%Y-%m-%dT%H:%M:%SZ)" \
  >"$world/merged-branches"

# The launch list, as the claim directory, refuses the merge with exit 2: it still names the merged branch's claim.
stale=$world/stale-claims
claim_dir_from "$stale" "$ev/inflight-files.txt" "$ev/local-only"
run_host_merge "$world" "$stale"
(( got == 2 )) || fail_case "the launch list gave exit $got, want 2"
grep -qF 'claimed by charliebot/task-1796867065-f5c6cc16' "$TMP_ROOT/stderr" \
  || fail_case "the refusal does not name the claim"
if [[ -e $world/gh.log ]] && grep -qF 'pr merge' "$world/gh.log"; then
  fail_case "the stale launch list reached the merge"
fi

# The fresh merge: the entry builds the list now, the merged branch's claim is gone, and the merge proceeds.
fresh_call "$world" --evidence-dir "$ev" 5
(( got == 0 )) || fail_case "the fresh merge gave exit $got, want 0"
grep -qF 'pr merge --squash 5' "$world/gh.log" || fail_case "the fresh merge sent no merge"
grep -qF 'round-host.test' "$world/ssh.log" || fail_case "the fresh merge did not reach the round host"
claim_dirs=("$world"/home/improve/outside-round/claims/*)
(( ${#claim_dirs[@]} == 1 )) || fail_case "the round host holds ${#claim_dirs[@]} claim directories, want 1"
claims=${claim_dirs[0]}
recorded=$(sed -n 's/^sha256 //p' "$claims/inflight-files.record")
[[ $recorded == "$(sha256sum -- "$claims/inflight-files.txt" | cut -d' ' -f1)" ]] \
  || fail_case "the record does not name the shipped list"
grep -qF "claim list checked: $claims/inflight-files.txt (sha256 $recorded" "$TMP_ROOT/stdout" \
  || fail_case "the merge's output does not name the list it checked"
if grep -qF 'charliebot/task-1796867065-f5c6cc16' "$claims/inflight-files.txt"; then
  fail_case "the fresh list still holds the merged branch's claim"
fi
[[ $(sha256sum -- "$ev/inflight-files.txt" | cut -d' ' -f1) == "$launch_sha" ]] \
  || fail_case "the launch list in the evidence directory was rewritten"

case_name='a claim made after the launch refuses the fresh merge'
fresh_world late
ev=$world/home/improve/perf/evidence/R1
launch_list "$world"
[[ ! -s $ev/inflight-files.txt ]] || fail_case "the launch list names a claim before the claim was made"
claimant "$world" charliebot/task-late late "$(date -u -d '1 day ago' +%Y-%m-%dT%H:%M:%SZ)"
fresh_call "$world" --evidence-dir "$ev" 5
(( got == 2 )) || fail_case "exit $got, want 2"
grep -qF 'claimed path f.txt, claimed by charliebot/task-late' "$TMP_ROOT/stderr" \
  || fail_case "the refusal does not name the later claim"
if [[ -e $world/gh.log ]] && grep -qF 'pr merge' "$world/gh.log"; then
  fail_case "the refused merge reached gh's merge"
fi

case_name='a fresh list that cannot be built stops the merge and sends nothing'
fresh_world unbuilt
ev=$world/home/improve/perf/evidence/R1
got=0
(
  fresh_env "$world"
  unset CHARLIEBOT_HOME
  cd -- "$world/host/charlie-bot"
  ./dev/improve/merge-outside-round-fresh.sh --evidence-dir "$ev" 5
) >"$TMP_ROOT/stdout" 2>"$TMP_ROOT/stderr" || got=$?
(( got == 1 )) || fail_case "exit $got, want 1"
grep -qF 'CHARLIEBOT_HOME is unset' "$TMP_ROOT/stderr" || fail_case "the builder's error is not named"
grep -qF 'could not be built; nothing was merged' "$TMP_ROOT/stderr" || fail_case "the stop is not named"
[[ ! -e $world/home/improve/outside-round/claims ]] || fail_case "the call sent a claim directory"
if [[ -e $world/gh.log ]] && grep -qF 'pr merge' "$world/gh.log"; then
  fail_case "gh was asked to merge"
fi

case_name='the fresh merge runs the checkout revision kit when the runner link names an older revision'
fresh_world stale-link
ev=$world/home/improve/perf/evidence/R1
stale_link "$world"
rev=$(host_revision "$world")
link_before=$(readlink -- "$world/home/improve/runner/bin/charliebot")
fresh_call "$world" --evidence-dir "$ev" 5
(( got == 0 )) || fail_case "the fresh merge gave exit $got, want 0"
grep -qF 'OLD KIT RAN' "$TMP_ROOT/stderr" && fail_case "the older kit ran"
grep -qF 'pr merge --squash 5' "$world/gh.log" || fail_case "the fresh merge sent no merge"
grep -qxF "kit revision: $rev" "$TMP_ROOT/stdout" || fail_case "the readback does not name the kit revision it ran"
[[ $(readlink -- "$world/home/improve/runner/bin/charliebot") == "$link_before" ]] \
  || fail_case "the merge moved the runner's live link"

case_name='the fresh merge refuses by name when the round host has no kit for the checkout revision'
fresh_world missing-kit
ev=$world/home/improve/perf/evidence/R1
stale_link "$world"
rev=$(host_revision "$world")
rm -- "$world/home/improve/runner/bin/$rev/kit/dev"
link_before=$(readlink -- "$world/home/improve/runner/bin/charliebot")
fresh_call "$world" --evidence-dir "$ev" 5
(( got == 2 )) || fail_case "exit $got, want 2"
grep -qF "revision $rev" "$TMP_ROOT/stderr" || fail_case "the refusal does not name the revision"
grep -qF 'OLD KIT RAN' "$TMP_ROOT/stderr" && fail_case "the older kit ran"
[[ ! -e $world/gh.log ]] || fail_case "gh was called before the refusal"
[[ $(readlink -- "$world/home/improve/runner/bin/charliebot") == "$link_before" ]] \
  || fail_case "the refusal moved the runner's live link"

case_name='the round host refuses a claim directory whose record names another list, and a merge without one'
fresh_world mismatch
ev=$world/home/improve/perf/evidence/R1
claim_dir_from "$world/mismatched" "$ev/inflight-files.txt" "$ev/local-only"
printf 'f.txt\tcharliebot/other\n' >>"$world/mismatched/inflight-files.txt"
run_host_merge "$world" "$world/mismatched"
(( got == 2 )) || fail_case "exit $got, want 2"
grep -qF 'does not name the sha256 and build time' "$TMP_ROOT/stderr" || fail_case "the mismatch is not named"
[[ ! -e $world/gh.log ]] || fail_case "gh was called for a mismatched list"
got=0
(
  fresh_env "$world"
  export HOME=$world/home
  cd -- "$world/home/improve/perf/charlie-bot"
  "$world/home/improve/runner/bin/$(<"$ev/kit-revision")/kit/dev/improve/merge-outside-round.sh" \
    --evidence-dir "$ev" 5
) >"$TMP_ROOT/stdout" 2>"$TMP_ROOT/stderr" || got=$?
(( got == 2 )) || fail_case "a merge without --claims-dir gave exit $got, want 2"
grep -qF 'usage: merge-outside-round.sh --claims-dir' "$TMP_ROOT/stderr" \
  || fail_case "the usage does not name --claims-dir"
[[ ! -e $world/gh.log ]] || fail_case "gh was called without a claim directory"

case_name='pr-merge names its flags in one line when it refuses an unknown flag'
got=0
(
  unset ENABLE_ROUND_MERGE
  export IMPROVE_LAUNCH_DIR=$round IMPROVE_SKILLS_DIR=$TMP_ROOT/skills
  cd -- "$ROUND_CLONE"
  exec "$POST" pr-merge --bogus 5
) >"$TMP_ROOT/stdout" 2>"$TMP_ROOT/stderr" || got=$?
(( got == 2 )) || fail_case "exit $got, want 2"
grep -qxF 'Refused --bogus: pr-merge takes --evidence-dir, --claims-dir, --review-record, --repo and one PR selector.' \
  "$TMP_ROOT/stderr" || fail_case "the refusal of an unknown flag is not named"

# The pr-create cases run create-outside-round-fresh.sh from this host's checkout, and the round host's
# github-post-outside-round.sh under the revision's kit, in the fresh world. The direction clone holds the topic branch,
# which changes f.txt from origin/main, as a round pushes it.

# push_claimant <world> <branch> <content>: push a branch to origin that changes f.txt from main. No worktree of this
# host holds it afterwards, so the fresh list names no claim for it, while origin still holds its commit for a claim
# check.
push_claimant() {
  local root=$1 branch=$2 content=$3 wt
  wt=$root/worktrees/pushed-${branch//\//_}
  mkdir -p -- "$root/worktrees"
  git -C "$root/host/charlie-bot" worktree add -q -b "$branch" "$wt" main
  printf '%s\n' "$content" >"$wt/f.txt"
  test_commit "$wt" "claim $branch"
  git -C "$wt" push -q "$root/origin.git" "HEAD:refs/heads/$branch"
  git -C "$root/host/charlie-bot" worktree remove --force -- "$wt"
  git -C "$root/host/charlie-bot" branch -q -D "$branch"
}

# topic_branch <world>: the direction clone's topic branch, which changes f.txt from origin/main.
topic_branch() {
  local clone=$1/home/improve/perf/charlie-bot
  git -C "$clone" switch -q -c improve/perf/topic origin/main
  printf 'topic\n' >"$clone/f.txt"
  test_commit "$clone" topic
}

# fresh_create <world> <entry argument...>: run the fresh pr-create entry from this host's checkout, as a line runs it.
fresh_create() {
  local root=$1
  shift
  got=0
  rm -f -- "$root/gh.log" "$root/ssh.log"
  (
    fresh_env "$root"
    cd -- "$root/host/charlie-bot"
    ./dev/improve/create-outside-round-fresh.sh "$@"
  ) >"$TMP_ROOT/stdout" 2>"$TMP_ROOT/stderr" || got=$?
}

# run_round_call <world> <claims dir> <verb> <argument...>: run the round host's github-post-outside-round.sh for a verb
# in the direction clone, under the kit of the evidence's revision, with the evidence directory. An empty claims dir
# runs with no --claims-dir. The status goes to got, the streams to the test's files, and gh's record to the gh.log.
run_round_call() {
  local root=$1 claims=$2 verb=$3 ev rev
  local -a claim_args=()
  shift 3
  ev=$root/home/improve/perf/evidence/R1
  rev=$(<"$ev/kit-revision")
  [[ -z $claims ]] || claim_args=(--claims-dir "$claims")
  got=0
  rm -f -- "$root/gh.log"
  (
    fresh_env "$root"
    export HOME=$root/home
    cd -- "$root/home/improve/perf/charlie-bot"
    "$root/home/improve/runner/bin/$rev/kit/dev/improve/github-post-outside-round.sh" "$verb" \
      --evidence-dir "$ev" "${claim_args[@]}" "$@"
  ) >"$TMP_ROOT/stdout" 2>"$TMP_ROOT/stderr" || got=$?
}

# expect_no_pr_create <message>: gh was not asked to create a pull request. A build's read of open pull requests
# may reach gh before a refusal, so only a create call counts.
expect_no_pr_create() {
  if [[ -e $world/gh.log ]] && grep -qF 'pr create' "$world/gh.log"; then
    fail_case "$1"
  fi
}

case_name='a pr-create outside a round checks its claims against the fresh list, not the launch snapshot'
fresh_world create-fresh
ev=$world/home/improve/perf/evidence/R1
push_claimant "$world" charliebot/task-closed closed
topic_branch "$world"
# The round's launch snapshot names the claimant's claim on f.txt, and the claim check refuses on it: origin's commit
# of the claimant conflicts with the topic's change, while origin/main merges clean with it.
printf 'f.txt\tcharliebot/task-closed\n' >"$ev/inflight-files.txt"
claim_dir_from "$world/snapshot-claims" "$ev/inflight-files.txt" "$ev/local-only"
run_round_call "$world" "$world/snapshot-claims" pr-create --title "clean topic" --body-file "$world/body" --base main \
  --head improve/perf/topic
(( got == 2 )) || fail_case "the snapshot claim gave exit $got, want 2"
grep -qF 'claimed path f.txt, claimed by charliebot/task-closed' "$TMP_ROOT/stderr" \
  || fail_case "the refusal does not name the snapshot's claim"
expect_no_pr_create "the refused pull request reached gh"
# The fresh entry builds the list now. No worktree names the claimant, so the list has no claim and the pull request
# passes.
fresh_create "$world" --evidence-dir "$ev" pr-create --title "clean topic" --body-file "$world/body" --base main \
  --head improve/perf/topic
(( got == 0 )) || fail_case "the fresh pull request gave exit $got, want 0"
grep -qF 'pr create' "$world/gh.log" || fail_case "the fresh pull request sent no pr create call"
grep -qF 'round-host.test' "$world/ssh.log" || fail_case "the fresh pull request did not reach the round host"
claim_dirs=("$world"/home/improve/outside-round/claims/*)
(( ${#claim_dirs[@]} == 1 )) || fail_case "the round host holds ${#claim_dirs[@]} claim directories, want 1"
claims=${claim_dirs[0]}
if grep -qF 'charliebot/task-closed' "$claims/inflight-files.txt"; then
  fail_case "the fresh list still holds the closed claim"
fi
[[ -r $claims/body.md ]] || fail_case "the claim directory lacks the shipped body"
grep -qF "claim list checked" "$TMP_ROOT/stdout" && fail_case "pr-create printed a merge's readback"
snapshot_sha=$(sha256sum -- "$world/snapshot-claims/inflight-files.txt" | cut -d' ' -f1)
[[ $(sha256sum -- "$ev/inflight-files.txt" | cut -d' ' -f1) == "$snapshot_sha" ]] \
  || fail_case "the launch snapshot in the evidence directory was rewritten"

case_name='a pr-create outside a round refuses a live claim that the fresh list builds'
fresh_world create-live
ev=$world/home/improve/perf/evidence/R1
claimant "$world" charliebot/task-late late "$(date -u -d '1 day ago' +%Y-%m-%dT%H:%M:%SZ)"
topic_branch "$world"
fresh_create "$world" --evidence-dir "$ev" pr-create --title "clean topic" --body-file "$world/body" --base main \
  --head improve/perf/topic
(( got == 2 )) || fail_case "exit $got, want 2"
grep -qF 'claimed path f.txt, claimed by charliebot/task-late' "$TMP_ROOT/stderr" \
  || fail_case "the refusal does not name the live claim"
if [[ -e $world/gh.log ]] && grep -qF 'pr create' "$world/gh.log"; then
  fail_case "the refused pull request reached gh"
fi

case_name='a pr-create whose fresh list cannot be built stops and sends nothing'
fresh_world create-unbuilt
ev=$world/home/improve/perf/evidence/R1
topic_branch "$world"
got=0
(
  fresh_env "$world"
  unset CHARLIEBOT_HOME
  cd -- "$world/host/charlie-bot"
  ./dev/improve/create-outside-round-fresh.sh --evidence-dir "$ev" pr-create --title "clean topic" \
    --body-file "$world/body" --base main --head improve/perf/topic
) >"$TMP_ROOT/stdout" 2>"$TMP_ROOT/stderr" || got=$?
(( got == 1 )) || fail_case "exit $got, want 1"
grep -qF 'CHARLIEBOT_HOME is unset' "$TMP_ROOT/stderr" || fail_case "the builder's error is not named"
grep -qF 'could not be built; nothing was sent' "$TMP_ROOT/stderr" || fail_case "the stop is not named"
[[ ! -e $world/home/improve/outside-round/claims ]] || fail_case "the call sent a claim directory"
expect_no_pr_create "the unbuilt list reached gh"

case_name='the round host refuses a pr-create without a claim directory or with a record for another list'
fresh_world create-round-refusals
ev=$world/home/improve/perf/evidence/R1
topic_branch "$world"
run_round_call "$world" "" pr-create --title "clean topic" --body-file "$world/body" --base main \
  --head improve/perf/topic
(( got == 2 )) || fail_case "a pr-create without --claims-dir gave exit $got, want 2"
grep -qF 'needs --claims-dir' "$TMP_ROOT/stderr" || fail_case "the refusal does not name --claims-dir"
expect_no_pr_create "a pull request without a claim directory reached gh"
claim_dir_from "$world/mismatched" "$ev/inflight-files.txt" "$ev/local-only"
printf 'f.txt\tcharliebot/other\n' >>"$world/mismatched/inflight-files.txt"
run_round_call "$world" "$world/mismatched" pr-create --title "clean topic" --body-file "$world/body" --base main \
  --head improve/perf/topic
(( got == 2 )) || fail_case "a mismatched claim directory gave exit $got, want 2"
grep -qF 'does not name the sha256 and build time' "$TMP_ROOT/stderr" || fail_case "the mismatch is not named"
expect_no_pr_create "a mismatched claim directory reached gh"
run_round_call "$world" "$world/mismatched" pr-comment --body-file "$world/body" 5
(( got == 2 )) || fail_case "pr-comment with --claims-dir gave exit $got, want 2"

printf 'round-merge tests passed\n'
