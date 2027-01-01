#!/usr/bin/env bash
# The one claim test: whether a round's diff adds a conflict with a live claim in the in-flight list.
#
#   dev/improve/claim-check.sh <head branch> <in-flight list>
#
# The diff is the head's change against origin/main, the round's base. For each claim on a path that the diff changes,
# the check runs two three-way merges of the claimant branch's tip on origin (git merge-tree --write-tree): the round's
# head with the tip, and origin/main with the tip. It compares the round's merge with origin/main's merge, so the claim
# judges the conflicts the round adds, not the ones the claimant already has with main:
#   - a claim refuses when the round's merge conflicts on a path that origin/main's merge leaves clean;
#   - a claim refuses when both merges conflict on the path and the round's conflict regions cannot be matched in file
#     order to regions in origin/main's merge: a new region, an additional copy, or a wider or changed one;
#   - otherwise the claim passes. Stderr names it as `claim passed:`, and when origin/main's merge also conflicts on the
#     path, it names the claim as stale against origin/main: its owner needs to rebase the claimant branch onto main.
# One claim refuses without a merge test: an uncommitted claim the list marks `local-only`, because no commit holds its
# work, so no merge can test it. A generated lock file, such as rust/Cargo.lock, takes the merge test like any other
# path, and a clean text merge keeps both sides' edits. For rust/Cargo.lock, this check does not judge whether the
# merged lock is consistent with the Rust manifests. The CI rust-test job runs `cargo nextest run --locked --profile ci`
# (.github/workflows/ci.yml:217). The landing gate waits for that run on the head before it queues the write, and a
# failure that the newest concluded main commit lacks refuses the head as `ci-failed`. The write then records the
# landed state without reading the checks again (rust/crates/runtime/tasks/src/land/head_gate.rs).
# A committed `local-only` claim, which the list gives a fourth field, the commit id, is merge-tested on that commit
# like an origin claim. The launch sent the objects origin lacks as `local-only/<commit>.pack` beside the list, and
# claim_local_tip imports them, after it fetches origin's heads, which the pack builds on.
# A claim also refuses, with its cause named, when a merge cannot be computed: the claimant ref cannot be read from
# origin and no merged pull request has its head (an origin claim), its pack is missing or does not carry its commit (a
# local-only claim), origin/main is unreadable when a merge needs it, or git fails. An unknown result never passes. An
# origin claim whose claimant ref cannot be read from origin is released, and passes as `claim released:`, when a pull
# request with that head reads MERGED, because its work has reached origin/main. A round head that this clone does not
# hold is no conflict: the check names it as `missing object <sha>` and returns 3, so a caller reports the missing
# object instead of a conflict.
#
# A claim the list marks absent-on-origin-main is skipped only while origin/main has no object at its path. When
# origin/main has the path, the marker is stale: the claim is judged like any other, with the merge test, the local-only
# pack and the refusal of uncommitted work, and stderr names the stale marker. An unreadable origin/main refuses that
# claim with its cause named, because the marker cannot be judged without it.
#
# Sourced, the file defines check_inflight_claims, which pr-create and pr-merge run in github-post.sh, so every claim
# check shares this one test. Executed, it runs the same check on one head branch and exits 0 when it passes, 2 when
# it refuses.

# The round's repository and the pull request reads, which claim_merged_pull uses. Both files only define.
source "$(dirname -- "${BASH_SOURCE[0]}")/github-repo.sh"
source "$(dirname -- "${BASH_SOURCE[0]}")/github-read.sh"
source "$(dirname -- "${BASH_SOURCE[0]}")/git-remote.sh"

# index-pack writes its pack under the .git of the directory it runs in, and merge-tree and grep read and print
# paths relative to the caller's directory, so the git calls that name a path run at the clone's top.

# one_line <text>: print the text on one line, so a git error names its cause within one refusal line.
one_line() {
  printf '%s\n' "${1//$'\n'/ }"
}

# claim_tip <branch>: fetch the claimant branch from origin into the ref this check owns, and print its commit. A branch
# that origin cannot provide prints its cause and returns 1. The fetch names the URL's remote, not FETCH_HEAD, and
# writes only refs/improve/claims/, so no other reader's ref moves.
claim_tip() {
  local branch=$1 error tip
  if ! error=$(git_read fetch --quiet --no-tags --no-write-fetch-head origin \
    "+refs/heads/$branch:refs/improve/claims/$branch" 2>&1); then
    printf 'cannot read the claimant ref %s from origin: %s\n' "$branch" "$(one_line "$error")"
    return 1
  fi
  if ! tip=$(git rev-parse --verify --quiet "refs/improve/claims/$branch^{commit}"); then
    printf 'cannot read the commit of the claimant ref %s after the fetch\n' "$branch"
    return 1
  fi
  printf '%s\n' "$tip"
}

