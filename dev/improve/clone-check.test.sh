#!/usr/bin/env bash
# Runs clone-check.sh against real git clones. Each case builds its origin and its clone under one temporary
# directory outside the repository, and the script deletes that directory on exit.
#
#   dev/improve/clone-check.test.sh
set -euo pipefail

# The runner's helpers that the module calls. These match the runner's message prefix and its exit codes.
readonly STDERR_PREFIX='improve runner:'
fail() {
  local code=$1
  shift
  printf '%s %s\n' "$STDERR_PREFIX" "$*" >&2
  exit "$code"
}

# The runner's live-round check. TEST_ROUND_LIVE=1 makes the direction's round look live.
round_is_live() {
  [[ ${TEST_ROUND_LIVE:-0} == 1 ]]
}

SCRIPT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
source "$SCRIPT_DIR/clone-check.sh"

TMP_ROOT=$(mktemp -d)
trap 'rm -rf -- "$TMP_ROOT"' EXIT
export GIT_CONFIG_GLOBAL=/dev/null GIT_CONFIG_NOSYSTEM=1
export GIT_AUTHOR_NAME=test GIT_AUTHOR_EMAIL=test@example.invalid
export GIT_COMMITTER_NAME=test GIT_COMMITTER_EMAIL=test@example.invalid
direction=dead_code
case_name=

# Builds the case's origin, charlie-bot.git, and a clone of it on local main at the commit without the hooks.
# Then origin main moves to the commit that adds them: the shape of a clone that an earlier landing left behind.
setup_stale_clone() {  # setup_stale_clone <case name>
  local case_dir=$TMP_ROOT/$1 seed
  case_name=$1
  seed=$case_dir/seed
  ROUND_ROOT=$case_dir/improve/$direction
  mkdir -p -- "$case_dir/remotes" "$ROUND_ROOT"
  git init -q --bare --initial-branch=main "$case_dir/remotes/charlie-bot.git"
  git init -q --initial-branch=main "$seed"
  printf 'base\n' >"$seed/README.md"
  git -C "$seed" add -A
  git -C "$seed" commit -q -m "base without the hooks"
  git -C "$seed" push -q "$case_dir/remotes/charlie-bot.git" main
  git clone -q "$case_dir/remotes/charlie-bot.git" "$ROUND_ROOT/charlie-bot"
  git -C "$ROUND_ROOT/charlie-bot" config core.hooksPath dev/git-hooks
  mkdir -p -- "$seed/dev/git-hooks"
  printf '#!/usr/bin/env bash\nexit 0\n' >"$seed/dev/git-hooks/pre-push"
  chmod 755 -- "$seed/dev/git-hooks/pre-push"
  git -C "$seed" add -A
  git -C "$seed" commit -q -m "add the hooks"
  git -C "$seed" push -q "$case_dir/remotes/charlie-bot.git" main
}

head_of() {
  git -C "$ROUND_ROOT/charlie-bot" rev-parse HEAD
}

stash_count() {
  git -C "$ROUND_ROOT/charlie-bot" stash list | wc -l
}

# Runs one module function in a subshell, as the runner runs it, and checks its exit status and its stderr text.
expect_exit() {  # expect_exit <status> <stderr text, empty for none> <function>
  local want=$1 text=$2 function_name=$3 got=0
  ( "$function_name" ) 2>"$TMP_ROOT/stderr" || got=$?
  if (( got != want )) || { [[ -n $text ]] && ! grep -qF -- "$text" "$TMP_ROOT/stderr"; }; then
    printf 'FAIL %s: %s exited %s, want %s; stderr:\n' "$case_name" "$function_name" "$got" "$want" >&2
    cat -- "$TMP_ROOT/stderr" >&2
    exit 1
  fi
  printf 'ok %s: %s exits %s\n' "$case_name" "$function_name" "$want"
}

assert_equal() {  # assert_equal <what> <got> <want>
  if [[ $2 != "$3" ]]; then
    printf 'FAIL %s: %s is %s, want %s\n' "$case_name" "$1" "$2" "$3" >&2
    exit 1
  fi
}

assert_detached() {
  if git -C "$ROUND_ROOT/charlie-bot" symbolic-ref -q HEAD >/dev/null; then
    printf 'FAIL %s: HEAD still names a branch\n' "$case_name" >&2
    exit 1
  fi
}

