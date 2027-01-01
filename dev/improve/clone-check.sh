# The direction clone's identity, sync and pre-push check. remote-runner.sh sources this file from its launch
# directory and calls sync_clone, then check_clone, before the round's CLI build. clone-check.test.sh sources it from
# the repository. The functions read ROUND_ROOT and direction, and they call the sourcing script's fail and
# round_is_live.
#
# The round's agent works only in the direction clone, so the clone must be this protocol's clone before the round
# starts. check_clone_identity refuses a clone that is absent, whose core.hooksPath names another path, or whose origin
# is not charlie-bot. Each refusal exits 4.
#
# sync_clone sets the clone's tree to origin/main: it fetches the clone's origin, stashes the clone's uncommitted work
# and detaches HEAD at origin/main. Then it sets core.hooksPath to dev/git-hooks when the clone names no hooks path
# (set_clone_hooks), so the round's pushes run the pre-push hook.
# It keeps every local branch and every earlier stash. The uncommitted work that a stopped round left, tracked changes
# and untracked files, goes into one stash (stash_uncommitted_work), so the checkout runs on a clean tree. Ignored
# files are not stashed. A stash that git refuses, an unmerged index for example, exits 4 and changes no file. A clone
# whose previous round still runs keeps its checkout and exits 5, before anything is stashed. A .git/index.lock that no
# git process uses is removed, and the removal is logged; a lock that a git process uses exits 4.
#
# check_clone requires the pre-push hook in the clone's tree, because the round's pushes run it.

source "$(dirname -- "${BASH_SOURCE[0]}")/git-remote.sh"

# Exit 4 unless the clone is this protocol's clone: present, with core.hooksPath at dev/git-hooks or unset, and with an
# origin whose repository is charlie-bot.
check_clone_identity() {
  local clone="$ROUND_ROOT/charlie-bot"
  local hooks origin
  [[ -d $clone ]] || fail 4 "the direction clone is missing: $clone"
  hooks=$(git -C "$clone" config --local --includes --get core.hooksPath 2>/dev/null) || hooks=
  # An absolute path to a runner checkout's hooks is accepted too, so a clone from any layout runs them.
  [[ -z $hooks || $hooks == dev/git-hooks || $hooks == */dev/git-hooks ]] \
    || fail 4 "the direction clone does not set core.hooksPath to dev/git-hooks: $clone"
  origin=$(git -C "$clone" remote get-url origin 2>/dev/null) || origin=
  [[ $(basename -- "${origin:-/nonexistent}" .git) == charlie-bot ]] \
    || fail 4 "the direction clone's origin does not point at charlie-bot: ${origin:-no origin}"
}

