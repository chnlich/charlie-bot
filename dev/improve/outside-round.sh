# The round host's setup for a kit entry that runs outside a round: the round profile home, the live revision's tools,
# and the checkout and build that a serve side outside a round runs. Three entries source it: merge-outside-round.sh (a
# merge), github-post-outside-round.sh (every other github-post.sh verb), and side-outside-round.sh (one trial side).
# This file is the one owner of that setup, so the entries resolve the home, the tools and the side's tree the same way.
#
# The runner keeps each kit revision's tools under ~/improve/runner/bin/<revision>/: the charliebot that a round calls,
# the gh shim, the leak scripts, the kit (kit/: dev/ and the files outside it that commit-bin.sh lists) and the
# skills (skills/). The link ~/improve/runner/bin/charliebot names the live revision, the revision of the latest
# launch. The round profile home is ~/improve/home, which the runner refreshes at every launch with the leak patterns
# file that github-post.sh reads. No copy of that file is made anywhere else.
#
# refuse <reason>: name the reason on stderr, with the entry's own name, and exit 2. Nothing was sent or started.
#
# outside_round_fail <reason>: name a setup failure on stderr and exit 1. The failure is not a caller input, so its
# status is not 2: a fetch or a build that fails leaves the caller's command line unchanged.
#
# outside_round_absolute <option> <path>: set resolved_path to the absolute form of an evidence directory, or refuse by
# name when a relative path does not resolve.
#
# outside_round_require_round_host: refuse by name unless this host holds the round profile home and the runner root.
# Those two directories are the round host's, and no other host of the operator's holds both, so the check refuses a
# run on any other host before it reads an input or starts anything.
#
# outside_round_enter: the live revision is the one that the link names. It sets link_revision by
# outside_round_link_revision, then calls outside_round_enter_revision with it. github-post-outside-round.sh and
# side-outside-round.sh enter this way.
#
# outside_round_link_revision: set link_revision to the revision that ~/improve/runner/bin/charliebot names, or refuse
# by name when the link is missing, names no revision, or the revision's charliebot is not the link's target. The check
# runs before any of the revision's binaries does.
#
# outside_round_own_revision <kit directory>: set own_revision to the revision whose kit the directory is,
# ~/improve/runner/bin/<revision>/kit/dev/improve, or refuse by name when it is any other directory. A merge's kit runs
# the tools of its own revision, so its place in the runner names the revision it runs.
#
# outside_round_enter_revision <revision>: refuse by name when the round profile home, its leak patterns file or the
# revision's tools are missing or do not run. Otherwise set CHARLIEBOT_HOME to the round profile home, put the
# revision's tool directory first on PATH, set live_revision, live_dir, live_kit_dir, live_skills_dir and live_script
# for that revision, and call it before any text leaves the host. The names keep "live" for the revision that runs the
# call.
#
# outside_round_side_tree <origin> <commit>: set side_tree to a checkout of <commit> pinned by that full sha. The
# checkout is a worktree of this entry's own bare mirror under ~/improve/outside-round/repo.git, never a direction's
# round clone, which a round resets. A commit that <origin> does not hold refuses by name.
#
# outside_round_side_build <commit>: set side_build_dir to the directory that holds the server binary, the charliebot
# and the mock-home built from the pinned tree, and record the commit beside the server binary. A build that fails is a
# setup failure, not a refused input. A complete earlier build of the same commit is reused.
#
# outside_round_side_prepare <origin> <commit>: take this entry's setup lock, then run outside_round_side_tree and
# outside_round_side_build. Two side runs on the host serialize here, so neither one's fetch, worktree or target writes
# under the other. Each copy that the setup makes (the bare mirror, a tree checkout and the installed binaries) first
# checks the free-space floor of target-cache.sh with free-floor.sh, and exits 74 below it before it copies.
#
# Sourced, not run: this file defines functions and constants and runs nothing.

source "$(dirname -- "${BASH_SOURCE[0]}")/git-remote.sh"