# The stale clone fails the check, the sync brings it to origin/main, and then the check passes. The sync detaches HEAD
# and leaves local main at the commit it had.
check_stale_clone_passes_after_sync() {
  local origin_main old_head
  setup_stale_clone stale
  origin_main=$(git -C "$TMP_ROOT/stale/remotes/charlie-bot.git" rev-parse main)
  old_head=$(head_of)
  expect_exit 4 "has no executable dev/git-hooks/pre-push" check_clone
  expect_exit 0 "" sync_clone
  expect_exit 0 "" check_clone
  assert_equal "HEAD" "$(head_of)" "$origin_main"
  assert_detached
  assert_equal "local main" "$(git -C "$ROUND_ROOT/charlie-bot" rev-parse main)" "$old_head"
}

# A clone that names no hooks path passes the identity check, and the sync sets the path, so the pushes of the round run
# the clone's pre-push hook.
check_unset_hooks_path_is_set_by_the_sync() {
  setup_stale_clone unset-hooks
  git -C "$ROUND_ROOT/charlie-bot" config --unset core.hooksPath
  expect_exit 0 "" check_clone_identity
  expect_exit 0 "" sync_clone
  assert_equal "core.hooksPath" "$(git -C "$ROUND_ROOT/charlie-bot" config --get core.hooksPath)" "dev/git-hooks"
  expect_exit 0 "" check_clone
}

# An agent run names its hooks path at system level, which is not the clone's own setting.
check_a_system_hooks_path_is_not_the_clones() {
  setup_stale_clone system-hooks
  git -C "$ROUND_ROOT/charlie-bot" config --unset core.hooksPath
  printf '[core]\n\thooksPath = /synthetic/run-hooks\n' >"$TMP_ROOT/system-gitconfig"
  (
    export GIT_CONFIG_NOSYSTEM=0 GIT_CONFIG_SYSTEM="$TMP_ROOT/system-gitconfig"
    expect_exit 0 "" sync_clone
    assert_equal "core.hooksPath" "$(git -C "$ROUND_ROOT/charlie-bot" config --local --get core.hooksPath)" "dev/git-hooks"
  )
}

check_wrong_hooks_path_exits_4() {
  local head
  setup_stale_clone hooks-path
  git -C "$ROUND_ROOT/charlie-bot" config core.hooksPath .githooks
  head=$(head_of)
  expect_exit 4 "does not set core.hooksPath to dev/git-hooks" check_clone
  expect_exit 4 "does not set core.hooksPath to dev/git-hooks" sync_clone
  assert_equal "HEAD" "$(head_of)" "$head"
}

check_foreign_origin_exits_4() {
  local head
  setup_stale_clone foreign-origin
  git init -q --bare "$TMP_ROOT/foreign-origin/remotes/other.git"
  git -C "$ROUND_ROOT/charlie-bot" remote set-url origin "$TMP_ROOT/foreign-origin/remotes/other.git"
  head=$(head_of)
  expect_exit 4 "origin does not point at charlie-bot" check_clone
  expect_exit 4 "origin does not point at charlie-bot" sync_clone
  assert_equal "HEAD" "$(head_of)" "$head"
}

# A tracked file's local work, which origin/main also changed, and an untracked file. The sync stashes both, so the
# checkout runs on a clean tree: HEAD is origin/main, and one stash holds both files' content. The stash message names
# the direction, the UTC time and the commit that was checked out.
check_uncommitted_work_is_stashed_by_the_sync() {
  local clone head origin_main stash_sha message
  setup_stale_clone uncommitted
  clone=$ROUND_ROOT/charlie-bot
  printf 'upstream\n' >"$TMP_ROOT/uncommitted/seed/README.md"
  git -C "$TMP_ROOT/uncommitted/seed" commit -q -am "origin changes the README"
  git -C "$TMP_ROOT/uncommitted/seed" push -q "$TMP_ROOT/uncommitted/remotes/charlie-bot.git" main
  origin_main=$(git -C "$TMP_ROOT/uncommitted/remotes/charlie-bot.git" rev-parse main)
  printf 'local work\n' >"$clone/README.md"
  printf 'notes\n' >"$clone/notes.txt"
  head=$(head_of)
  expect_exit 0 "stashed 2 uncommitted path(s)" sync_clone
  assert_equal "HEAD" "$(head_of)" "$origin_main"
  assert_detached
  assert_equal "tree status" "$(git -C "$clone" status --porcelain --untracked-files=all)" ""
  assert_equal "stash count" "$(stash_count)" 1
  stash_sha=$(git -C "$clone" rev-parse refs/stash)
  assert_equal "stashed README.md" "$(git -C "$clone" show "$stash_sha:README.md")" "local work"
  assert_equal "stashed notes.txt" "$(git -C "$clone" show "$stash_sha^3:notes.txt")" "notes"
  message=$(git -C "$clone" show -s --format=%s "$stash_sha")
  [[ $message == *"$direction"* && $message == *"$head"* \
    && $message =~ [0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}Z ]] \
    || { printf 'FAIL %s: the stash message is %s\n' "$case_name" "$message" >&2; exit 1; }
}

