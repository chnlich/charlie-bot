#!/usr/bin/env bash
# The main-movement gate of pr-merge. A merge pins the reviewed head, so the combination that reaches origin/main is
# the head plus whatever origin/main holds that the head lacks. A commit of that kind that changes a file the pull
# request also changes was never reviewed with the head, so pr-merge refuses the merge when such a commit exists.
# github-post.sh runs the gate at two points: on every pr-merge call before any wait, which a rerun after exit 76
# repeats, and right before the merge request, after the landing queue's turn, because the wait may last longer than
# origin/main takes to move.
#
# Sourced: the file defines check_main_movement, main_movement_gate and check_freshness_rebase_needed, and runs
# nothing when sourced. Exit 77 is the gate's refusal: nothing was merged, and the round rebases the pull request
# onto origin/main and gets a new review.
#
# check_freshness_rebase_needed is the conditional freshness check of the improve round's landing protocol
# (dev/improve/landing.md Step 6, run through dev/improve/freshness-check.sh): it fetches origin/main into a ref of its
# own, leaving origin/main and FETCH_HEAD where they are, and returns 0 when the rebase onto origin/main may be
# skipped, 1 when the rebase is required, and 2 when the check cannot safely decide. The rebase is required when
# origin/main moved into a path the head changes, into a shared build or test path, or into a change that conflicts
# with the head.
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
source "$(dirname -- "${BASH_SOURCE[0]}")/git-remote.sh"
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
  if ! error=$(git_read fetch --quiet --no-tags --no-write-fetch-head origin "+refs/heads/main:$ref" 2>&1); then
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

# check_freshness_rebase_needed [head rev]: see the header. The fetched ref is deleted on every return.
check_freshness_rebase_needed() {
  local head=${1-HEAD} status=0
  local ref="refs/improve/freshness-main/$$" error
  freshness_rebase_scan "$head" "$ref" || status=$?
  if ! error=$(git update-ref -d "$ref" 2>&1); then
    printf 'cannot remove the freshness-check ref %s: %s\n' "$ref" "${error//$'\n'/ }" >&2
    return 2
  fi
  return "$status"
}

