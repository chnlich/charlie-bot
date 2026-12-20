#!/usr/bin/env bash
# List the files that other live work claims.
#
#   dev/improve/inflight-files.sh <own branch prefix>
#
# Print one `path<TAB>branch` line per claimed path: open pull request files, and the committed and uncommitted paths
# of each worktree branch with a live claimant. The third field names the claim's state as a comma-separated list of
# tokens: `absent-on-origin-main` when origin/main has no object at the path, and `local-only` when origin does not
# carry the claimant's work. Uncommitted work is local-only and has no commit to send, so its claim keeps the third
# field and the claim check refuses it. A committed path of a branch whose origin copy does not contain the commit this
# checkout holds is local-only and carries a fourth field, that commit's id; the objects that origin lacks of the commit
# are written to INFLIGHT_LOCAL_ONLY_DIR as <commit>.pack, so the claim check can merge-test the commit on the improve
# host (dev/improve/claim-check.sh). Both tokens stay on a claim of an absent path, so the claim check judges that claim
# like any other once origin/main has the path.
#
# The branch is the one that carries the path: uncommitted work prints with the branch of its dirty worktree, a path
# that an unmerged commit changes prints with that commit's branch, and an open pull request's files print with its
# head branch. A path whose only branch commits are patch-equivalent on main prints nothing, so a squash-landed path,
# or a rebased one whose patch main carries, is not listed as live work.
#
# A worktree keeps its committed and uncommitted paths claimed by the first of these rules that holds:
#   - an open pull request for its branch;
#   - an open owning task. The owner is the task whose run record names the worktree. The worktree's directory name
#     ends with the tag of the run that created it (`charliebot-task-<number>-<8 hex>`), so only the run records under
#     `data/runs/` whose directory names start with that tag are read, and only under the sessions that the task tree
#     lists as open (dev/improve/inflight-owners.sh, dev/improve/open-tasks.sh). The task store's event history, not a
#     run's end, decides whether the task is open;
#   - no task names the worktree and it has no tag, and the newest of its commits ahead of
#     origin/main and of its changed, uncommitted or untracked paths is within NO_RECORD_CLAIM_DAYS. No process check
#     applies to such a worktree. Stderr names each worktree that claims nothing by this rule, with its newest time;
#   - a closed owning task, or a tagged worktree that no open task's run names: the worktree claims while a process runs
#     in it. No process means no claim, whether or
#     not its branch landed.
# A worktree that no rule above keeps claims no path. A condition that cannot be read stops the script with an error
# naming the condition, with one bounded exception: a registered path with no git-defined uncommitted state skips its
# dirty-path scan and its dirty-mtime read, while the branch's committed paths are still judged under the rules above.
# A path that is absent or is no directory is skipped silently, as before. A directory with no .git entry is skipped
# with one stderr notice naming the worktree, the branch and the reason, and so is a directory that vanishes between the
# listing and the read, once a re-check confirms that the directory or its .git entry is absent. A .git entry that
# exists, malformed or unreadable, and a path whose absence cannot be proven because an unsearchable directory hides it,
# keep the fail-closed rule.
#
# A local branch whose head has a merged pull request claims no committed path, unless a commit of the branch is later
# than that merge (the earliest merge, when the head has several). Squash-landed work never becomes an ancestor of
# origin/main, so the ancestor count alone would keep such a branch claimed forever. The dropped branch prints one
# stderr notice that names the branch, the pull request and the merge time. An open pull request on the head keeps the
# branch claimed through its files, and the worktree's uncommitted paths keep the worktree's own rule. A gh failure
# stops the script.
#
# A ready pull request claims its files at any age. A draft claims its files while its last update is within
# NO_RECORD_CLAIM_DAYS. An older draft is skipped: it claims no file, it is not an open pull request for the rules
# above, and its files cost no request. Stderr names it with its number, branch and last update. A worktree of an open
# task keeps its committed paths even when its head has such a skipped draft.
#
# A branch whose name starts with the own prefix is skipped, because its work belongs to the caller.
#
# Sourced, the file defines the same claimant and path functions the improve runner uses for its clone scan. The runner
# reads origin once with read_round_origin and sets USE_ROUND_ORIGIN_SNAPSHOT=1, so each branch is compared with that
# snapshot and the scan makes no network call per clone. Executed, it prints the list and asks origin for each branch.
# A sourced caller must set INFLIGHT_LOCAL_ONLY_DIR before a local-only commit is read. An executed run with it unset
# keeps its packs in a temporary directory that it removes at exit, because a standalone run prints the list and
# nothing reads the packs.
#
# The branch state is read only after origin/main is fetched, because a stale origin/main would make merge bases stale.
# The launches that read this list start in a burst beside the other launches, whose runners and workers fetch this
# checkout's refs/remotes/origin/main too: fetching into that shared ref, or into FETCH_HEAD, races their ref locks.
# This script therefore fetches into the ref its own prefix owns and compares every branch against that ref, and the
# clones' refs/remotes/origin/main stay with their owners. Otherwise the script only reads: it writes no branch,
# worktree or pull request.
set -euo pipefail
# The GitHub origin parser, shared with the round's posting script (github-repo.sh beside this file in the kit and in
# the launch payload).
source "$(dirname "${BASH_SOURCE[0]}")/github-repo.sh"
# The task owners of each worktree: the lookup that resolves a candidate worktree to its owning task, and the runner's
# clone scan calls it through this file.
source "$(dirname "${BASH_SOURCE[0]}")/inflight-owners.sh"
# The parallel path of the list's reads, behind IMPROVE_LAUNCH_PARALLEL (launch-parallel.sh).
source "$(dirname "${BASH_SOURCE[0]}")/launch-parallel.sh"

