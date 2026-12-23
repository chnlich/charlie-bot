#!/usr/bin/env bash
# The parallel path of the launch's reads: the in-flight list, the task owner lookup and the live sessions walk. Each
# of the three scripts keeps its serial code, and calls into this file through one line, behind the switch below.
# Each parallel function prints what its serial form prints, in the same order, with the same refusals.
#
# IMPROVE_LAUNCH_PARALLEL chooses the path: unset or 1 or true runs the parallel path, 0 or false runs the serial path,
# and any other value stops the launch.
#
# Sourced: the file defines functions and runs nothing. inflight-files.sh, inflight-owners.sh and live-sessions.sh
# source it beside themselves, and the launch payload carries it with them. The owner lookup's parallel form reads the
# open tasks through open-tasks.sh, which inflight-owners.sh sources beside itself and the payload carries as well.
# The parallel live sessions walk classifies a failed page through tree-read.sh, which live-sessions.sh sources.
#
# A job runs in a subshell. Bash applies errexit to that subshell only when the caller's context does not ignore it. A
# caller that writes `|| exit 1` or `|| status=$?` on the call ignores errexit for everything the call starts, the
# subshells' own `set -e` included, and the callers do so. So a job checks each read, git call and move with an explicit
# exit, and run_each_in_order turns a failed job into a non-zero status for its caller. The job's `set -e` is a backstop
# that applies where bash allows it.

PARALLEL_JOB_LIMIT=8

# launch_parallel_on: return success when the parallel path runs. The switch is read at each call, so a caller that
# changes it between two calls changes the path of the second.
launch_parallel_on() {
  case ${IMPROVE_LAUNCH_PARALLEL-1} in
    1 | true) return 0 ;;
    0 | false) return 1 ;;
    *)
      printf 'IMPROVE_LAUNCH_PARALLEL must be 1, true, 0 or false, not %s\n' "$IMPROVE_LAUNCH_PARALLEL" >&2
      exit 1
      ;;
  esac
}

# print_file <file>: write the file's bytes to stdout, as cat writes them. A file that cannot be read, a gone file or a
# directory included, stops the call with status 1 and its message. The builtin read cannot tell a read error from the
# end of a file (both return 1), so it printed nothing and passed a failed read as an empty output.
print_file() {
  cat -- "$1" || {
    printf 'cannot read the output of a parallel run: %s\n' "$1" >&2
    return 1
  }
}

# parallel_pid_running <pid>: return 0 while the Linux process is running. kill -0 also succeeds for a zombie, so read
# the state from procfs to tell when an item ended without writing its completion report.
parallel_pid_running() {
  local pid=$1 stat state
  # The process can end before this read, and bash would print the failed open on the run's stderr. A failed read means
  # the process has ended, so it stays quiet and returns 1.
  { read -r stat <"/proc/$pid/stat"; } 2>/dev/null || return 1
  read -r state _ <<<"${stat##*) }"
  [[ $state != Z ]]
}