# The round's home and runner root come from the side environment's one owner, which the round runner sources too.
readonly OUTSIDE_ROUND_KIT_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
source "$OUTSIDE_ROUND_KIT_DIR/side-env.sh" \
  || { printf 'outside-round.sh: cannot read %s\n' "$OUTSIDE_ROUND_KIT_DIR/side-env.sh" >&2; exit 1; }
readonly OUTSIDE_ROUND_HOME=$(side_env_round_home "$HOME")
readonly OUTSIDE_ROUND_RUNNER_ROOT=$(side_env_runner_root "$HOME")
# The outside-round root holds what a side outside a round needs that no round owns: the bare mirror, the pinned
# worktrees, the build output, the cargo target and each run's record directory. The side's own TMPDIR stays under the
# host's short scratch root instead, because the trial's sockets must stay under the socket-path limit.
readonly OUTSIDE_ROUND_ROOT="$HOME/improve/outside-round"

refuse() {
  printf '%s: %s; nothing was sent or started.\n' "${0##*/}" "$*" >&2
  exit 2
}

outside_round_fail() {
  printf '%s: %s\n' "${0##*/}" "$*" >&2
  exit 1
}

# outside_round_absolute <option> <path>: set resolved_path to the absolute form of the directory that <option> names.
# A relative path resolves against the current directory. One that does not resolve refuses by name and says it is
# relative, so the caller does not report a missing file beneath a directory the user meant elsewhere. This sets a
# variable rather than printing one, because a refusal inside command substitution would exit only that subshell.
outside_round_absolute() {
  local option=$1 path=$2
  if [[ $path == /* ]]; then
    resolved_path=$path
    return 0
  fi
  resolved_path=$(realpath -e -- "$path" 2> /dev/null) \
    || refuse "$option names the relative path \"$path\", which does not resolve from $PWD; give an absolute path"
}

# outside_round_require_round_host: the explicit check that this is the improve round host. The round profile home and
# the runner root are that host's own directories, so a run on the agent box or any other host refuses here by name.
outside_round_require_round_host() {
  [[ -d $OUTSIDE_ROUND_HOME ]] \
    || refuse "this entry runs only on the improve round host, which holds $OUTSIDE_ROUND_HOME; this host does not"
  [[ -d $OUTSIDE_ROUND_RUNNER_ROOT ]] \
    || refuse "this entry runs only on the improve round host, which holds $OUTSIDE_ROUND_RUNNER_ROOT;" \
      "this host does not"
}

outside_round_enter() {
  outside_round_link_revision
  outside_round_enter_revision "$link_revision"
}

outside_round_link_revision() {
  local live_link="$OUTSIDE_ROUND_RUNNER_ROOT/bin/charliebot" live_target link_binary
  [[ -L $live_link ]] || refuse "the live charliebot link is missing: $live_link"
  live_target=$(readlink -- "$live_link")
  link_revision=${live_target#charliebot-}
  [[ $live_target == "charliebot-$link_revision" && $link_revision =~ ^[0-9a-f]{40}$ ]] \
    || refuse "the live charliebot link names no kit revision: $live_link -> $live_target"
  # The link's charliebot is checked before enter runs it, so a binary that is not the link's target runs nowhere.
  link_binary="$OUTSIDE_ROUND_RUNNER_ROOT/bin/$link_revision/charliebot"
  [[ -x $link_binary ]] || refuse "the live revision $link_revision has no charliebot: $link_binary"
  [[ $(readlink -f -- "$link_binary") == "$(readlink -f -- "$live_link")" ]] \
    || refuse "the live revision's charliebot does not resolve to the live link: $link_binary"
}

outside_round_own_revision() {
  local dir=$1 bin="$OUTSIDE_ROUND_RUNNER_ROOT/bin/" name
  name=${dir#"$bin"}
  name=${name%%/*}
  [[ $dir == "$bin$name/kit/dev/improve" && $name =~ ^[0-9a-f]{40}$ ]] \
    || refuse "the kit runs only from ${bin}<revision>/kit/dev/improve, and it runs from $dir"
  own_revision=$name
}

outside_round_enter_revision() {
  local live=$1
  [[ -z ${IMPROVE_LAUNCH_DIR-} ]] \
    || refuse "IMPROVE_LAUNCH_DIR names a round, and this entry point runs outside a round"

  # The round profile home and the runner root, as remote-runner.sh sets them.
  local round_home=$OUTSIDE_ROUND_HOME runner_root=$OUTSIDE_ROUND_RUNNER_ROOT
  [[ -d $round_home ]] || refuse "the round profile home is missing: $round_home"
  local patterns="$round_home/skills_leak_patterns.local.txt"
  [[ -r $patterns ]] || refuse "the round profile home lacks its leak patterns file: $patterns"

  live_dir="$runner_root/bin/$live"
  live_binary="$live_dir/charliebot"
  [[ -x $live_binary ]] || refuse "the live revision $live has no charliebot: $live_binary"
  "$live_binary" screenshots sizes > /dev/null || refuse "the live charliebot does not run: $live_binary"

  live_script="$live_dir/kit/dev/improve/github-post.sh"
  [[ -x $live_script ]] || refuse "the live revision $live has no kit script: $live_script"

  # The kit and skills of the revision, and the revision itself, so a side outside a round takes the same values a
  # round's side takes for IMPROVE_KIT_DIR, IMPROVE_SKILLS_DIR and IMPROVE_KIT_REVISION.
  live_revision=$live
  live_kit_dir="$live_dir/kit"
  live_skills_dir="$live_dir/skills"

  export CHARLIEBOT_HOME=$round_home
  export PATH="$live_dir:$PATH"
}

# outside_round_build_dir <commit>: print the directory that holds the build of a tree commit.
outside_round_build_dir() {
  printf '%s\n' "$OUTSIDE_ROUND_ROOT/build/$1"
}

# outside_round_load_floor: load target-cache.sh and free-floor.sh when a side tree or build runs, so callers that
# source outside-round.sh only for merges or GitHub posts need not carry those files.
outside_round_load_floor() {
  if [[ -z ${TARGET_FREE_FLOOR_MIB-} ]]; then
    source "$OUTSIDE_ROUND_KIT_DIR/target-cache.sh" \
      || outside_round_fail "cannot read $OUTSIDE_ROUND_KIT_DIR/target-cache.sh"
  fi
  if ! declare -F free_floor_check >/dev/null; then
    source "$OUTSIDE_ROUND_KIT_DIR/../../scripts/release/free-floor.sh" \
      || outside_round_fail "cannot read the free-floor module beside the kit"
  fi
}

# outside_round_side_tree <origin> <commit>: set side_tree to a checkout of <commit>, pinned by that full sha.
outside_round_side_tree() {
  local origin=$1 commit=$2 mirror="$OUTSIDE_ROUND_ROOT/repo.git" tree
  local head
  outside_round_load_floor
  tree="$OUTSIDE_ROUND_ROOT/trees/$commit"
  mkdir -p -- "$OUTSIDE_ROUND_ROOT/trees" \
    || outside_round_fail "cannot make the outside-round trees directory under $OUTSIDE_ROUND_ROOT"
  if [[ ! -d $mirror ]]; then
    free_floor_check "$TARGET_FREE_FLOOR_MIB" "$OUTSIDE_ROUND_ROOT" "the bare mirror clone"
    git_read clone --quiet --bare -- "$origin" "$mirror" \
      || outside_round_fail "cannot clone the origin $origin into $mirror; check the origin and the network"
  fi
  if ! git -C "$mirror" cat-file -e "${commit}^{commit}" 2>/dev/null; then
    git_read -C "$mirror" fetch --quiet -- "$origin" "$commit" \
      || refuse "the origin $origin does not hold the tree commit $commit"
  fi
  # scripts/release/trial.sh reads the commit's merge base with origin/main, so the mirror keeps that ref even though it
  # is bare: the launcher's clone names it the same way.
  git_read -C "$mirror" fetch --quiet -- "$origin" "+refs/heads/main:refs/remotes/origin/main" \
    || outside_round_fail "cannot fetch origin/main from $origin into $mirror, which the serve trial reads the merge" \
      "base with"
  if [[ ! -d $tree ]]; then
    free_floor_check "$TARGET_FREE_FLOOR_MIB" "$OUTSIDE_ROUND_ROOT/trees" "the tree checkout of $commit"
    # The repository's worktree lock (repo_worktree_lock.rs in charliebot-core). -o keeps it from git's children.
    flock -o -w 120 "$mirror/charliebot-worktree.lock" \
      git -C "$mirror" worktree add --quiet --detach "$tree" "$commit" \
      || outside_round_fail "cannot check out the tree commit $commit at $tree under $mirror/charliebot-worktree.lock"
  else
    head=$(git -C "$tree" rev-parse HEAD 2>/dev/null) || head=
    [[ $head == "$commit" ]] \
      || outside_round_fail "the pinned tree $tree is at ${head:-no commit}, not at the tree commit $commit;" \
        "remove that directory"
  fi
  side_tree=$tree
}

# outside_round_side_build <commit>: set side_build_dir to the build of the pinned tree, reusing a complete one.
outside_round_side_build() {
  local commit=$1 tree=$side_tree build_dir record= target="$OUTSIDE_ROUND_ROOT/target"
  outside_round_load_floor
  build_dir=$(outside_round_build_dir "$commit")
  if [[ -f $build_dir/charliebot-server.source-commit && -x $build_dir/charliebot-server \
    && -x $build_dir/charliebot && -x $build_dir/mock-home ]]; then
    IFS= read -r record <"$build_dir/charliebot-server.source-commit" || record=
  fi
  if [[ $record == "$commit" ]]; then
    side_build_dir=$build_dir
    return 0
  fi
  mkdir -p -- "$build_dir" \
    || outside_round_fail "cannot make the outside-round build directory $build_dir"
  ( cd "$tree/rust" && CARGO_BUILD_JOBS=4 CARGO_TARGET_DIR="$target" \
      nice -n 19 cargo build --locked --release \
        -p charliebot-server -p charliebot-cli -p charliebot-mock-home ) \
    || outside_round_fail "the build of the tree commit $commit failed"
  free_floor_check "$TARGET_FREE_FLOOR_MIB" "$build_dir" "the build copy of $commit"
  install -m 755 -- "$target/release/charliebot-server" "$build_dir/charliebot-server" \
    || outside_round_fail "cannot install charliebot-server for the tree commit $commit"
  install -m 755 -- "$target/release/charliebot" "$build_dir/charliebot" \
    || outside_round_fail "cannot install charliebot for the tree commit $commit"
  install -m 755 -- "$target/release/mock-home" "$build_dir/mock-home" \
    || outside_round_fail "cannot install mock-home for the tree commit $commit"
  printf '%s\n' "$commit" >"$build_dir/charliebot-server.source-commit" \
    || outside_round_fail "cannot record the tree commit beside $build_dir/charliebot-server"
  side_build_dir=$build_dir
}

# outside_round_side_prepare <origin> <commit>: serialize the checkout, the build and their writes under one lock.
outside_round_side_prepare() {
  local lock_fd
  mkdir -p -- "$OUTSIDE_ROUND_ROOT" \
    || outside_round_fail "cannot make the outside-round root $OUTSIDE_ROUND_ROOT"
  exec {lock_fd}>"$OUTSIDE_ROUND_ROOT/setup.lock" \
    || outside_round_fail "cannot open the outside-round setup lock $OUTSIDE_ROUND_ROOT/setup.lock"
  flock -- "$lock_fd" \
    || outside_round_fail "cannot take the outside-round setup lock $OUTSIDE_ROUND_ROOT/setup.lock"
  outside_round_side_tree "$1" "$2"
  outside_round_side_build "$2"
  exec {lock_fd}>&-
}