# claim_merged_pull <in-flight list> <branch>: print the number of a merged pull request whose head is the claimant
# branch, read from GitHub at check time, and return 0. The repository is the round's fact in the list's directory.
# A branch that no merged pull request has, or a read that fails, prints its cause and returns 1: a read that fails
# never reads as no merge.
claim_merged_pull() {
  local list=$1 branch=$2 repository_file gh_repository numbers
  repository_file="$(dirname -- "$list")/repository"
  if ! read_round_repository "$repository_file"; then
    printf 'cannot read the round repository from %s\n' "$repository_file"
    return 1
  fi
  if ! numbers=$(pull_list_merged "$gh_repository" "$branch" 2>&1); then
    printf 'cannot read the pull requests with head %s on GitHub: %s\n' "$branch" "$(one_line "$numbers")"
    return 1
  fi
  # The newest merged pull request's number: the first field of the first line.
  numbers=${numbers%%[$'\t\n']*}
  if [[ -z $numbers ]]; then
    printf 'no merged pull request has head %s\n' "$branch"
    return 1
  fi
  if [[ ! $numbers =~ ^[0-9]+$ ]]; then
    printf 'cannot read the pull requests with head %s on GitHub: %s\n' "$branch" "$(one_line "$numbers")"
    return 1
  fi
  printf '%s\n' "$numbers"
}

# claim_released_line <path> <branch> <pull request>: name on stderr a claim released because its claimant ref cannot be
# read from origin and its pull request reads MERGED, so its work has reached origin/main.
claim_released_line() {
  printf 'claim released: path %s, claimed by %s: its claimant ref cannot be read from origin, and pull request #%s ' \
    "$1" "$2" "$3" >&2
  printf 'with that head reads MERGED, so its work has reached origin/main\n' >&2
}

# claim_local_tip <list dir> <branch> <tip>: make a local-only claimant's commit readable in this clone, and print it.
# The launch wrote the objects that origin lacks of the commit as local-only/<tip>.pack beside the list
# (dev/improve/inflight-files.sh). The pack builds on origin's commits, so the clone first fetches every origin head
# into the refs this check owns; the pack then imports, and the commit must read after it. A missing pack, a failed
# fetch or import, or a commit the pack does not hold prints its cause and returns 1.
claim_local_tip() {
  local dir=$1 branch=$2 tip=$3 pack error
  if [[ ! $tip =~ ^[0-9a-f]{40}([0-9a-f]{24})?$ ]]; then
    printf 'the in-flight list names no commit id for %s: %s\n' "$branch" "$tip"
    return 1
  fi
  pack="$dir/local-only/$tip.pack"
  if [[ ! -r $pack ]]; then
    printf 'the objects of claimant commit %s did not arrive: no pack %s\n' "$tip" "$pack"
    return 1
  fi
  if ! error=$(git_read fetch --quiet --no-tags --no-write-fetch-head --prune origin \
    '+refs/heads/*:refs/improve/origin-heads/*' 2>&1); then
    printf 'cannot read the heads of origin for claimant commit %s: %s\n' "$tip" "$(one_line "$error")"
    return 1
  fi
  if ! error=$(git -C "$(git rev-parse --show-toplevel)" index-pack --stdin < "$pack" 2>&1 >/dev/null); then
    printf 'cannot read the pack %s of claimant commit %s: %s\n' "$pack" "$tip" "$(one_line "$error")"
    return 1
  fi
  if ! git cat-file -e "$tip^{commit}" 2>/dev/null; then
    printf 'the pack %s does not carry claimant commit %s\n' "$pack" "$tip"
    return 1
  fi
  printf '%s\n' "$tip"
}

# claim_marker_has <marker field> <token>: return 0 when the list's third field names the token. The field holds one
# token or two, joined by a comma: absent-on-origin-main, local-only, or absent-on-origin-main,local-only.
claim_marker_has() {
  [[ ,$1, == *",$2,"* ]]
}

