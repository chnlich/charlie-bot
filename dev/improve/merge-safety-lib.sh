#!/usr/bin/env bash
# The fixture of the merge-safety tests: merge-safety.test.sh (synthetic repositories) and
# merge-safety-replay.test.sh (the commits of PR 6129 and PR 6147, which need a checkout with the full history).
# Sourced: the file defines the functions below and runs nothing when sourced. A test calls merge_safety_init once,
# before its first case.
#
# The stub gh refuses GraphQL reads and answers pr-merge's REST reads from the state files a case writes. It applies
# each call's own --jq filter, so the real filters run. The stub charliebot answers the
# landing queue with the turn when TURN_FILE exists. The holder job starts in place (MERGE_TURN_JOB_LAUNCHER,
# merge-turn.sh).

# merge_safety_init: makes the test's temporary root and environment, writes the stubs, and makes the round's launch
# directory. The exit trap ends each holder the test started and removes the root.
merge_safety_init() {
  SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
  POST=$SCRIPT_DIR/github-post.sh
  # The repository whose commits a replay fetches: the common git directory of this checkout.
  REPO=$(git -C "$SCRIPT_DIR" rev-parse --path-format=absolute --git-common-dir)

  TMP_ROOT=$(mktemp -d)
  trap merge_safety_cleanup EXIT
  # The round's scope TMPDIR: a holder's state sits under it, so the test's own directory keeps it.
  export TMPDIR=$TMP_ROOT/tmp
  mkdir -p -- "$TMPDIR"

  export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
  export HOME=$TMP_ROOT/home
  export CHARLIEBOT_HOME=$TMP_ROOT/profile
  export GH_LOG=$TMP_ROOT/gh.log
  export CALLS_LOG=$TMP_ROOT/charliebot.log
  export TURN_FILE=$TMP_ROOT/turn
  export BOUND_FILE=$TMP_ROOT/bound
  export RELEASED_FILE=$TMP_ROOT/released
  export GH_STATE=$TMP_ROOT/gh-state
  export IMPROVE_SKILLS_DIR=$TMP_ROOT/skills
  export MERGE_SHA=3f1a0c2b9d8e7f6a5b4c3d2e1f0a9b8c7d6e5f4a
  export MERGE_TURN_WATCH_SECS=1
  mkdir -p -- "$HOME/bin" "$CHARLIEBOT_HOME" "$GH_STATE" "$IMPROVE_SKILLS_DIR"
  export PATH=$HOME/bin:$PATH
  # The posting script requires one leak pattern before any text leaves.
  printf 'improve-test-pattern-never-present\n' >"$CHARLIEBOT_HOME/skills_leak_patterns.local.txt"
  # The holder starts in place here: the round cgroup's move is proved by round-job.test.sh on the improve host.
  printf '#!/usr/bin/env bash\nexec "$@"\n' >"$TMP_ROOT/launcher"
  chmod 755 -- "$TMP_ROOT/launcher"
  export MERGE_TURN_JOB_LAUNCHER=$TMP_ROOT/launcher

  # The round's launch directory: the facts a round's pr-merge reads. Its last path part owns the queue entry.
  LAUNCH=$TMP_ROOT/round/20261204T0400Z-merge-safety
  mkdir -p -- "$LAUNCH"
  printf 'github.com/owner/repo\n' >"$LAUNCH/repository"
  : >"$LAUNCH/live-sessions.tsv"
  export IMPROVE_LAUNCH_DIR=$LAUNCH

  ORIGIN=$TMP_ROOT/origin.git
  WORK=$TMP_ROOT/work
  OTHER=$TMP_ROOT/other
  GIT_TEST=(-c user.name=test -c user.email=test@example.invalid)
  HEAD_BRANCH=improve/test/topic
  CLAIMANT=charliebot/task-1795416635-2e6cf3d4

  cat >"$HOME/bin/gh" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$GH_LOG"
if [[ $1 == pr && ( $2 == view || $2 == list ) ]]; then
  printf 'GraphQL: API rate limit already exceeded\n' >&2
  exit 1
fi
head=$(<"$GH_STATE/head")
state=$(<"$GH_STATE/state")
mcommit=
[[ ! -e $GH_STATE/mcommit ]] || mcommit=$(<"$GH_STATE/mcommit")
body='No screenshot is named.'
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
  *'/pulls/5 --jq '*) rest_pull | jq --raw-output "$filter" ;;
  *'/issues/5/comments'*)
    jq -n --arg head "$head" '[{body: "Review verdict on \($head)\n\nCode review: no issues found."}]' \
      | jq --raw-output "$filter"
    ;;
  *'pr merge'*)
    case "$*" in
      *"--match-head-commit $head"*) ;;
      *) printf 'GitHub refused the merge: the head moved\n' >&2; exit 1 ;;
    esac
    printf '%s\n' MERGED >"$GH_STATE/state"
    printf '%s\n' "$MERGE_SHA" >"$GH_STATE/mcommit"
    ;;
  # pr-merge writes the screenshots status on the head before it merges; the case reads the list.
  *'--method POST repos/'*'/statuses/'*) printf '%s\n' "$*" >>"$GH_STATE/statuses" ;;
  *) printf 'stub gh: unexpected call: %s\n' "$*" >&2; exit 1 ;;