# A clone without local work makes no stash and prints nothing.
check_clean_clone_makes_no_stash() {
  setup_stale_clone clean
  expect_exit 0 "" sync_clone
  assert_equal "stderr lines" "$(grep -c '' -- "$TMP_ROOT/stderr")" 0
  assert_equal "stash count" "$(stash_count)" 0
}

# Two stages of one path make the index unmerged, so git refuses the stash. The sync exits 4, names the cause and
# changes no file.
check_unmerged_index_exits_4_and_keeps_its_files() {
  local clone head base ours theirs
  setup_stale_clone unmerged
  clone=$ROUND_ROOT/charlie-bot
  base=$(printf 'base\n' | git -C "$clone" hash-object -w --stdin)
  ours=$(printf 'ours\n' | git -C "$clone" hash-object -w --stdin)
  theirs=$(printf 'theirs\n' | git -C "$clone" hash-object -w --stdin)
  printf '100644 %s 1\tREADME.md\n100644 %s 2\tREADME.md\n100644 %s 3\tREADME.md\n' \
    "$base" "$ours" "$theirs" | git -C "$clone" update-index --index-info
  assert_equal "unmerged entries" "$(git -C "$clone" ls-files -u | wc -l)" 3
  printf 'local work\n' >"$clone/README.md"
  printf 'notes\n' >"$clone/notes.txt"
  head=$(head_of)
  expect_exit 4 "cannot stash the direction clone's uncommitted work" sync_clone
  assert_equal "HEAD" "$(head_of)" "$head"
  assert_equal "README.md" "$(cat -- "$clone/README.md")" "local work"
  assert_equal "notes.txt" "$(cat -- "$clone/notes.txt")" "notes"
  assert_equal "stash count" "$(stash_count)" 0
}

# A live previous round keeps its clone: the sync exits 5 before it stashes, so the local work stays in the tree.
check_live_round_keeps_its_clone() {
  local head
  setup_stale_clone live-round
  head=$(head_of)
  printf 'local work\n' >"$ROUND_ROOT/charlie-bot/README.md"
  TEST_ROUND_LIVE=1 expect_exit 5 "the previous round still runs" sync_clone
  assert_equal "HEAD" "$(head_of)" "$head"
  assert_equal "README.md" "$(cat -- "$ROUND_ROOT/charlie-bot/README.md")" "local work"
  assert_equal "stash count" "$(stash_count)" 0
}

# An ignored directory stays in place with its files, and the stash takes only the untracked file.
check_ignored_directory_stays_in_place() {
  local clone stash_sha
  setup_stale_clone ignored
  clone=$ROUND_ROOT/charlie-bot
  printf 'target/\n' >>"$clone/.git/info/exclude"
  mkdir -p -- "$clone/target"
  printf 'build output\n' >"$clone/target/out.bin"
  printf 'notes\n' >"$clone/notes.txt"
  expect_exit 0 "stashed 1 uncommitted path(s)" sync_clone
  assert_equal "build output" "$(cat -- "$clone/target/out.bin")" "build output"
  stash_sha=$(git -C "$clone" rev-parse refs/stash)
  assert_equal "untracked paths in the stash" "$(git -C "$clone" ls-tree -r --name-only "$stash_sha^3")" "notes.txt"
}

# The sync keeps the clone's local branches and its earlier stashes, and the new stash goes on top of them.
check_sync_keeps_local_branches_and_earlier_stashes() {
  local clone head earlier
  setup_stale_clone keeps-refs
  clone=$ROUND_ROOT/charlie-bot
  git -C "$clone" branch topic
  printf 'earlier work\n' >"$clone/README.md"
  git -C "$clone" stash push -q -m "an earlier stash"
  earlier=$(git -C "$clone" rev-parse refs/stash)
  printf 'work\n' >"$clone/README.md"
  head=$(head_of)
  expect_exit 0 "stashed 1 uncommitted path(s)" sync_clone
  assert_equal "earlier stash" "$(git -C "$clone" rev-parse 'stash@{1}')" "$earlier"
  assert_equal "stash count" "$(stash_count)" 2
  assert_equal "topic branch" "$(git -C "$clone" rev-parse topic)" "$head"
}