# claim_main_presence <path>: print `present` when origin/main has an object at the path and `absent` when it has none,
# and return 0. An unreadable origin/main prints its cause and returns 1, so a marker is never judged on a guess.
claim_main_presence() {
  local path=$1 main_commit
  if ! main_commit=$(git rev-parse --verify --quiet "origin/main^{commit}"); then
    printf 'cannot read origin/main, the round base, to judge the absent-on-origin-main marker\n'
    return 1
  fi
  if git rev-parse --verify --quiet "$main_commit:$path" >/dev/null; then
    printf 'present\n'
  else
    printf 'absent\n'
  fi
}

# claim_commit <list> <branch> <marker> <local tip>: print the commit that a claim's merges run on, and return 1 with
# its cause when this clone cannot read it. A local-only claim reads the commit its list entry names; any other claim
# reads its branch's tip on origin.
claim_commit() {
  if claim_marker_has "$3" local-only; then
    claim_local_tip "$(dirname -- "$1")" "$2" "$4"
  else
    claim_tip "$2"
  fi
}

# claim_merge <ours commit> <theirs commit>: print the three-way merge's tree id on the first line, then the paths that
# the merge conflicts on, one per line, and return 0. A clean merge prints only its tree. The conflict style is pinned
# to the default, so a reader's merge.conflictStyle cannot add a base section to a region's text. A merge that git
# cannot compute prints its cause and returns 1. git merge-tree exits 1 both for a conflict and for an error, so exit 1
# reads as a conflict only when it prints a commit id followed by the conflicted paths.
claim_merge() {
  local ours=$1 theirs=$2 listing status
  local -a lines=()
  if listing=$(git -C "$(git rev-parse --show-toplevel)" -c merge.conflictStyle=merge merge-tree --write-tree \
    --name-only --no-messages "$ours" "$theirs" 2>&1); then
    status=0
  else
    status=$?
  fi
  mapfile -t lines <<<"$listing"
  if [[ ${lines[0]} =~ ^[0-9a-f]{40}([0-9a-f]{24})?$ ]] &&
    (( status == 0 || (status == 1 && ${#lines[@]} > 1) )); then
    printf '%s\n' "${lines[@]}"
    return 0
  fi
  printf 'git merge-tree exited %s: %s\n' "$status" "$(one_line "$listing")"
  return 1
}

# claim_merge_tree <merge output>: print the tree id that claim_merge printed first.
claim_merge_tree() {
  head -n 1 <<<"$1"
}

# claim_conflicts_on <merge output> <path>: return 0 when the path is one of the paths that claim_merge's output lists
# as conflicted. The first line is the tree id, so it is left out of the search.
claim_conflicts_on() {
  grep -qxF -- "$2" < <(tail -n +2 <<<"$1")
}

# claim_regions <merge tree> <path>: print one line per conflict region of the path in the merged tree, and return 0. A
# region's line is the git blob id of its text: the head side's lines, the separator and the claimant side's lines, each
# with its newline. The marker lines' labels stay out of the text, because a label names the merged commit, and the two
# merges name different commits. A path whose merged content has no conflict markers, such as a binary file or a
# modify-delete conflict, prints the blob id of the whole path, so its text is compared whole, or `absent` when the
# tree has no such path. A git failure prints its cause and returns 1.
claim_regions() {
  local tree=$1 path=$2 blob content line text=
  local inside=0 grep_status=0
  if ! blob=$(git rev-parse --verify --quiet "$tree:$path"); then
    printf 'absent\n'
    return 0
  fi
  git -C "$(git rev-parse --show-toplevel)" grep -q -e '^<<<<<<< ' "$tree" -- "$path" || grep_status=$?
  if (( grep_status == 1 )); then
    printf '%s\n' "$blob"
    return 0
  fi
  if (( grep_status != 0 )); then
    printf 'git grep exited %s on %s in %s\n' "$grep_status" "$path" "$tree"
    return 1
  fi
  if ! content=$(git cat-file blob "$blob"); then
    printf 'cannot read the merged blob %s of %s\n' "$blob" "$path"
    return 1
  fi
  while IFS= read -r line; do
    if [[ $line == '<<<<<<< '* ]]; then
      inside=1
      text=
    elif (( inside )) && [[ $line == '>>>>>>> '* ]]; then
      if ! printf '%s' "$text" | git hash-object --stdin; then
        printf 'cannot hash a conflict region of %s\n' "$path"
        return 1
      fi
      inside=0
    elif (( inside )); then
      text+="$line"$'\n'
    fi
  done <<<"$content"
}

# claim_adds_region <round tree> <main tree> <path>: return 0 when the round's merged path has a conflict region that
# origin/main's merged path does not have, including an additional copy of an existing region, and 1 when the round's
# regions form an ordered subset of origin/main's. A git failure prints its cause and returns 2.
claim_adds_region() {
  local round_tree=$1 main_tree=$2 path=$3 round_regions main_regions region main_index=0 found
  local -a main_region_list=()
  if ! round_regions=$(claim_regions "$round_tree" "$path"); then
    printf '%s\n' "$round_regions"
    return 2
  fi
  if ! main_regions=$(claim_regions "$main_tree" "$path"); then
    printf '%s\n' "$main_regions"
    return 2
  fi
  if [[ -z $round_regions || -z $main_regions ]]; then
    printf 'cannot find a conflict region for %s in one of the merged trees\n' "$path"
    return 2
  fi
  mapfile -t main_region_list <<<"$main_regions"
  while IFS= read -r region; do
    found=0
    while (( main_index < ${#main_region_list[@]} )); do
      if [[ ${main_region_list[main_index]} == "$region" ]]; then
        main_index=$((main_index + 1))
        found=1
        break
      fi
      main_index=$((main_index + 1))
    done
    if (( !found )); then
      return 0
    fi
  done <<<"$round_regions"
  return 1
}

# claim_stale_line <path> <claimant>: name on stderr a passing claim whose merge with origin/main conflicts on the path.
# The claimant conflicts with main whatever the round changes, so its owner needs to rebase the claimant branch onto main.
claim_stale_line() {
  printf 'claim passed: path %s, claimed by %s: stale against origin/main, so its owner needs to rebase: ' "$1" "$2" >&2
  printf 'its merge with origin/main conflicts on the path, and the round adds no conflict\n' >&2
}

# claim_stale_marker_line <path> <claimant>: name on stderr a claim whose absent-on-origin-main marker is stale, because
# origin/main has the path now. The claim is then tested like any other claim.
claim_stale_marker_line() {
  printf 'claim marker stale: path %s, claimed by %s: the list marks the path absent-on-origin-main, ' "$1" "$2" >&2
  printf 'but origin/main has the path, so the claim is tested like any other\n' >&2
}

# check_claimed_path <round merge> <main merge> <path> <claimant>: name on stderr the verdict on one claimed path, and
# return 0 when the claim passes or 1 when it refuses. The claim refuses when the round's merge conflicts on the path
# and origin/main's merge does not, or when both conflict and the round's merge has a conflict region that origin/main's
# merge does not have. A passing claim that origin/main's merge also conflicts on is named stale.
check_claimed_path() {
  local round_out=$1 main_out=$2 path=$3 branch=$4 region_out region_status=0
  if ! claim_conflicts_on "$round_out" "$path"; then
    if claim_conflicts_on "$main_out" "$path"; then
      claim_stale_line "$path" "$branch"
    else
      printf 'claim passed: path %s, claimed by %s: the merge with the round is clean\n' "$path" "$branch" >&2
    fi
    return 0
  fi
  if ! claim_conflicts_on "$main_out" "$path"; then
    printf 'claimed path %s, claimed by %s: the merge conflicts with its change, and the merge with origin/main ' \
      "$path" "$branch" >&2
    printf 'does not\n' >&2
    return 1
  fi
  region_out=$(claim_adds_region "$(claim_merge_tree "$round_out")" "$(claim_merge_tree "$main_out")" "$path") ||
    region_status=$?
  case $region_status in
    0)
      printf 'claimed path %s, claimed by %s: the merge conflicts with its change in a region that the merge with ' \
        "$path" "$branch" >&2
      printf 'origin/main does not have\n' >&2
      return 1
      ;;
    1)
      claim_stale_line "$path" "$branch"
      return 0
      ;;
    *)
      printf 'claimed path %s, claimed by %s: cannot compare its conflicts with origin/main: %s\n' \
        "$path" "$branch" "$(one_line "$region_out")" >&2
      return 1
      ;;
  esac
}

# check_inflight_claims <changed paths file> <head branch> <head rev> <in-flight list>: return 1 after naming on stderr
# each claim that refuses the diff, and return 0 after naming each claim that passes. The head rev is the round's head
# as this clone reads it, and origin/main is the round's base. The head branch never refuses itself, and a claim the
# list marks absent-on-origin-main refuses nothing while origin/main has no object at its path; once origin/main has the
# path, the claim is judged like any other (the file's header). A claim merges its commit on origin, or for a local-only
# claim with a fourth field, the commit that claim_local_tip reads from the pack beside the list; an uncommitted
# local-only claim refuses. An unreadable list or origin/main needed for a claim merge refuses with its cause named
# (1), and so does an
# unknown merge. A head rev whose commit this clone lacks returns 3 after naming `missing object <head rev>`, and no
# claim is judged: the check reads the head from this clone and fetches nothing, so the merge entry fetches the pull
# request's head before it runs.
check_inflight_claims() {
  local changed=$1 head=$2 head_rev=$3 list=$4
  local -A changed_paths=() merged=() merge_error=() released=() round_out=() main_out=()
  local path claimed branch marker local_tip key head_commit main_commit= main_error= tip pull_out presence found=0
  if [[ ! -r $list ]]; then
    printf 'cannot read the in-flight list %s\n' "$list" >&2
    return 1
  fi
  if ! head_commit=$(git rev-parse --verify --quiet "$head_rev^{commit}"); then
    printf 'missing object %s: the round head is not in this clone\n' "$head_rev" >&2
    return 3
  fi
  while IFS= read -r path; do
    if [[ -n $path ]]; then
      changed_paths["$path"]=1
    fi
  done < "$changed"
  while IFS=$'\t' read -r claimed branch marker local_tip; do
    if [[ -z $claimed || -z ${changed_paths["$claimed"]:-} ]]; then
      continue
    fi
    if [[ $branch == "$head" ]]; then
      continue
    fi
    if claim_marker_has "$marker" absent-on-origin-main; then
      if ! presence=$(claim_main_presence "$claimed"); then
        printf 'claimed path %s, claimed by %s: cannot judge its absent-on-origin-main marker: %s\n' \
          "$claimed" "$branch" "$(one_line "$presence")" >&2
        found=1
        continue
      fi
      if [[ $presence == absent ]]; then
        continue
      fi
      claim_stale_marker_line "$claimed" "$branch"
    fi
    if claim_marker_has "$marker" local-only && [[ -z $local_tip ]]; then
      printf 'claimed path %s, claimed by %s: its work is not on origin, so no merge can test it\n' \
        "$claimed" "$branch" >&2
      found=1
      continue
    fi
    key="$branch"$'\t'"$local_tip"
    if [[ -z ${merged["$key"]:-} ]]; then
      merged["$key"]=1
      if ! tip=$(claim_commit "$list" "$branch" "$marker" "$local_tip"); then
        if claim_marker_has "$marker" local-only; then
          merge_error["$key"]=$tip
        elif pull_out=$(claim_merged_pull "$list" "$branch"); then
          released["$key"]=$pull_out
        else
          merge_error["$key"]="$tip; $pull_out"
        fi
      else
        if [[ -z $main_commit && -z $main_error ]] &&
          ! main_commit=$(git rev-parse --verify --quiet "origin/main^{commit}"); then
          main_error='cannot read origin/main, the round base, for the claim check'
        fi
        if [[ -n $main_error ]]; then
          merge_error["$key"]=$main_error
        elif ! round_out["$key"]=$(claim_merge "$head_commit" "$tip"); then
          merge_error["$key"]=${round_out["$key"]}
        elif ! main_out["$key"]=$(claim_merge "$main_commit" "$tip"); then
          merge_error["$key"]=${main_out["$key"]}
        fi
      fi
    fi
    if [[ -n ${merge_error["$key"]:-} ]]; then
      printf 'claimed path %s, claimed by %s: cannot compute its merge: %s\n' \
        "$claimed" "$branch" "${merge_error["$key"]}" >&2
      found=1
    elif [[ -n ${released["$key"]:-} ]]; then
      claim_released_line "$claimed" "$branch" "${released["$key"]}"
    elif ! check_claimed_path "${round_out["$key"]}" "${main_out["$key"]}" "$claimed" "$branch"; then
      found=1
    fi
  done < "$list"
  [[ $found -eq 0 ]]
}

# Executed, the file runs the check on one head branch against origin/main.
if [[ ${BASH_SOURCE[0]} == "$0" ]]; then
  set -euo pipefail
  if [[ $# -ne 2 ]]; then
    printf 'usage: %s <head branch> <in-flight list>\n' "${BASH_SOURCE[0]}" >&2
    exit 2
  fi
  tmp_dir=$(mktemp -d)
  trap 'rm -rf -- "$tmp_dir"' EXIT
  if ! git diff --name-only "origin/main...$1" > "$tmp_dir/changed"; then
    printf 'cannot read the changed paths of %s against origin/main\n' "$1" >&2
    exit 2
  fi
  check_inflight_claims "$tmp_dir/changed" "$1" "$1" "$2" || exit 2
fi
