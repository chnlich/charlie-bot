#!/usr/bin/env bash
# The main-movement gate of pr-merge. A merge pins the reviewed head, so the combination that reaches origin/main is
# the head plus whatever origin/main holds that the head lacks. A commit of that kind that changes a file the pull
# request also changes was never reviewed with the head, so pr-merge refuses the merge when such a commit exists.
# github-post.sh runs the gate at two points: on every pr-merge call before any wait, which a rerun after exit 76
# repeats, and right before the merge request, after the landing queue's turn, because the wait may last longer than
# origin/main takes to move.
#
# Sourced: the file defines check_main_movement and main_movement_gate, and runs nothing when sourced. Exit 77 is the
# gate's refusal: nothing was merged, and the round rebases the pull request onto origin/main and gets a new review.
#
#   check_main_movement <head rev> <changed paths file>
#
# returns 0 when origin/main holds no such commit, 1 after naming each such commit and file on stderr, 2 when
# origin/main cannot be fetched or read, and 3 when this clone lacks the head commit. Each failure names its cause on
# stderr, so no failed read passes.
#
# The fetch writes only a ref this process owns, refs/improve/merge-main/<pid>, and the check deletes it before it
# returns, so no remote-tracking ref or FETCH_HEAD of the clone moves. The commits are origin/main's commits that the
# head does not contain, and each commit's changed paths are its diff against its first parent, so a merge commit's own
# change counts.
# Renames read as a deletion and an addition, so a file that either side renamed names both paths.
MAIN_MOVED_EXIT=77

# check_main_movement <head rev> <changed paths file>: see the header. The fetched ref is deleted on every return.
check_main_movement() {
  local head=$1 changed=$2 status=0
  local ref="refs/improve/merge-main/$$" error
  main_movement_scan "$head" "$changed" "$ref" || status=$?
  if ! error=$(git update-ref -d "$ref" 2>&1); then
    printf 'cannot remove the main-movement ref %s: %s\n' "$ref" "${error//$'\n'/ }" >&2
    return 2
  fi
  return "$status"
}

# main_movement_scan <head rev> <changed paths file> <ref>: fetches origin/main into <ref> and names each commit of it
# that the head lacks and that changes a path of the changed file. The return codes are check_main_movement's.
main_movement_scan() {
  local head=$1 changed=$2 ref=$3 error main_commit head_commit log line sha found=0
  local -A changed_paths=()
  if ! error=$(git fetch --quiet --no-tags --no-write-fetch-head origin "+refs/heads/main:$ref" 2>&1); then
    printf 'cannot fetch origin/main for the main-movement check: %s\n' "${error//$'\n'/ }" >&2
    return 2
  fi
  if ! main_commit=$(git rev-parse --verify --quiet "$ref^{commit}"); then
    printf 'cannot read the fetched origin/main for the main-movement check\n' >&2
    return 2
  fi
  if ! head_commit=$(git rev-parse --verify --quiet "$head^{commit}"); then
    printf 'missing object %s: the pull request head is not in this clone\n' "$head" >&2
    return 3
  fi
  # core.quotePath=false keeps a path of non-ASCII bytes as git wrote it, so it matches the pull request's own path
  # list, which GitHub serves unquoted; the default quotes such a path and the match would silently miss it.
  if ! log=$(git -c core.quotePath=false log --no-renames --diff-merges=first-parent --name-only \
    --format=$'\001%H' "$head_commit..$main_commit"); then
    printf 'cannot list the origin/main commits that the head %s lacks\n' "$head_commit" >&2
    return 2
  fi
  while IFS= read -r line; do
    if [[ -n $line ]]; then
      changed_paths["$line"]=1
    fi
  done < "$changed"
  while IFS= read -r line; do
    if [[ $line == $'\001'* ]]; then
      sha=${line:1}
    elif [[ -n $line && -n ${changed_paths["$line"]:-} ]]; then
      printf 'origin/main commit %s changes %s, which the pull request changes, and the head does not contain it\n' \
        "$sha" "$line" >&2
      found=1
    fi
  done <<<"$log"
  if (( found )); then
    return 1
  fi
  return 0
}

# main_movement_gate <pull request> <head rev> <changed paths file>: exit 77 on a refusal of check_main_movement, after
# a foreground call stops the live holder of the pull request (merge-turn.sh), so the holder's queue entry goes too;
# exit 2 when the check cannot run. It returns 0 when the merge may go on.
main_movement_gate() {
  local pr=$1 head=$2 changed=$3 status=0
  check_main_movement "$head" "$changed" || status=$?
  case $status in
    0) return 0 ;;
    1)
      if [[ -n ${IMPROVE_LAUNCH_DIR-} && -z ${merge_hold_dir-} ]]; then
        merge_turn_stop "$pr"
      fi
      printf 'PR %s: origin/main has a commit that the reviewed head %s lacks ' "$pr" "$head" >&2
      printf 'and that changes a file this pull request changes: rebase the pull request onto origin/main ' >&2
      printf 'and get a new review; nothing was merged.\n' >&2
      exit "$MAIN_MOVED_EXIT"
      ;;
    *)
      printf 'PR %s: the main-movement check could not run; nothing was merged.\n' "$pr" >&2
      exit 2
      ;;
  esac
}