# freshness_rebase_scan <head rev> <ref>: fetches origin/main into <ref> and applies the freshness decision. The
# return codes are check_freshness_rebase_needed's.
freshness_rebase_scan() {
  local head=$1 ref=$2 error main_commit head_commit merge_base merge_out first_line
  local merge_status=0 ancestor_status=0 sha line shared
  local pr_list main_log rest
  local -A pr_paths=()
  # --refmap= stops git from also moving refs/remotes/origin/main, which the configured refspec would do.
  if ! error=$(git_read fetch --quiet --no-tags --no-write-fetch-head --refmap= origin "+refs/heads/main:$ref" 2>&1); then
    printf 'cannot fetch origin/main for the freshness check: %s\n' "${error//$'\n'/ }" >&2
    return 2
  fi
  if ! main_commit=$(git rev-parse --verify --quiet "$ref^{commit}"); then
    printf 'cannot read the fetched origin/main for the freshness check\n' >&2
    return 2
  fi
  if ! head_commit=$(git rev-parse --verify --quiet "$head^{commit}"); then
    printf 'missing object %s: the head is not in this clone\n' "$head" >&2
    return 2
  fi
  git merge-base --is-ancestor "$main_commit" "$head_commit" || ancestor_status=$?
  case $ancestor_status in
    0)
      printf 'freshness check: origin/main %s is already in the head %s; the rebase is skipped\n' \
        "$main_commit" "$head_commit" >&2
      return 0
      ;;
    1) ;;
    *)
      printf 'cannot compare origin/main %s with the head %s\n' "$main_commit" "$head_commit" >&2
      return 2
      ;;
  esac
  # merge-tree exits 1 for a conflict and can exit 1 for an invocation error too, so the tree id that opens its
  # output, present only when the merge ran, is what tells a conflict from a failed call.
  merge_status=0
  merge_out=$(git merge-tree --write-tree --name-only --no-messages \
    "$main_commit" "$head_commit" 2>&1) || merge_status=$?
  first_line=${merge_out%%$'\n'*}
  if [[ ! $first_line =~ ^[0-9a-f]{40,64}$ ]]; then
    printf 'the merge dry run of origin/main %s into the head %s failed: %s\n' \
      "$main_commit" "$head_commit" "${merge_out//$'\n'/ }" >&2
    return 2
  fi
  if (( merge_status == 1 )); then
    rest=${merge_out#*$'\n'}
    while IFS= read -r line; do
      if [[ -n $line ]]; then
        printf 'origin/main %s and the head %s conflict on %s\n' "$main_commit" "$head_commit" "$line" >&2
      fi
    done <<<"$rest"
    return 1
  elif (( merge_status != 0 )); then
    printf 'the merge dry run of origin/main %s into the head %s exited %s: %s\n' \
      "$main_commit" "$head_commit" "$merge_status" "${merge_out//$'\n'/ }" >&2
    return 2
  fi
  if ! merge_base=$(git merge-base "$head_commit" "$main_commit"); then
    printf 'cannot find the merge base of the head %s and origin/main %s\n' "$head_commit" "$main_commit" >&2
    return 2
  fi
  # core.quotePath=false keeps a path of non-ASCII bytes as git wrote it, so it matches literally across the two
  # path lists; the default quotes such a path and the match would silently miss it.
  if ! pr_list=$(git -c core.quotePath=false diff --name-only --no-renames "$merge_base..$head_commit"); then
    printf 'cannot list the paths the head %s changes\n' "$head_commit" >&2
    return 2
  fi
  while IFS= read -r line; do
    if [[ -n $line ]]; then
      pr_paths["$line"]=1
    fi
  done <<<"$pr_list"
  if ! main_log=$(git -c core.quotePath=false log --no-renames --diff-merges=first-parent --name-only \
    --format=$'\001%H' "$head_commit..$main_commit"); then
    printf 'cannot list the origin/main commits that the head %s lacks\n' "$head_commit" >&2
    return 2
  fi
  sha=
  while IFS= read -r line; do
    if [[ $line == $'\001'* ]]; then
      sha=${line:1}
    elif [[ -n $line && -n ${pr_paths["$line"]:-} ]]; then
      printf 'origin/main commit %s changes %s, which the pull request changes, and the head does not contain it\n' \
        "$sha" "$line" >&2
      return 1
    fi
  done <<<"$main_log"
  sha=
  while IFS= read -r line; do
    if [[ $line == $'\001'* ]]; then
      sha=${line:1}
    elif [[ -n $line ]]; then
      if shared=$(freshness_shared_class "$line"); then
        printf 'origin/main commit %s changes %s (%s), a shared build or test path\n' \
          "$sha" "$line" "$shared" >&2
        return 1
      fi
    fi
  done <<<"$main_log"
  printf 'freshness check: origin/main %s changes no path the head %s changes and no shared build or test path; ' \
    "$main_commit" "$head_commit" >&2
  printf 'the rebase is skipped\n' >&2
  return 0
}

# freshness_shared_class <path>: prints the shared class of a build or test path that a freshness rebase must cover
# and returns 0; returns 1 for every other path. The shared paths are Cargo.toml and Cargo.lock at any depth,
# anything under .github/ or dev/improve/, and any path with a component named fixture, fixtures, testdata,
# test-data, snapshot or snapshots.
freshness_shared_class() {
  local path=$1
  case ${path##*/} in
    Cargo.toml|Cargo.lock) printf 'cargo manifest or lock\n'; return 0 ;;
  esac
  case $path in
    .github/*) printf 'GitHub workflow path\n'; return 0 ;;
    dev/improve/*) printf 'improve kit path\n'; return 0 ;;
  esac
  case "/$path/" in
    */fixture/*|*/fixtures/*|*/testdata/*|*/test-data/*|*/snapshot/*|*/snapshots/*)
      printf 'test data path\n'
      return 0
      ;;
  esac
  return 1
}