esac
EOF
  chmod 755 -- "$HOME/bin/gh"

  cat >"$HOME/bin/charliebot" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$CALLS_LOG"
case "$*" in
  'land queue '*'--help') ;;
  'land queue acquire --pr'*)
    while [[ ! -e $TURN_FILE && ! -e $BOUND_FILE && ! -e $RELEASED_FILE ]]; do
      sleep 0.2
    done
    [[ -e $TURN_FILE ]] || exit 75
    ;;
  'land queue release '*) touch -- "$RELEASED_FILE" ;;
  'screenshots check '*) ;;
  *) printf 'stub charliebot: unexpected call: %s\n' "$*" >&2; exit 1 ;;
esac
EOF
  chmod 755 -- "$HOME/bin/charliebot"

  case_name=
  got=0
}

# merge_safety_cleanup: ends the holders this test started, then removes the temporary root.
merge_safety_cleanup() {
  local pid_file
  for pid_file in "$TMPDIR"/merge-turn/*/*/pid; do
    [[ -f $pid_file ]] && kill -KILL "$(<"$pid_file")" 2>/dev/null || true
  done
  rm -rf -- "$TMP_ROOT"
}

# fail_case <reason>: names the failing case and its output, then exits 1.
fail_case() {
  printf 'FAIL %s: %s\n' "$case_name" "$*" >&2
  for file in "$TMP_ROOT/out" "$TMP_ROOT/err"; do
    [[ -e $file ]] && { printf -- '--- %s\n' "$file" >&2; cat -- "$file" >&2; }
  done
  exit 1
}

# reset_world: removes the last case's repositories, state, queue files and logs.
reset_world() {
  rm -rf -- "$ORIGIN" "$WORK" "$OTHER" "$LAUNCH/local-only"
  rm -f -- "$GH_STATE"/* "$GH_LOG" "$CALLS_LOG" "$TURN_FILE" "$BOUND_FILE" "$RELEASED_FILE" \
    "$TMP_ROOT/out" "$TMP_ROOT/err"
  rm -rf -- "$TMPDIR/merge-turn"
  : >"$LAUNCH/inflight-files.txt"
  : >"$LAUNCH/round-events.ndjson"
}

# numbered <file>: writes ten lines, `line N`.
numbered() {
  local number
  : >"$1"
  for number in 1 2 3 4 5 6 7 8 9 10; do
    printf 'line %s\n' "$number" >>"$1"
  done
}

# new_world: a fresh origin and clone. origin/main holds seed.txt as ten numbered lines, other.txt and a file whose name
# is not ASCII; the clone sits on that base, BASE_SHA, and the round's queue turn is granted.
new_world() {
  reset_world
  git init -q --bare -b main "$ORIGIN"
  git init -q -b main "$WORK"
  git -C "$WORK" remote add origin "$ORIGIN"
  numbered "$WORK/seed.txt"
  printf 'other\n' >"$WORK/other.txt"
  printf 'accented\n' >"$WORK/café.txt"
  git -C "$WORK" add -- seed.txt other.txt café.txt
  git -C "$WORK" "${GIT_TEST[@]}" commit -q -m base
  git -C "$WORK" push -q origin main
  BASE_SHA=$(git -C "$WORK" rev-parse --verify HEAD^{commit})
  touch -- "$TURN_FILE"
}

# replay_world <main commit> <head commit>: an origin whose main is the first commit and whose PR head branch is the
# second, both with their history fetched from this repository three commits deep, shallow. The clone sits on main, and
# BASE_SHA is main's commit. A checkout without the commits fails the fetch with git's error.
replay_world() {
  reset_world
  git init -q --bare -b main "$ORIGIN"
  git -C "$ORIGIN" fetch -q --no-tags --depth=3 "$REPO" "$1:refs/heads/main" "$2:refs/heads/$HEAD_BRANCH"
  git clone -q -b main "$ORIGIN" "$WORK"
  BASE_SHA=$1
  HEAD_SHA=$2
  touch -- "$TURN_FILE"
}

# full <revision>: prints the full commit id of a commit revision of this repository. CI checks out one ref with its
# history, so a pull request's head commit that no branch keeps is absent there: when this checkout lacks the commit, it
# is fetched from origin by its object id, which GitHub serves for a commit that a pull ref reaches, so a caller whose
# revision this checkout may lack names the full id. A fetch or read that fails ends the test with its cause, because
# the replay cannot run without the commit.
full() {
  local sha
  if ! sha=$(git -C "$REPO" rev-parse --verify --quiet "$1^{commit}" 2>/dev/null); then
    if ! git -C "$REPO" fetch --quiet --no-tags --no-write-fetch-head origin "$1"; then
      printf 'cannot fetch commit %s from origin for the replay\n' "$1" >&2
      exit 2
    fi
    if ! sha=$(git -C "$REPO" rev-parse --verify "$1^{commit}"); then
      printf 'cannot read commit %s after fetching it for the replay\n' "$1" >&2
      exit 2
    fi
  fi
  printf '%s\n' "$sha"
}

# edit_line <file> <line> <text>: replaces line <line> of <file> with <text>.
edit_line() {
  sed -i "$2s/.*/$3/" "$1"
}