# run_each_in_order <job> <item>...: call <job> with each item in a subshell of its own, with at most PARALLEL_JOB_LIMIT
# subshells running at a time. The subshells form a slot pool: when one ends, the next item starts, so a slow item holds
# one slot and no more. Each item's work runs in its own subshell, whose exit trap reports its index and status to the
# completion pipe. If an item is killed or replaces that trap, the call notices its exit and gets its status with wait.
# Each item's subshell writes stdout and stderr to files that the call makes and removes. The files are printed in item
# order once every started item has ended. An item whose subshell exits non-zero stops the call: no item after it starts,
# the output of the items up to it is printed, and the call returns the status of the first failing item in item order.
# A job's failing check is what ends its subshell with a non-zero status; the header says why errexit cannot be counted
# on here.
run_each_in_order() {
  local job=$1
  shift
  local -a items=("$@") status_of=() pids=()
  local dir done_fd tick_fd index item_index dead_index rc status=0 started=0 ended=0 failed=0
  if ! dir=$(mktemp -d "${TMPDIR:-/tmp}/improve-parallel.XXXXXXXX"); then
    printf 'cannot make the directory of the parallel run of %s\n' "$job" >&2
    return 1
  fi
  if ! mkfifo -- "$dir/done" "$dir/tick"; then
    printf 'cannot make the completion pipe of the parallel run of %s\n' "$job" >&2
    rm -rf -- "$dir"
    return 1
  fi
  # The pipes are open for reading and writing here, so a read waits and never sees end of file. Nothing writes to the
  # tick pipe: the brief wait below times out on it and takes no bytes.
  exec {done_fd}<>"$dir/done"
  exec {tick_fd}<>"$dir/tick"
  # Each turn takes a report that is already written, before it starts an item, so no item starts after a failure that
  # has been reported. When no report waits and a slot is free, the next item starts; otherwise the call waits briefly
  # for a report and checks for an item that ended without one. The brief wait never reads the done pipe: a timed read
  # that runs out of time in the middle of a report line drops the bytes it took, which would misreport the item.
  while :; do
    if read -r -t 0 -u "$done_fd"; then
      read -r -u "$done_fd" index rc
    elif (( failed == 0 && started < ${#items[@]} && started - ended < PARALLEL_JOB_LIMIT )); then
      item_index=$started
      (
        trap 'rc=$?; trap - EXIT; printf "%s %s\\n" "$item_index" "$rc" >&"$done_fd"; exit "$rc"' EXIT
        set -euo pipefail
        "$job" "${items[item_index]}" >"$dir/$item_index.out" 2>"$dir/$item_index.err"
      ) &
      pids[item_index]=$!
      started=$(( started + 1 ))
      continue
    elif (( started > ended )); then
      read -r -t 0.02 -u "$tick_fd" _ || :
      dead_index=-1
      for (( index = 0; index < started; index++ )); do
        [[ -n ${pids[index]+x} ]] || continue
        if ! parallel_pid_running "${pids[index]}"; then
          dead_index=$index
          break
        fi
      done
      if (( dead_index < 0 )); then continue; fi
      if read -r -t 0 -u "$done_fd"; then
        read -r -u "$done_fd" index rc
      else
        rc=0
        wait "${pids[dead_index]}" || rc=$?
        if (( rc != 0 )); then
          printf 'parallel run of %s: item %s ended without a completion report (status %s)\n' \
            "$job" "$dead_index" "$rc" >&2
        fi
        index=$dead_index
      fi
    else
      break
    fi
    status_of[index]=$rc
    unset 'pids[index]'
    ended=$(( ended + 1 ))
    (( rc == 0 )) || failed=1
  done
  exec {done_fd}>&-
  exec {tick_fd}>&-
  for (( index = 0; index < started; index++ )); do
    if ! print_file "$dir/$index.out"; then
      status=1
      break
    fi
    if ! print_file "$dir/$index.err" >&2; then
      status=1
      break
    fi
    if (( status_of[index] != 0 )); then
      status=${status_of[index]}
      break
    fi
  done
  if ! rm -rf -- "$dir"; then
    printf 'cannot remove the directory of the parallel run of %s: %s\n' "$job" "$dir" >&2
    return 1
  fi
  return "$status"
}

# parallel_print_claims <root> <branch> <local_only> [tip]: the paths of one branch or checkout come on stdin, one per
# line, and each prints as parallel_print_claims' serial form does: `path<TAB>branch`, with the field tokens of
# print_claim. The object types of all the paths come from one cat-file, so a branch or checkout costs one git process.
# A failed cat-file stops the call at the first path it did not answer, and that path names the refusal, as print_claim's
# does. A local-only claim with a tip writes that commit's pack first, through parallel_bundle_local_tip.
parallel_print_claims() {
  local root=$1
  local branch=$2
  local local_only=${3:-no}
  local tip=${4:-}
  local path answers field index answered=0
  local -a paths=() queries=() objects=()
  while IFS= read -r path; do
    [[ -n $path ]] || continue
    paths+=("$path")
  done
  (( ${#paths[@]} > 0 )) || return 0
  for path in "${paths[@]}"; do
    queries+=("$main_ref:$path")
  done
  if ! answers=$(printf '%s\n' "${queries[@]}" | git -C "$root" cat-file --batch-check='%(objecttype)'); then
    # git answers the queries in order and stops at the one it cannot read, so the first query without an answer is
    # that one.
    if [[ -n $answers ]]; then
      mapfile -t objects <<<"$answers"
      answered=${#objects[@]}
    fi
    printf 'cannot read %s in %s\n' "${queries[answered]:-${queries[-1]}}" "$root" >&2
    exit 1
  fi
  mapfile -t objects <<<"$answers"
  for index in "${!paths[@]}"; do
    path=${paths[index]}
    field=
    if [[ ${objects[index]} == "${queries[index]} missing" ]]; then
      field=$ABSENT_ON_MAIN_FIELD
    fi
    if [[ $local_only == yes ]]; then
      field=${field:+$field,}$LOCAL_ONLY_FIELD
      if [[ -n $tip ]]; then
        parallel_bundle_local_tip "$root" "$tip"
        printf '%s\t%s\t%s\t%s\n' "$path" "$branch" "$field" "$tip"
        continue
      fi
    fi
    if [[ -n $field ]]; then
      printf '%s\t%s\t%s\n' "$path" "$branch" "$field"
    else
      printf '%s\t%s\n' "$path" "$branch"
    fi
  done
}

# parallel_bundle_local_tip <root> <tip>: bundle_local_tip's pack, written under a temporary name that belongs to this
# subshell. Two branches of one run may name the same commit, and their subshells must not share a temporary file. The
# name is set in the function, not inside the pipeline, so the rename below names the file the pipeline wrote.
parallel_bundle_local_tip() {
  local root=$1
  local tip=$2
  local pack tmp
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
  tmp="$pack.$BASHPID.tmp"
  if ! git -C "$root" rev-list --objects "$tip" --not "${boundary[@]}" \
    | git -C "$root" pack-objects --quiet --stdout > "$tmp"; then
    rm -f -- "$tmp"
    printf 'cannot write the objects of local-only commit %s in %s\n' "$tip" "$root" >&2
    exit 1
  fi
  if ! mv -- "$tmp" "$pack"; then
    rm -f -- "$tmp"
    printf 'cannot keep the objects of local-only commit %s as %s\n' "$tip" "$pack" >&2
    exit 1
  fi
}

# parallel_list_committed_paths <root> <merge base> <branch>: list_committed_paths, with its claims written through
# parallel_print_claims. The reads and the classification are list_committed_paths' own.
parallel_list_committed_paths() {
  local root=$1
  local merge_base=$2
  local branch=$3
  local line sha path id patch_ids log changed_paths tip
  local -a selected_paths=()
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
  if ! log=$(git -C "$root" log --no-merges --format=$'\001%H' --name-only "$merge_base..$tip"); then
    printf 'cannot read the paths of the commits of %s in %s\n' "$branch" "$root" >&2
    exit 1
  fi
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
      selected_paths+=("$path")
    fi
  done <<<"$changed_paths"
  parallel_print_claims "$root" "$branch" "$branch_is_local_only" "$tip" \
    <<<"$(printf '%s\n' "${selected_paths[@]}")"
}

# parallel_list_dirty_paths <worktree> <branch>: list_dirty_paths, with its claims written through parallel_print_claims.
parallel_list_dirty_paths() {
  local worktree=$1
  local branch=$2
  local listing status=0
  listing=$(dirty_paths "$worktree" "$branch") || status=$?
  if (( status == 2 )); then
    return 0
  elif (( status != 0 )); then
    exit 1
  fi
  parallel_print_claims "$worktree" "$branch" yes <<<"$listing"
}

# parallel_pull_request_claims <number><TAB><head>: print the claims of one open pull request's files. It is one job of
# parallel_list_open_pull_requests, so each pull request's file list is read in its own subshell.
parallel_pull_request_claims() {
  local item=$1
  local number head files
  IFS=$'\t' read -r number head <<<"$item"
  files=$(gh api --hostname "$gh_hostname" --paginate "repos/$gh_repository_path/pulls/$number/files" \
    --jq '.[].filename') || {
    printf 'cannot read the open pull request condition for PR %s\n' "$number" >&2
    exit 1
  }
  parallel_print_claims "$main_root" "$head" no <<<"$files"
}

# parallel_list_open_pull_requests: list_open_pull_requests. The pull requests are read and filtered in order, as the
# serial form reads them; each kept pull request's file list is read in a job of its own.
parallel_list_open_pull_requests() {
  local pull_requests number head is_draft updated_at cutoff epoch
  local -a open_items=()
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
    open_items+=("$number"$'\t'"$head")
  done <<<"$pull_requests"
  run_each_in_order parallel_pull_request_claims "${open_items[@]}" || exit 1
}

# parallel_resolve_worktree_claim <index>: print `<worktree><TAB><branch><TAB><merge base>` for the worktree at that
# index of parallel_list_worktree_branches' lists, when its claimant keeps it live. A branch with no merge base with
# origin/main is skipped with its notice. The job reads the lists of its caller by name.
parallel_resolve_worktree_claim() {
  local index=$1
  local worktree=${worktrees[index]}
  local branch=${branches[index]}
  local merge_base
  if ! merge_base=$(git -C "$main_root" merge-base "$main_ref" "$branch"); then
    printf 'skip branch %s: no merge base with origin/main\n' "$branch" >&2
    return 0
  fi
  if worktree_has_live_claimant "$worktree" "$branch"; then
    printf '%s\t%s\t%s\n' "$worktree" "$branch" "$merge_base"
  fi
}

# parallel_claim_live_worktree <index>: print the claims of the live worktree at that index of
# parallel_list_worktree_branches' lists: its committed paths, unless its branch landed by merge, and its dirty paths.
# The job reads the lists of its caller by name.
parallel_claim_live_worktree() {
  local index=$1
  local worktree=${live_worktrees[index]}
  local branch=${live_branches[index]}
  if ! branch_landed_by_merge "$main_root" "$worktree" "$branch"; then
    parallel_list_committed_paths "$main_root" "${live_bases[index]}" "$branch"
  fi
  if [[ -d $worktree ]] || path_hidden_by_unsearchable_dir "$worktree"; then
    parallel_list_dirty_paths "$worktree" "$branch"
  fi
}

# parallel_list_worktree_branches: list_worktree_branches. The first pass resolves each worktree's merge base and
# claimant in a job of its own, and the second pass claims each live worktree in a job of its own. The jobs' output
# and notices come in worktree order, as the serial form's do.
parallel_list_worktree_branches() {
  local -a worktrees=() branches=()
  local -a live_worktrees=() live_branches=() live_bases=() indexes=()
  local worktree= branch= line index oldest_base resolved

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
    indexes+=("$index")
  done
  resolved=$(run_each_in_order parallel_resolve_worktree_claim "${indexes[@]}") || exit 1
  while IFS=$'\t' read -r worktree branch line; do
    [[ -n $worktree ]] || continue
    live_worktrees+=("$worktree")
    live_branches+=("$branch")
    live_bases+=("$line")
  done <<<"$resolved"

  if (( ${#live_branches[@]} > 0 )); then
    if ! oldest_base=$(git -C "$main_root" merge-base --octopus "${live_bases[@]}"); then
      printf 'cannot read a common ancestor of the live branches\n' >&2
      exit 1
    fi
    read_main_patch_ids "$main_root" "$oldest_base" "$main_ref"
  fi

  indexes=()
  for index in "${!live_branches[@]}"; do
    indexes+=("$index")
  done
  run_each_in_order parallel_claim_live_worktree "${indexes[@]}" || exit 1
}

# parallel_find_tagged_run_dirs <chunk>: print the tagged run directories under the chunk of the open tasks' session
# directories that <chunk> names, one per line. The chunks are contiguous runs of the directories in walk order, so the
# chunks' output, joined in chunk order, is the output of one find over all of them.
parallel_find_tagged_run_dirs() {
  local chunk=$1
  local count=${#owner_session_dirs[@]} start end
  start=$(( chunk * count / owner_chunk_count ))
  end=$(( (chunk + 1) * count / owner_chunk_count ))
  open_tagged_run_dirs "${owner_tags[@]}" -- "${owner_session_dirs[@]:start:end-start}" || {
    printf 'cannot read the task-owner condition: cannot list %s\n' "$owner_sessions" >&2
    exit 1
  }
}

# parallel_task_owner_state <task id>: print `<task id><TAB><state>` for one owning task, the state that
# task_store_state reads from the session home that parallel_read_worktree_task_states names.
parallel_task_owner_state() {
  local task_id=$1
  local state
  state=$(task_store_state "$task_store_home" "$task_id") || exit 1
  printf '%s\t%s\n' "$task_id" "$state"
}

# parallel_read_worktree_task_states <session home> <worktree>...: read_worktree_task_states, with the run directories
# of the open tasks found in chunks, and each owning task's state read in a job of its own. The open tasks come from
# open_task_ids (open-tasks.sh), which the owner lookup sources beside itself. The records, the owners and the states
# are the ones the serial form reads, and the refusals are its refusals.
parallel_read_worktree_task_states() {
  local session_home=$1
  shift
  local sessions candidate tag tagged_dirs run_dir record tagged_listing records owner_listing open_ids
  local worktree task_id owner_key owner_state task_state
  local -A owner_seen=() task_ids_by_worktree=() owner_state_by_task=()
  local -a tag_pairs=() owner_tags=() states=() owner_tasks=() owner_session_dirs=()
  local -a chunk_items=()
  local index chunk_count owner_sessions owner_chunk_count

  if (( $# == 0 )); then
    return 0
  fi
  if [[ -z $session_home ]]; then
    printf 'cannot read the task-owner condition: CHARLIEBOT_HOME is unset\n' >&2
    exit 1
  fi
  sessions="$session_home/sessions"
  if [[ ! -d $sessions ]]; then
    printf 'cannot read the task-owner condition: %s is missing\n' "$sessions" >&2
    exit 1
  fi
  for candidate in "$@"; do
    tag=$(worktree_run_tag "$candidate")
    if [[ -n $tag ]]; then
      tag_pairs+=("$candidate" "$tag")
      owner_tags+=("$tag")
    fi
  done

  if (( ${#tag_pairs[@]} > 0 )); then
    open_ids=$(open_task_ids) || exit 1
    mapfile -t owner_session_dirs < <(open_session_dirs "$sessions" <<<"$open_ids")
    owner_sessions=$sessions
    chunk_count=${#owner_session_dirs[@]}
    (( chunk_count <= PARALLEL_JOB_LIMIT )) || chunk_count=$PARALLEL_JOB_LIMIT
    owner_chunk_count=$chunk_count
    for (( index = 0; index < chunk_count; index++ )); do
      chunk_items+=("$index")
    done
    if (( chunk_count > 0 )); then
      tagged_dirs=$(run_each_in_order parallel_find_tagged_run_dirs "${chunk_items[@]}") || exit 1
    else
      tagged_dirs=
    fi
    tagged_listing=
    while IFS= read -r run_dir; do
      [[ -n $run_dir ]] || continue
      record=$run_dir/metadata.json
      [[ -f $record && ! -L $record ]] || continue
      if [[ -r $record ]]; then
        tagged_listing+="R$record"$'\n'
      else
        tagged_listing+="U$record"$'\n'
      fi
    done <<<"$tagged_dirs"
    records=$(readable_record_paths "$tagged_listing") || exit 1
    if [[ -n $records ]]; then
      owner_listing=$(printf '%s\n' "$records" | owner_lines "$sessions" "${tag_pairs[@]}") || {
        printf 'cannot read the task-owner condition: a run or task record is unreadable or invalid\n' >&2
        exit 1
      }
      while IFS=$'\t' read -r worktree task_id; do
        [[ -n $worktree && -n $task_id ]] || continue
        owner_key="$worktree"$'\t'"$task_id"
        [[ -z "${owner_seen["$owner_key"]:-}" ]] || continue
        owner_seen["$owner_key"]=1
        task_ids_by_worktree["$worktree"]="${task_ids_by_worktree["$worktree"]:-}$task_id"$'\n'
      done <<<"$owner_listing"
    fi
  fi

  for candidate in "$@"; do
    while IFS= read -r task_id; do
      [[ -n $task_id && -z ${owner_state_by_task["$task_id"]:-} ]] || continue
      owner_state_by_task["$task_id"]=pending
      owner_tasks+=("$task_id")
    done <<<"${task_ids_by_worktree["$candidate"]:-}"
  done
  if (( ${#owner_tasks[@]} > 0 )); then
    task_store_home=$session_home
    states=$(run_each_in_order parallel_task_owner_state "${owner_tasks[@]}") || exit 1
    while IFS=$'\t' read -r task_id owner_state; do
      [[ -n $task_id ]] || continue
      owner_state_by_task["$task_id"]=$owner_state
    done <<<"$states"
  fi

  for candidate in "$@"; do
    if [[ -z "${task_ids_by_worktree["$candidate"]:-}" ]]; then
      task_state_by_worktree["$candidate"]=$(unowned_worktree_state "$candidate")
      continue
    fi
    task_state=closed
    while IFS= read -r task_id; do
      [[ -n $task_id ]] || continue
      owner_state=${owner_state_by_task["$task_id"]}
      if [[ $owner_state == open ]]; then
        task_state=open
      elif [[ $owner_state != closed ]]; then
        printf 'cannot read the task-state condition for task %s: unknown state %s\n' "$task_id" "$owner_state" >&2
        exit 1
      fi
    done <<<"${task_ids_by_worktree["$candidate"]}"
    task_state_by_worktree["$candidate"]=$task_state
  done
}

# parallel_live_sessions_walk_parent <parent>: print the rows of one parent's tree, one `<child count><TAB><id><TAB><name>`
# line per row, in page order. The parent's pages are read one after another, because each page's cursor comes from the
# page before it. A failed page that allows another walk stops the job with its tree-read.sh status, and any other
# failure stops it with the message that names it.
parallel_live_sessions_walk_parent() {
  local parent=$1
  local cursor reply rows status
  local -a args=()
  cursor=
  while :; do
    args=(session tree --include-archived --limit 500)
    [[ -z $parent ]] || args+=(--root "$parent")
    [[ -z $cursor ]] || args+=(--cursor "$cursor")
    if ! reply=$(charliebot "${args[@]}" 2>&1); then
      status=0
      tree_read_failure_status "$reply" || status=$?
      if tree_read_may_restart "$status"; then exit "$status"; fi
      printf '%s\n' "$reply" >&2
      printf 'live sessions: charliebot session tree failed; no record was written\n' >&2
      exit 1
    fi
    rows=$(jq -r '.items[] | [(.child_count | tostring), .id, .name] | @tsv' <<<"$reply") || {
      printf 'live sessions: the tree page is not the expected JSON; no record was written\n' >&2
      exit 1
    }
    [[ -z $rows ]] || printf '%s\n' "$rows"
    cursor=$(jq -r '.next_cursor // empty' <<<"$reply") || {
      printf 'live sessions: the tree page has no readable next_cursor; no record was written\n' >&2
      exit 1
    }
    [[ -n $cursor ]] || break
  done
}

# parallel_live_sessions_walk <array>: live_sessions_walk, breadth first and one level at a time. The parents of a level
# are read in parallel, and their rows are taken in the level's order, so the array, the parents of the next level and
# the first failure are the ones a one-parent-at-a-time walk gives. It returns the status of the first failing parent.
parallel_live_sessions_walk() {
  local -n found=$1
  local children id name walked_rows
  local -a level=("") next=()
  local -A seen=()
  found=()
  while (( ${#level[@]} > 0 )); do
    walked_rows=$(run_each_in_order parallel_live_sessions_walk_parent "${level[@]}") || return $?
    next=()
    while IFS=$'\t' read -r children id name; do
      [[ -n $id && -z ${seen[$id]+x} ]] || continue
      seen[$id]=1
      found+=("$id"$'\t'"$name")
      if (( children > 0 )); then next+=("$id"); fi
    done <<<"$walked_rows"
    level=("${next[@]}")
  done
}
