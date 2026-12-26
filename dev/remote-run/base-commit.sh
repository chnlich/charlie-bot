#!/usr/bin/env bash
# The base of a run that names origin/main. The upload excludes .git, so a synced tree's repository holds only the
# runner's synthetic commits, and its origin/main used to be HEAD itself. A base-relative check such as
# `dev/check-key-file-growth.sh origin/main` then diffed HEAD against HEAD and passed. A run that names origin/main
# instead gets the caller's merge base with origin/main as a commit of its own: origin/main points at it, and the
# synthetic HEAD is its child. The check's three-dot diff then starts at the commit the caller's diff starts at. A run
# that names no origin/main makes none of these calls.
#
# The same upload limit hits a test that reads a historical tree. A caller that holds the fixture tree below has it sent
# to the build host's tree once, under a ref that keeps it from git gc.
#
# Sourced by run.sh, which runs from the directory to work in, after common.sh.

# e2fe661ea19a625aaaa9fda57e02e9a89acb3ed0:scripts, which switch_server's cross_version tests export. A repository
# without this object makes no call for it.
REMOTE_RUN_FIXTURE_TREE=e1a7311b070773ef74a40a1d060256fe1e410e73

# The tree of the merge base that remote_run_read_base_tree sets.
REMOTE_RUN_BASE_TREE=''

# Whether the run's arguments, the command name included, name origin/main.
remote_run_names_origin_main() {  # <command> [args...]
  local argument
  for argument in "$@"; do
    if [[ $argument == origin/main ]]; then
      return 0
    fi
  done
  return 1
}

# Sets REMOTE_RUN_BASE_TREE to the tree of the merge base of the caller's origin/main and HEAD in <root>. A checkout
# without that merge base stops the run.
remote_run_read_base_tree() {  # <root>
  local root=$1 merge_base
  if ! merge_base=$(git -C "$root" merge-base origin/main HEAD 2>&1); then
    printf 'sync: a run that names origin/main needs a merge base of origin/main and HEAD in %s: %s\n' \
      "$root" "$merge_base" >&2
    return 2
  fi
  REMOTE_RUN_BASE_TREE=$(git -C "$root" rev-parse "$merge_base^{tree}")
}

remote_run_holds_fixture_tree() {  # <root>
  git -C "$1" cat-file -e "$REMOTE_RUN_FIXTURE_TREE^{tree}" 2>/dev/null
}

# Wraps the remote commit command so that it also names the shipped fixture tree with a ref.
remote_run_keep_fixture_command() {  # <commit command>
  printf '{ %s; } && git update-ref refs/remote-run/e2fe661ea-scripts %s' "$1" "$REMOTE_RUN_FIXTURE_TREE"
}

# Sends a tree's objects to the build host's tree, unless that tree already holds them, and creates the tree's
# repository when it has none. The objects come from the caller's repository as one pack, which the build host indexes.
remote_run_ship_tree() {  # <root> <remote tree path> <tree>
  local root=$1 tree_path=$2 tree=$3 presence status
  local present_check="if [[ -e \"$tree_path/.git\" ]] && git -C \"$tree_path\" cat-file -e '$tree^{tree}'"
  present_check+=" 2>/dev/null; then printf present; else printf absent; fi"
  if remote_run_capture "$present_check"; then
    presence=$REMOTE_RUN_OUTPUT
  else
    status=$?
    if (( status != REMOTE_RUN_TAILSCALE_STATUS )); then
      printf 'sync: cannot check tree %s on the build host (status %s): %s\n' "$tree" "$status" "$REMOTE_RUN_OUTPUT" >&2
    fi
    return "$status"
  fi
  if [[ $presence == present ]]; then
    return 0
  fi
  local index_command="cd \"$tree_path\" || exit 2; if [[ ! -e .git ]]; then git init -q -b main || exit 2; fi; "
  index_command+="git index-pack --stdin >/dev/null || exit 2"
  if git -C "$root" rev-list --objects "$tree" | git -C "$root" pack-objects -q --stdout | \
    remote_run_stream "$index_command"; then
    return 0
  else
    status=$?
  fi
  if (( status != REMOTE_RUN_TAILSCALE_STATUS )); then
    printf 'sync: tree %s could not be sent to the build host (status %s)\n' "$tree" "$status" >&2
  fi
  return "$status"
}

# Prints the remote command that commits the upload on top of the base commit. The base commit is the base tree under
# the fixed identity of the synthetic commits, and origin/main names it. The upload's commit, HEAD, is its child.
remote_run_base_commit_command() {  # <remote tree path> <base tree> <origin command>
  local tree_path=$1 base_tree=$2 origin_command=$3
  local identity='-c user.name=remote-run -c user.email=remote-run@localhost'
  printf '%s' \
    "cd \"$tree_path\" || exit 2; git add -A || exit 2; " \
    "base=\$(git $identity commit-tree $base_tree -m 'remote-run base') || exit 2; " \
    "head=\$(git $identity commit-tree \"\$(git write-tree)\" -p \"\$base\" -m 'remote-run sync') || exit 2; " \
    "git update-ref refs/remotes/origin/main \"\$base\" || exit 2; git update-ref HEAD \"\$head\" || exit 2; " \
    "$origin_command"
}