# pr_head <path> <line> <text>: commits one edit on the pull request's branch, cut from BASE_SHA, and sets HEAD_SHA.
pr_head() {
  git -C "$WORK" switch -q -C "$HEAD_BRANCH" "$BASE_SHA"
  edit_line "$WORK/$1" "$2" "$3"
  git -C "$WORK" add -- "$1"
  git -C "$WORK" "${GIT_TEST[@]}" commit -q -m "pull request edits $1"
  HEAD_SHA=$(git -C "$WORK" rev-parse --verify HEAD^{commit})
}

# claim_commit <claimant> <path> <line> <text>: commits one edit of the claimant on its branch, cut from BASE_SHA, which
# origin never receives, and writes the pack that the round's list names it by (CLAIM_TIP).
claim_commit() {
  git -C "$WORK" switch -q -C "$1" "$BASE_SHA"
  edit_line "$WORK/$2" "$3" "$4"
  git -C "$WORK" add -- "$2"
  git -C "$WORK" "${GIT_TEST[@]}" commit -q -m "claimant edits $2"
  CLAIM_TIP=$(git -C "$WORK" rev-parse --verify HEAD^{commit})
  mkdir -p -- "$LAUNCH/local-only"
  git -C "$WORK" rev-list --objects "$CLAIM_TIP" --not origin/main \
    | git -C "$WORK" pack-objects --quiet --stdout > "$LAUNCH/local-only/$CLAIM_TIP.pack"
}

# claim_commit_fresh <claimant> <path> <line> <text> [<line> <text>...]: commits the claimant's edits of <path> in a
# scratch clone of origin and writes the pack that the round's list names it by (CLAIM_TIP), as claim_commit does.
# The case's clone never receives the commit's objects, so only the pack carries them, the form a committed
# local-only claim takes when its work stayed on another host.
claim_commit_fresh() {
  local path=$2 src=$TMP_ROOT/claimant-src
  shift 2
  rm -rf -- "$src"
  git clone -q "$ORIGIN" "$src"
  while (($#)); do
    edit_line "$src/$path" "$1" "$2"
    shift 2
  done
  git -C "$src" add -- "$path"
  git -C "$src" "${GIT_TEST[@]}" commit -q -m "claimant edits $path"
  CLAIM_TIP=$(git -C "$src" rev-parse --verify HEAD^{commit})
  mkdir -p -- "$LAUNCH/local-only"
  git -C "$src" rev-list --objects "$CLAIM_TIP" --not origin/main \
    | git -C "$src" pack-objects --quiet --stdout > "$LAUNCH/local-only/$CLAIM_TIP.pack"
}

# land_on_main <path> <line> <text>: lands an edit of <path> on origin/main from another clone, as another pull request
# does, so the case's clone keeps its own origin/main until the gate fetches it. Sets MAIN_SHA.
land_on_main() {
  rm -rf -- "$OTHER"
  git clone -q -b main "$ORIGIN" "$OTHER"
  edit_line "$OTHER/$1" "$2" "$3"
  git -C "$OTHER" add -- "$1"
  git -C "$OTHER" "${GIT_TEST[@]}" commit -q -m "another pull request edits $1"
  git -C "$OTHER" push -q origin main
  MAIN_SHA=$(git -C "$OTHER" rev-parse --verify HEAD^{commit})
}

# claim_line <path> <claimant> [<marker> [<commit>]]: appends one claim to the round's in-flight list.
claim_line() {
  if [[ -n ${4-} ]]; then
    printf '%s\t%s\t%s\t%s\n' "$1" "$2" "$3" "$4" >>"$LAUNCH/inflight-files.txt"
  elif [[ $# -ge 3 ]]; then
    printf '%s\t%s\t%s\n' "$1" "$2" "$3" >>"$LAUNCH/inflight-files.txt"
  else
    printf '%s\t%s\n' "$1" "$2" >>"$LAUNCH/inflight-files.txt"
  fi
}

# set_pr <head> <files json>: the pull request's head, its open state and its files, which the stub gh answers.
set_pr() {
  printf '%s\n' "$1" >"$GH_STATE/head"
  printf 'OPEN\n' >"$GH_STATE/state"
  printf '%s\n' "$2" >"$GH_STATE/files.json"
}

# run_merge [directory]: the case's pr-merge of PR 5 in the case's clone, run from <directory> — the clone's top
# directory when the argument is absent. The status goes to got, and the output and stderr to $TMP_ROOT/out and
# $TMP_ROOT/err.
run_merge() {
  local status=0 directory=${1:-$WORK}
  (cd -- "$directory" && "$POST" pr-merge 5) >"$TMP_ROOT/out" 2>"$TMP_ROOT/err" || status=$?
  got=$status
}

# sent_merge: whether the call sent a merge request to gh.
sent_merge() {
  grep -qF 'pr merge' "$GH_LOG" 2>/dev/null
}