check_missing_clone_exits_4() {
  case_name=missing-clone
  ROUND_ROOT=$TMP_ROOT/missing-clone/improve/$direction
  mkdir -p -- "$ROUND_ROOT"
  expect_exit 4 "the direction clone is missing" sync_clone
  expect_exit 4 "the direction clone is missing" check_clone
}

# Waits until process $1 runs git, so the sync sees a git process and not the shell that starts it.
wait_until_git() {  # wait_until_git <pid>
  local attempt
  for attempt in $(seq 1 100); do
    [[ $(tr '\0' ' ' 2>/dev/null <"/proc/$1/cmdline") == git\ * ]] && return 0
    sleep 0.05
  done
  printf 'FAIL %s: process %s did not run git\n' "$case_name" "$1" >&2
  exit 1
}

# Runs the sync while one live git process uses the clone. The sync must exit 4 and leave the lock, the checkout and
# HEAD as they were. The process starts git with the arguments after <directory>, and it blocks on a pipe that the test
# holds open until the check ends.
expect_sync_refused_for_live_git() {  # expect_sync_refused_for_live_git <directory> <git arguments...>
  local directory=$1 fifo git_pid head
  local clone=$ROUND_ROOT/charlie-bot lock=$ROUND_ROOT/charlie-bot/.git/index.lock
  shift
  fifo=$(mktemp -u -- "$TMP_ROOT/pipe.XXXXXX")
  mkfifo -- "$fifo"
  printf 'partial index\n' >"$lock"
  head=$(head_of)
  ( cd -- "$directory" && exec git "$@" ) <"$fifo" &
  git_pid=$!
  exec 3<>"$fifo"
  wait_until_git "$git_pid"
  expect_exit 4 "the direction clone's index lock stays" sync_clone
  [[ -e $lock ]] || { printf 'FAIL %s: the sync removed the lock of a live git process\n' "$case_name" >&2; exit 1; }
  assert_equal "HEAD" "$(head_of)" "$head"
  exec 3>&-
  wait "$git_pid"
  rm -- "$lock"
}

# A lock that a killed git process left, with no git process using the clone, is removed. The sync logs one line that
# names the lock, and the checkout then moves the clone to origin/main.
check_stale_index_lock_is_removed() {
  local lock origin_main
  setup_stale_clone stale-lock
  lock=$ROUND_ROOT/charlie-bot/.git/index.lock
  origin_main=$(git -C "$TMP_ROOT/stale-lock/remotes/charlie-bot.git" rev-parse main)
  printf 'partial index\n' >"$lock"
  expect_exit 0 "removed a stale index lock that no git process uses: $lock" sync_clone
  assert_equal "stderr lines" "$(grep -c '' -- "$TMP_ROOT/stderr")" 1
  [[ ! -e $lock ]] || { printf 'FAIL %s: the stale lock is still there\n' "$case_name" >&2; exit 1; }
  assert_equal "HEAD" "$(head_of)" "$origin_main"
}

# A lock that a live git process uses stays. The process uses the clone as its working directory in one case, and as the
# argument of `git -C` in the other.
check_lock_held_by_live_git_fails_the_sync() {
  setup_stale_clone live-lock
  expect_sync_refused_for_live_git "$ROUND_ROOT/charlie-bot" cat-file --batch
  expect_sync_refused_for_live_git "$TMP_ROOT" -C "$ROUND_ROOT/charlie-bot" cat-file --batch
}

check_stale_clone_passes_after_sync
check_unset_hooks_path_is_set_by_the_sync
check_a_system_hooks_path_is_not_the_clones
check_wrong_hooks_path_exits_4
check_foreign_origin_exits_4
check_uncommitted_work_is_stashed_by_the_sync
check_clean_clone_makes_no_stash
check_unmerged_index_exits_4_and_keeps_its_files
check_live_round_keeps_its_clone
check_ignored_directory_stays_in_place
check_sync_keeps_local_branches_and_earlier_stashes
check_missing_clone_exits_4
check_stale_index_lock_is_removed
check_lock_held_by_live_git_fails_the_sync
printf 'clone-check: every case passed\n'