# The pids of the git processes that use the clone, one per line. A git process uses the clone when its working
# directory is the clone or below it, or when one of its arguments names the clone, as `git -C <clone>` does. The scan
# reads /proc only, so it sees the processes that this user can read; the clone belongs to this user.
clone_git_pids() {  # clone_git_pids <clone>
  local clone=$1 real_clone proc pid cwd argument command_name
  local -a arguments=()
  real_clone=$(realpath -e -- "$clone")
  for proc in /proc/[0-9]*/cmdline; do
    arguments=()
    while IFS= read -r -d '' argument; do
      arguments+=("$argument")
    done 2>/dev/null <"$proc" || continue
    (( ${#arguments[@]} >= 1 )) || continue
    command_name=${arguments[0]##*/}
    [[ $command_name == git || $command_name == git-* ]] || continue
    pid=${proc#/proc/}
    pid=${pid%%/*}
    cwd=$(readlink -- "/proc/$pid/cwd" 2>/dev/null) || cwd=
    if [[ $cwd == "$real_clone" || $cwd == "$real_clone"/* ]]; then
      printf '%s\n' "$pid"
      continue
    fi
    for argument in "${arguments[@]}"; do
      if [[ $argument == *"$clone"* || $argument == *"$real_clone"* ]]; then
        printf '%s\n' "$pid"
        break
      fi
    done
  done
}

# Remove the clone's .git/index.lock when no git process uses the clone. A git process killed while it holds the index
# lock leaves the lock behind, and then every checkout of the clone fails with exit 4 (INC-252). The caller has already
# proved that no round of this direction runs. A lock that a git process still uses stays, and the sync fails: removing
# it would let two git processes write one index.
clear_stale_index_lock() {
  local clone="$ROUND_ROOT/charlie-bot" lock pids stamp
  lock=$clone/.git/index.lock
  [[ -e $lock ]] || return 0
  pids=$(clone_git_pids "$clone" | paste -sd ' ' -)
  [[ -z $pids ]] || fail 4 "the direction clone's index lock stays, because git pid(s) $pids use the clone: $lock"
  stamp=$(stat -c '%y %s' -- "$lock")
  rm -- "$lock" || fail 4 "cannot remove the stale index lock of the direction clone: $lock"
  printf '%s removed a stale index lock that no git process uses: %s (mtime and size: %s)\n' \
    "$STDERR_PREFIX" "$lock" "$stamp" >&2
}

# Stash the clone's uncommitted work, untracked files included, so that the checkout runs on a clean tree. Ignored files
# are not stashed: `git stash push --include-untracked` leaves them out. The stash message names the direction, the UTC
# time and the checked-out commit. A stash that git refuses exits 4 with git's message and changes no file. The stderr
# line names the stash and the number of paths, in the form of the index-lock line.
stash_uncommitted_work() {
  local clone="$ROUND_ROOT/charlie-bot" changes count head utc message stash_output stash_sha
  changes=$(git -C "$clone" status --porcelain --untracked-files=all) \
    || fail 4 "cannot read the status of the direction clone: $clone"
  [[ -n $changes ]] || return 0
  count=$(grep -c '' <<<"$changes")
  head=$(git -C "$clone" rev-parse HEAD) || fail 4 "cannot read the HEAD of the direction clone: $clone"
  utc=$(date -u +%Y-%m-%dT%H:%M:%SZ)
  message="improve/$direction sync at $utc, from checked-out commit $head"
  stash_output=$(git -C "$clone" stash push --include-untracked -m "$message" 2>&1) \
    || fail 4 "cannot stash the direction clone's uncommitted work, so its checkout stops: $clone: $stash_output"
  stash_sha=$(git -C "$clone" rev-parse --verify refs/stash) \
    || fail 4 "cannot read the stash that git made from the direction clone's uncommitted work: $clone"
  printf '%s stashed %s uncommitted path(s) of the direction clone before its checkout: %s (stash %s: %s)\n' \
    "$STDERR_PREFIX" "$count" "$clone" "$stash_sha" "$message" >&2
}

# Set the clone's tree to origin/main. The identity check runs first, so a foreign clone is refused before anything
# fetches into it. The stale index lock is cleared before the fetch. The fetch goes to the clone's own origin. The stash
# runs after the fetch and before the checkout, so a refused stash leaves the tree as it was.
sync_clone() {
  local clone="$ROUND_ROOT/charlie-bot"
  check_clone_identity
  if round_is_live "$direction"; then
    fail 5 "the previous round still runs, so the direction clone keeps its checkout: $clone"
  fi
  clear_stale_index_lock
  git_read -C "$clone" fetch --quiet --no-tags origin main \
    || fail 1 "cannot fetch origin/main into the direction clone: $clone"
  stash_uncommitted_work
  git -C "$clone" -c advice.detachedHead=false checkout --quiet --detach origin/main \
    || fail 4 "cannot set the direction clone to origin/main; git refused the checkout: $clone"
  set_clone_hooks
}

# Set core.hooksPath to dev/git-hooks when the clone names no hooks path. A clone that names another path was refused
# by check_clone_identity before the sync, so this writes only into the clone that is this protocol's.
set_clone_hooks() {
  local clone="$ROUND_ROOT/charlie-bot"
  if [[ -z $(git -C "$clone" config --local --includes --get core.hooksPath 2>/dev/null) ]]; then
    git -C "$clone" config core.hooksPath dev/git-hooks \
      || fail 1 "cannot set core.hooksPath of the direction clone: $clone"
  fi
}

# Exit 4 unless the clone is this protocol's clone and its tree carries an executable pre-push hook. The hook checks
# each push's diffs and messages for the round's credential values.
check_clone() {
  local clone="$ROUND_ROOT/charlie-bot"
  check_clone_identity
  [[ -x $clone/dev/git-hooks/pre-push ]] \
    || fail 4 "the direction clone has no executable dev/git-hooks/pre-push: $clone"
}