# The window, in days, of two rules: a worktree that no task names keeps its claim through a commit ahead of
# origin/main or a changed path within it, and a draft pull request whose last update is older than it claims no file.
readonly NO_RECORD_CLAIM_DAYS=7

# The patch ids of main's commits, shared by every branch this run classifies. Reading them once
# per run keeps one pass over main's history instead of one per branch.
declare -A main_patch_ids=()

# Read the patch ids of main's commits since base into the shared map. `git patch-id` prints
# `<id> <commit>` per patch; the ids alone decide equivalence.
read_main_patch_ids() {
  local root=$1
  local base=$2
  local ref=$3
  local ids id commit
  if ! ids=$(git -C "$root" log --no-merges -p --format=%H "$base..$ref" | git patch-id --stable); then
    printf 'cannot read the patch ids of %s in %s\n' "$ref" "$root" >&2
    exit 1
  fi
  main_patch_ids=()
  while read -r id commit; do
    [[ -n $id ]] || continue
    main_patch_ids["$id"]=1
  done <<<"$ids"
}

# The token of a claim whose path origin/main has no object at. A claim without it names a path origin/main has.
readonly ABSENT_ON_MAIN_FIELD=absent-on-origin-main

# The token of a claim whose work origin does not carry: uncommitted work (no fourth field), or a committed path of a
# branch whose origin copy lacks the commit this checkout holds (a fourth field, that commit's id).
# dev/improve/claim-check.sh reads both forms.
readonly LOCAL_ONLY_FIELD=local-only

# bundle_local_tip <root> <tip>: write the objects that origin lacks of one local-only commit into
# INFLIGHT_LOCAL_ONLY_DIR as <tip>.pack, unless that directory already holds the pack. The pack holds what the commit
# reaches and origin does not: origin/main and the branch's origin head (branch_origin_tip, absent when origin has no
# such branch) are its boundary. The claim check fetches every origin head before it imports the pack, so the boundary
# is present on the improve host. The clone's remote-tracking refs are no boundary: a force-push leaves them stale. An
# empty pack is valid. A missing directory or a git failure stops the script.
bundle_local_tip() {
  local root=$1
  local tip=$2
  local pack
  local -a boundary=("$main_ref")
  if [[ -z ${INFLIGHT_LOCAL_ONLY_DIR:-} ]]; then
    printf 'cannot write the objects of local-only commit %s: INFLIGHT_LOCAL_ONLY_DIR is unset\n' "$tip" >&2
    exit 1
  fi
  pack="$INFLIGHT_LOCAL_ONLY_DIR/$tip.pack"
  if [[ -e $pack ]]; then
    return 0
  fi
  if [[ -n $branch_origin_tip ]]; then
    boundary+=("$branch_origin_tip")
  fi
  if ! git -C "$root" rev-list --objects "$tip" --not "${boundary[@]}" \
    | git -C "$root" pack-objects --quiet --stdout > "$pack.tmp"; then
    rm -f -- "$pack.tmp"
    printf 'cannot write the objects of local-only commit %s in %s\n' "$tip" "$root" >&2
    exit 1
  fi
  mv -- "$pack.tmp" "$pack"
}

# Print one claim as `path<TAB>branch`, with the third field's tokens: absent-on-origin-main when origin/main has no
# object at the path, and local-only when the claim's work origin does not carry (local_only=yes). A local-only claim
# that names its commit (tip) has that commit's pack written, and the commit prints as a fourth field. The lookup
# runs in the
# repository at root, any checkout of it, because main_ref lives in the refs that all checkouts share. An unreadable
# repository stops the script. A missing path is no error: git answers it with the object name and `missing`.
print_claim() {
  local root=$1
  local path=$2
  local branch=$3
  local local_only=${4:-no}
  local tip=${5:-}
  local answer field=
  if ! answer=$(git -C "$root" cat-file --batch-check='%(objecttype)' <<<"$main_ref:$path"); then
    printf 'cannot read %s:%s in %s\n' "$main_ref" "$path" "$root" >&2
    exit 1
  fi
  if [[ $answer == "$main_ref:$path missing" ]]; then
    field=$ABSENT_ON_MAIN_FIELD
  fi
  if [[ $local_only == yes ]]; then
    field=${field:+$field,}$LOCAL_ONLY_FIELD
    if [[ -n $tip ]]; then
      bundle_local_tip "$root" "$tip"
      printf '%s\t%s\t%s\t%s\n' "$path" "$branch" "$field" "$tip"
      return 0
    fi
  fi
  if [[ -n $field ]]; then
    printf '%s\t%s\t%s\n' "$path" "$branch" "$field"
  else
    printf '%s\t%s\n' "$path" "$branch"
  fi
}

# other_direction_clones <home> <direction> <runner clone>: print the clone of each other direction under <home>/improve,
# one path per line. The runner's own clone and the round's own direction are skipped, and a clone path that is not a
# directory is skipped.
other_direction_clones() {
  local home=$1
  local direction=$2
  local runner_clone=$3
  local clone other
  for clone in "$home"/improve/*/charlie-bot; do
    [[ -d $clone ]] || continue
    [[ $clone == "$runner_clone" ]] && continue
    other=$(basename -- "$(dirname -- "$clone")")
    [[ $other == "$direction" ]] && continue
    printf '%s\n' "$clone"
  done
}

# read_round_origin <repo> <origin> <ref prefix> <clone>...: read origin once for one round, and keep the read in <repo>
# under <ref prefix>. origin/main goes to <ref prefix>/main. Each branch that a clone has checked out, and that origin
# has, goes to <ref prefix>/heads/<branch>, and round_origin_heads maps each such branch to its tip. A clone with a
# detached HEAD names no branch. One ls-remote lists origin's heads and one fetch brings the refs, so the read makes two
# network calls however many clones and branches it serves. The fetch names the URL, so no remote-tracking ref moves.
# A branch that origin has but no clone checks out reads as absent, and branch_local_only reads only checked-out
# branches. A failed read or fetch stops the script with git's error. The refs stay until drop_round_origin removes them.
round_origin_repo=
round_origin_prefix=
declare -A round_origin_heads=()
read_round_origin() {
  local repo=$1
  local origin=$2
  local prefix=$3
  shift 3
  local clone branch listing sha ref
  local -A listed=()
  local -a named=() refspecs=("+refs/heads/main:$prefix/main")
  for clone in "$@"; do
    if branch=$(git -C "$clone" symbolic-ref --quiet --short HEAD); then
      named+=("$branch")
    fi
  done
  if ! listing=$(git -C "$repo" ls-remote --heads "$origin"); then
    printf 'cannot read the branch heads of origin %s for %s\n' "$origin" "$repo" >&2
    exit 1
  fi
  while IFS=$'\t' read -r sha ref; do
    listed["${ref#refs/heads/}"]=1
  done <<<"$listing"
  for branch in "${named[@]}"; do
    if [[ -n ${listed[$branch]:-} ]]; then
      refspecs+=("+refs/heads/$branch:$prefix/heads/$branch")
    fi
  done
  if ! git -C "$repo" fetch --quiet --no-tags --no-write-fetch-head "$origin" "${refspecs[@]}"; then
    printf 'cannot fetch origin/main and the named branch heads of %s into %s\n' "$origin" "$repo" >&2
    exit 1
  fi
  if ! listing=$(git -C "$repo" for-each-ref --format='%(objectname) %(refname)' "$prefix/heads"); then
    printf 'cannot read the branch snapshot under %s in %s\n' "$prefix" "$repo" >&2
    exit 1
  fi
  round_origin_heads=()
  while read -r sha ref; do
    [[ -n $ref ]] || continue
    round_origin_heads["${ref#"$prefix/heads/"}"]=$sha
  done <<<"$listing"
  round_origin_repo=$repo
  round_origin_prefix=$prefix
}

# drop_round_origin: remove every ref that read_round_origin wrote, so the round leaves no snapshot behind in its repo.
drop_round_origin() {
  local listing ref
  if ! listing=$(git -C "$round_origin_repo" for-each-ref --format='%(refname)' "$round_origin_prefix"); then
    printf 'cannot list the round snapshot under %s in %s\n' "$round_origin_prefix" "$round_origin_repo" >&2
    exit 1
  fi
  while read -r ref; do
    [[ -n $ref ]] || continue
    if ! git -C "$round_origin_repo" update-ref -d "$ref"; then
      printf 'cannot remove round snapshot ref %s in %s\n' "$ref" "$round_origin_repo" >&2
      exit 1
    fi
  done <<<"$listing"
  round_origin_heads=()
}

# The runner sets USE_ROUND_ORIGIN_SNAPSHOT to 1 after read_round_origin. At 0, the launcher's default, each branch is
# read from origin itself.
USE_ROUND_ORIGIN_SNAPSHOT=${USE_ROUND_ORIGIN_SNAPSHOT:-0}

# branch_local_only <root> <branch>: set branch_is_local_only to yes when origin does not contain the commit this
# checkout holds for the branch, and to no when it does. Set branch_tip to that commit and branch_origin_tip to origin's
# head of the branch, empty when origin has none. A remote branch may have advanced while still carrying that commit.
# A commit origin lacks is merge-tested on its pack (dev/improve/claim-check.sh). With USE_ROUND_ORIGIN_SNAPSHOT set
# to 1, origin's head comes from the round snapshot, and the objects come from it by a local fetch, with no network
# call. An unreadable branch or origin stops the script. The result is a variable, not printed output, so the exit stops
# the script rather than a subshell.
branch_is_local_only=no
branch_tip=
branch_origin_tip=
branch_local_only() {
  local root=$1
  local branch=$2
  local tip listing sha ref remote_tip= fetch_from fetch_ref remote_ref comparison status
  if ! tip=$(git -C "$root" rev-parse --verify --quiet "refs/heads/$branch^{commit}"); then
    printf 'cannot read the commit of branch %s in %s\n' "$branch" "$root" >&2
    exit 1
  fi
  branch_tip=$tip
  if [[ $USE_ROUND_ORIGIN_SNAPSHOT == 1 ]]; then
    remote_tip=${round_origin_heads[$branch]:-}
    fetch_from=$round_origin_repo
    fetch_ref=$round_origin_prefix/heads/$branch
  else
    if ! listing=$(git -C "$root" ls-remote --heads origin "refs/heads/$branch"); then
      printf 'cannot read branch %s on origin from %s\n' "$branch" "$root" >&2
      exit 1
    fi
    while IFS=$'\t' read -r sha ref; do
      if [[ $ref == "refs/heads/$branch" ]]; then
        remote_tip=$sha
      fi
    done <<<"$listing"
    fetch_from=origin
    fetch_ref=refs/heads/$branch
  fi
  branch_origin_tip=$remote_tip
  if [[ -z $remote_tip ]]; then
    branch_is_local_only=yes
    return
  fi
  if [[ $remote_tip == "$tip" ]]; then
    branch_is_local_only=no
    return
  fi
  remote_ref="refs/improve/inflight-origin/$BASHPID/$branch"
  if ! git -C "$root" fetch --quiet --no-tags --no-write-fetch-head "$fetch_from" \
    "+$fetch_ref:$remote_ref"; then
    printf 'cannot fetch branch %s from %s in %s\n' "$branch" "$fetch_from" "$root" >&2
    exit 1
  fi
  if comparison=$(git -C "$root" merge-base --is-ancestor "$tip" "$remote_ref" 2>&1); then
    status=0
  else
    status=$?
  fi
  if ! git -C "$root" update-ref -d "$remote_ref"; then
    printf 'cannot remove temporary claim ref %s in %s\n' "$remote_ref" "$root" >&2
    exit 1
  fi
  if (( status == 0 )); then
    branch_is_local_only=no
  elif (( status == 1 )); then
    branch_is_local_only=yes
  else
    printf 'cannot compare branch %s with origin in %s: git merge-base exited %s: %s\n' \
      "$branch" "$root" "$status" "$comparison" >&2
    exit 1
  fi
}

# Print every path changed by one branch since its merge base, as `path<TAB>branch`. A commit whose
# patch id the shared main map holds is patch-equivalent on main; a commit with no patch id, or whose
# id the map does not hold, is an unmerged commit, and every path it touches prints with the branch. A
# path that only patch-equivalent commits touch prints nothing. A changed path that no listed commit
# touches, such as a merge's own resolution, prints with the branch, because no commit on main explains
# it. read_main_patch_ids must have run for a base at or before this branch's merge base.
list_committed_paths() {
  local root=$1
  local merge_base=$2
  local branch=$3
  local line sha path id patch_ids log changed_paths tip
  local -A carried=() landed=() commit_patch_id=()

  branch_local_only "$root" "$branch"
  # branch_local_only resolved the branch to one commit; every read below names that commit, so a
  # commit that lands on the branch during the reads is in none of them.
  tip=$branch_tip
  if ! changed_paths=$(git -C "$root" diff --name-only "$merge_base" "$tip"); then
    printf 'cannot read changed paths of %s in %s\n' "$branch" "$root" >&2
    exit 1
  fi

  if ! patch_ids=$(git -C "$root" log --no-merges -p --format=%H "$merge_base..$tip" | git patch-id --stable); then
    printf 'cannot read the patch ids of %s in %s\n' "$branch" "$root" >&2
    exit 1
  fi
  while read -r id sha; do
    [[ -n $id && -n $sha ]] || continue
    commit_patch_id["$sha"]="$id"
  done <<<"$patch_ids"

  # --no-merges keeps the commit set of the patch-id read, so every commit here has an id or none.
  log=$(git -C "$root" log --no-merges --format=$'\001%H' --name-only "$merge_base..$tip")
  sha=
  while IFS= read -r line; do
    if [[ $line == $'\001'* ]]; then
      sha=${line:1}
    elif [[ -n $line && -n $sha ]]; then
      if [[ -n ${commit_patch_id["$sha"]:-} && -n ${main_patch_ids[${commit_patch_id["$sha"]:-}]:-} ]]; then
        landed["$line"]=1
      else
        carried["$line"]=1
      fi
    fi
  done <<<"$log"

  while IFS= read -r path; do
    [[ -n $path ]] || continue
    if [[ -n ${carried["$path"]:-} || -z ${landed["$path"]:-} ]]; then
      print_claim "$root" "$path" "$branch" "$branch_is_local_only" "$tip"
    fi
  done <<<"$changed_paths"
}

# path_hidden_by_unsearchable_dir <path>: return success when the path cannot be stat'ed and the nearest ancestor that can
# is a directory the shell cannot search. -e reads such a path as missing, so its absence is unproven. Below a
# searchable directory, or where the nearest ancestor is no directory, a missing entry is absent, and this returns
# failure.
path_hidden_by_unsearchable_dir() {
  local path=$1 ancestor
  if [[ -e $path || -L $path ]]; then
    return 1
  fi
  ancestor=$(dirname -- "$path")
  while [[ $ancestor != / && $ancestor != . && ! -e $ancestor && ! -L $ancestor ]]; do
    ancestor=$(dirname -- "$ancestor")
  done
  [[ -d $ancestor && ! -x $ancestor ]]
}

# worktree_git_absence_reason <worktree>: print the reason the worktree has no git-defined uncommitted state -- its
# directory is absent, or the directory holds no .git entry -- and nothing otherwise. The check runs before each dirty
# read, because git would otherwise read an enclosing repository, and again at the point of a failed read, so a
# worktree whose directory or link vanished after `git worktree list` skips the same way. A .git entry that exists, a
# malformed or unreadable link included, prints nothing. So does a path whose absence is unproven, hidden by an
# unsearchable directory: its .git entry is unreadable, not absent, so the read keeps its fail-closed rule. A path that
# exists but is no directory prints nothing.
worktree_git_absence_reason() {
  local worktree=$1
  if [[ ! -e $worktree && ! -L $worktree ]] && ! path_hidden_by_unsearchable_dir "$worktree"; then
    printf 'its directory is absent'
  elif [[ -d $worktree && -x $worktree && ! -e $worktree/.git && ! -L $worktree/.git ]]; then
    printf 'its .git entry is absent'
  fi
}

# skip_dirty_scan <worktree> <branch> <reason>: the one stderr notice of a checkout whose dirty-path scan is skipped.
skip_dirty_scan() {
  printf 'inflight-files: skipped the dirty-path scan of worktree %s (branch %s): %s\n' "$1" "$2" "$3" >&2
}

# Print the tracked changes from HEAD and every untracked path of one checkout, one path per line. A checkout whose
# directory or .git entry is absent has no git-defined uncommitted state, and git would read an enclosing repository
# instead, so the scan prints one notice (skip_dirty_scan) and returns status 2 for the caller to continue without
# uncommitted claims. A read that fails with the directory or .git entry absent at the point of failure takes the same
# skip, and git's own error stays off the list's stderr. Any other unreadable condition stops the script, because a
# claim it cannot state would be guessed.
dirty_paths() {
  local worktree=$1
  local branch=$2
  local listing git_err reason
  reason=$(worktree_git_absence_reason "$worktree")
  if [[ -n $reason ]]; then
    skip_dirty_scan "$worktree" "$branch" "$reason"
    return 2
  fi
  git_err="${TMPDIR:-/tmp}/inflight-files-dirty.$BASHPID"
  if ! listing=$(git -C "$worktree" diff --name-only HEAD 2>"$git_err" \
    && git -C "$worktree" ls-files --others --exclude-standard 2>>"$git_err"); then
    reason=$(worktree_git_absence_reason "$worktree")
    if [[ -n $reason ]]; then
      rm -f -- "$git_err"
      skip_dirty_scan "$worktree" "$branch" "$reason"
      return 2
    fi
    cat -- "$git_err" >&2
    rm -f -- "$git_err"
    printf 'cannot read the changed paths of worktree %s\n' "$worktree" >&2
    exit 1
  fi
  if [[ -s $git_err ]]; then
    cat -- "$git_err" >&2
  fi
  rm -f -- "$git_err"
  printf '%s\n' "$listing"
}

# Print each dirty path with the branch that carries the checkout's dirty work. Uncommitted work is on no
# branch's main comparison, so it prints with that branch, never as landed work. A checkout with no git-defined
# uncommitted state (dirty_paths' status 2) prints no dirty path; its committed paths are judged separately.
list_dirty_paths() {
  local worktree=$1
  local branch=$2
  local path listing status=0
  listing=$(dirty_paths "$worktree" "$branch") || status=$?
  if (( status == 2 )); then
    return 0
  elif (( status != 0 )); then
    exit 1
  fi
  while IFS= read -r path; do
    [[ -n $path ]] || continue
    print_claim "$worktree" "$path" "$branch" yes
  done <<<"$listing"
}

# Print the newest change time, in epoch seconds, of one checkout's changed, uncommitted and untracked paths, or
# `none` when it has none or when the checkout has no git-defined uncommitted state (dirty_paths' status 2: its
# directory or .git entry is absent). A deleted path has no file to time, so its deletion takes the time of the
# nearest directory that still exists, because removing an entry changes that directory.
newest_change_time() {
  local worktree=$1
  local branch=$2
  local listing= path target mtime newest=none status=0
  listing=$(dirty_paths "$worktree" "$branch") || status=$?
  if (( status == 2 )); then
    listing=
  elif (( status != 0 )); then
    exit 1
  fi
  while IFS= read -r path; do
    [[ -n $path ]] || continue
    target=$worktree/$path
    while [[ ! -e $target && ! -L $target ]]; do
      target=${target%/*}
    done
    if ! mtime=$(stat -c %Y -- "$target"); then
      printf 'cannot read the change time of %s\n' "$target" >&2
      exit 1
    fi
    if [[ $newest == none ]] || (( mtime > newest )); then
      newest=$mtime
    fi
  done <<<"$listing"
  printf '%s\n' "$newest"
}

# Return success when a worktree that no task record names keeps its claim: the newest of its commits ahead of
# origin/main or its newest changed, uncommitted or untracked path is within NO_RECORD_CLAIM_DAYS. Otherwise return
# failure and name the worktree on stderr with the newer of those two times, or `none` when it has neither. The
# notice changes no exit status.
no_record_worktree_is_live() {
  local worktree=$1
  local branch=$2
  local commit_epoch changed_epoch=none newest when=none now cutoff

  if ! commit_epoch=$(git -C "$main_root" log --format=%ct "$main_ref..$branch" | sort -n | tail -n 1); then
    printf 'cannot read the commits of %s ahead of origin/main in %s\n' "$branch" "$main_root" >&2
    exit 1
  fi
  now=$(date +%s)
  cutoff=$((now - NO_RECORD_CLAIM_DAYS * 86400))
  if [[ -n $commit_epoch ]] && (( commit_epoch >= cutoff )); then
    return 0
  fi

  if [[ -d $worktree ]] || path_hidden_by_unsearchable_dir "$worktree"; then
    changed_epoch=$(newest_change_time "$worktree" "$branch") || exit 1
  fi
  if [[ $changed_epoch != none ]] && (( changed_epoch >= cutoff )); then
    return 0
  fi

  newest=$commit_epoch
  if [[ $changed_epoch != none ]] && { [[ -z $newest ]] || (( changed_epoch > newest )); }; then
    newest=$changed_epoch
  fi
  if [[ -n $newest ]]; then
    when=$(date -u -d "@$newest" +%Y-%m-%dT%H:%M:%SZ)
  fi
  printf 'inflight-files: dropped the claim of worktree %s (branch %s; the worktree stays on disk): '\
'no task record names it, and its newest commit ahead of origin/main and newest changed path are older '\
'than the window; newest time: %s\n' "$worktree" "$branch" "$when" >&2
  return 1
}

# Print whether a process runs in one worktree: yes when its working directory is the worktree or a path inside it,
# no when none does, unreadable when /proc is missing. A process of another user may hide its working directory.
worktree_process_state() {
  local worktree=$1
  local target targets
  if [[ ! -d /proc ]]; then
    printf 'unreadable\n'
    return 0
  fi
  targets=$(readlink /proc/[0-9]*/cwd 2>/dev/null || true)
  while IFS= read -r target; do
    if [[ $target == "$worktree" || $target == "$worktree"/* ]]; then
      printf 'yes\n'
      return 0
    fi
  done <<<"$targets"
  printf 'no\n'
}

declare -A open_pr_branches=()
declare -A skipped_draft_branches=()

# Return success when an open pull request keeps the branch live, or an open owning task or recent work in a worktree
# that no task names keeps the worktree live. A closed owning task keeps it live only while a process runs in it.
worktree_has_live_claimant() {
  local worktree=$1
  local branch=$2
  local task_state process_state

  if [[ -z "${task_state_by_worktree["$worktree"]:-}" ]]; then
    printf 'cannot read the task-owner condition for worktree %s: state was not resolved\n' "$worktree" >&2
    exit 1
  fi
  task_state=${task_state_by_worktree["$worktree"]}
  if [[ -n "${open_pr_branches[$branch]:-}" ]]; then
    return 0
  fi
  case $task_state in
    open) return 0 ;;
    no_task)
      if no_record_worktree_is_live "$worktree" "$branch"; then
        return 0
      fi
      return 1
      ;;
    closed)
      ;;
    *)
      printf 'cannot read the task-state condition for worktree %s: unknown state %s\n' \
        "$worktree" "$task_state" >&2
      exit 1
      ;;
  esac

  process_state=$(worktree_process_state "$worktree")
  case $process_state in
    yes) return 0 ;;
    no) return 1 ;;
    unreadable)
      printf 'cannot read the process condition for worktree %s: /proc is missing\n' "$worktree" >&2
      exit 1
      ;;
    *)
      printf 'cannot read the process condition for worktree %s: unknown state %s\n' \
        "$worktree" "$process_state" >&2
      exit 1
      ;;
  esac
}

list_open_pull_requests() {
  if launch_parallel_on; then parallel_list_open_pull_requests; return; fi
  local pull_requests number head is_draft updated_at cutoff epoch files
  pull_requests=$(gh pr list --repo "$gh_repository" --state open --limit 200 \
    --json number,headRefName,isDraft,updatedAt \
    --jq '.[] | [.number, .headRefName, .isDraft, .updatedAt] | @tsv') || {
    printf 'cannot read the open pull request condition\n' >&2
    exit 1
  }
  cutoff=$(( $(date +%s) - NO_RECORD_CLAIM_DAYS * 86400 ))
  while IFS=$'\t' read -r number head is_draft updated_at; do
    [[ -n $number && -n $head ]] || continue
    if [[ $head == "$own_prefix"* ]]; then
      continue
    fi
    if [[ $is_draft == true ]]; then
      if ! epoch=$(date -u -d "$updated_at" +%s); then
        printf 'cannot read the update time %s of pull request %s\n' "$updated_at" "$number" >&2
        exit 1
      fi
      if (( epoch < cutoff )); then
        skipped_draft_branches["$head"]=1
        printf 'inflight-files: skipped draft pull request #%s on branch %s (last updated %s): %s\n' \
          "$number" "$head" "$updated_at" "its files make no claim" >&2
        continue
      fi
    fi
    open_pr_branches["$head"]=1
    files=$(gh api --hostname "$gh_hostname" --paginate "repos/$gh_repository_path/pulls/$number/files" \
      --jq '.[].filename') || {
      printf 'cannot read the open pull request condition for PR %s\n' "$number" >&2
      exit 1
    }
    if [[ -n $files ]]; then
      while IFS= read -r file; do
        [[ -n $file ]] || continue
        print_claim "$main_root" "$file" "$head"
      done <<<"$files"
    fi
  done <<<"$pull_requests"
}

# The merged pull requests of one head branch. Keeps the earliest merge in merged_pr_number, merged_pr_epoch and
# merged_pr_at, and leaves them empty when the head has none. A gh failure or a merge time that does not parse stops the
# script.
merged_pr_number=
merged_pr_epoch=
merged_pr_at=
read_merged_pull_request() {
  local branch=$1
  local listing number merged_at epoch
  merged_pr_number=
  merged_pr_epoch=
  merged_pr_at=
  if ! listing=$(gh pr list --repo "$gh_repository" --head "$branch" --state merged --limit 1000 \
    --json number,mergedAt --jq '.[] | [.number, .mergedAt] | @tsv'); then
    printf 'cannot read the merged pull request condition for branch %s\n' "$branch" >&2
    exit 1
  fi
  while IFS=$'\t' read -r number merged_at; do
    [[ -n $number && -n $merged_at ]] || continue
    if ! epoch=$(date -u -d "$merged_at" +%s); then
      printf 'cannot read the merge time %s of pull request %s for branch %s\n' "$merged_at" "$number" "$branch" >&2
      exit 1
    fi
    if [[ -z $merged_pr_epoch ]] || (( epoch < merged_pr_epoch )); then
      merged_pr_number=$number
      merged_pr_epoch=$epoch
      merged_pr_at=$merged_at
    fi
  done <<<"$listing"
}

# branch_landed_by_merge <root> <worktree> <branch>: return success when the branch's head has a merged pull request
# and no commit of the branch, among those origin/main lacks, has a committer time later than that merge. Such a branch
# claims no committed path, and the notice on stderr names it with its pull request and merge time. Return failure
# otherwise: an open pull request on the head keeps its claim through the pull request's files, an open task keeps the
# committed paths of its worktree when the head has a skipped draft, and a branch with no commit ahead of origin/main
# has no committed path to drop.
branch_landed_by_merge() {
  local root=$1
  local worktree=$2
  local branch=$3
  local ahead newest
  if [[ -n ${open_pr_branches[$branch]:-} ]]; then
    return 1
  fi
  if [[ -n ${skipped_draft_branches[$branch]:-} && ${task_state_by_worktree["$worktree"]:-} == open ]]; then
    return 1
  fi
  if ! ahead=$(git -C "$root" rev-list --count "$main_ref..$branch"); then
    printf 'cannot count the commits of %s ahead of origin/main in %s\n' "$branch" "$root" >&2
    exit 1
  fi
  if (( ahead == 0 )); then
    return 1
  fi
  read_merged_pull_request "$branch"
  if [[ -z $merged_pr_number ]]; then
    return 1
  fi
  if ! newest=$(git -C "$root" log --format=%ct "$main_ref..$branch" | sort -n | tail -n 1); then
    printf 'cannot read the commit times of %s in %s\n' "$branch" "$root" >&2
    exit 1
  fi
  if (( newest > merged_pr_epoch )); then
    return 1
  fi
  printf 'inflight-files: dropped the claim of branch %s (merged pull request #%s at %s): no commit of the branch is later than the merge\n' \
    "$branch" "$merged_pr_number" "$merged_pr_at" >&2
  return 0
}

# Print the committed and uncommitted paths of each worktree whose claimant keeps it live, in the list's form: each
# path with the branch that carries it, and no path whose branch commits all landed on main.
#
# Run metadata maps a worktree path to its task session. The session's current event history owns its state; when no
# task names a worktree, its claims remain. An open pull request, an open task, or a process keeps the worktree's
# unmerged and dirty paths claimed; a path whose branch commits all landed on main prints under no claimant.
#
# The first pass resolves each live branch's merge base, and their common ancestor bounds the one
# shared read of main's patch ids; the second pass classifies each branch's paths against it.
list_worktree_branches() {
  if launch_parallel_on; then parallel_list_worktree_branches; return; fi
  local -a worktrees=() branches=()
  local -a live_worktrees=() live_branches=() live_bases=()
  local worktree= branch= line index merge_base oldest_base

  while IFS= read -r line; do
    case $line in
      worktree\ *)
        worktree=${line#worktree }
        branch=
        ;;
      branch\ *)
        branch=${line#branch refs/heads/}
        ;;
      '')
        if [[ -n $branch && $branch != "$own_prefix"* ]]; then
          worktrees+=("$worktree")
          branches+=("$branch")
        fi
        ;;
    esac
  done < <(git -C "$main_root" worktree list --porcelain)

  read_worktree_task_states "${CHARLIEBOT_HOME:-}" "${worktrees[@]}"
  for index in "${!worktrees[@]}"; do
    worktree=${worktrees[index]}
    branch=${branches[index]}
    if ! merge_base=$(git -C "$main_root" merge-base "$main_ref" "$branch"); then
      printf 'skip branch %s: no merge base with origin/main\n' "$branch" >&2
      continue
    fi
    if worktree_has_live_claimant "$worktree" "$branch"; then
      live_worktrees+=("$worktree")
      live_branches+=("$branch")
      live_bases+=("$merge_base")
    fi
  done

  if (( ${#live_branches[@]} > 0 )); then
    if ! oldest_base=$(git -C "$main_root" merge-base --octopus "${live_bases[@]}"); then
      printf 'cannot read a common ancestor of the live branches\n' >&2
      exit 1
    fi
    read_main_patch_ids "$main_root" "$oldest_base" "$main_ref"
  fi

  for index in "${!live_branches[@]}"; do
    worktree=${live_worktrees[index]}
    branch=${live_branches[index]}
    if ! branch_landed_by_merge "$main_root" "$worktree" "$branch"; then
      list_committed_paths "$main_root" "${live_bases[index]}" "$branch"
    fi
    # A path that is no directory has no dirty state to read. A path that an unsearchable directory hides is read, so
    # its unreadable state stops the list.
    if [[ -d $worktree ]] || path_hidden_by_unsearchable_dir "$worktree"; then
      list_dirty_paths "$worktree" "$branch"
    fi
  done
}

# Executed, the script prints the list; sourced, the block above already defined
# the rule functions and nothing here runs.
if [[ ${BASH_SOURCE[0]} == "$0" ]]; then
  if [[ $# -ne 1 ]]; then
    printf 'usage: %s <own branch prefix>\n' "${BASH_SOURCE[0]}" >&2
    exit 2
  fi
  own_prefix=$1

  # The packs of a local-only commit go to INFLIGHT_LOCAL_ONLY_DIR. A caller that keeps them sets it; a standalone run
  # keeps them in a directory this run owns and removes at exit.
  if [[ -z ${INFLIGHT_LOCAL_ONLY_DIR:-} ]]; then
    INFLIGHT_LOCAL_ONLY_DIR=$(mktemp -d "${TMPDIR:-/tmp}/inflight-files-local-only.XXXXXXXX")
    trap 'rm -rf -- "$INFLIGHT_LOCAL_ONLY_DIR"' EXIT
  fi

  # Resolve the main checkout from the script's own location, so the script runs
  # from any worktree. The main checkout owns the shared worktree list.
  script_dir=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
  repo_root=$(git -C "$script_dir" rev-parse --show-toplevel)
  common_dir=$(git -C "$repo_root" rev-parse --path-format=absolute --git-common-dir)
  main_root=$(dirname "$common_dir")

  if [[ -n ${CHARLIEBOT_HOME:-} && $CHARLIEBOT_HOME != /* ]]; then
    printf 'cannot read the task-owner condition: CHARLIEBOT_HOME must be an absolute path\n' >&2
    exit 1
  fi

  # Fetch origin/main before any branch is compared against it. The explicit
  # refspec writes the ref this prefix owns, whatever fetch configuration the
  # clone carries, and --no-write-fetch-head leaves the shared FETCH_HEAD alone.
  main_ref="refs/improve/inflight/${own_prefix//[^A-Za-z0-9._-]/_}"
  # The URL is read as configured, because `git remote get-url` expands a `url.*.insteadOf`
  # mirror to the path it names, and that path carries no GitHub repository. The fetch below
  # follows the mirror all the same.
  origin_url=$(git -C "$main_root" config --get remote.origin.url) || {
    printf 'cannot read the origin of %s\n' "$main_root" >&2
    exit 1
  }
  if ! parse_github_origin "$origin_url"; then
    printf 'cannot parse the origin of %s as a GitHub repository\n' "$main_root" >&2
    exit 1
  fi
  # The fetch names the URL instead of the remote, because a named remote's fetch
  # also updates the remote's tracking ref, and that update is the shared write
  # this fetch must not make.
  if ! git -C "$main_root" fetch --quiet --no-tags --no-write-fetch-head "$origin_url" \
    +refs/heads/main:"$main_ref"; then
    printf 'cannot fetch origin/main in %s\n' "$main_root" >&2
    exit 1
  fi
  # Name the main tree the claims compare against. The line goes to stderr, so the list on stdout keeps its shape.
  fetched_at=$(date -u +%Y-%m-%dT%H:%M:%SZ)
  main_commit=$(git -C "$main_root" rev-parse --verify --quiet "$main_ref^{commit}") || {
    printf 'cannot read %s after the fetch\n' "$main_ref" >&2
    exit 1
  }
  printf 'origin/main fetched %s into %s at %s\n' "$fetched_at" "$main_ref" "$main_commit" >&2

  {
    list_open_pull_requests
    list_worktree_branches
  } | LC_ALL=C sort -u
fi
