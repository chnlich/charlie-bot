#!/usr/bin/env bash
# The open tasks of the task store, read from the server's task tree. The owner lookup in dev/improve/inflight-owners.sh
# reads the run records of these tasks only, so its reads do not grow with the session store: a session that is not
# open is never listed or opened.
#
# The tree is read through `charliebot session tree`, as the live sessions walk reads it, from the roots down. A row
# whose open_descendant_count is 0 has no open task beneath it, so the walk does not read that row's children. A row's
# task_state says whether the row itself is open. A walk whose page fails in a way tree-read.sh allows starts again from
# the roots, up to OPEN_TASKS_MAX_WALKS walks.
#
# IMPROVE_LAUNCH_PARALLEL chooses the walk as it chooses the other reads (launch-parallel.sh): the parallel walk reads
# each level's rows in parallel and prints the same ids in the same order as the serial walk.
#
# Sourced: the file defines functions and runs nothing. It sources launch-parallel.sh beside itself, for the switch and
# for run_each_in_order, and tree-read.sh.
source "$(dirname "${BASH_SOURCE[0]}")/launch-parallel.sh"
source "$(dirname "${BASH_SOURCE[0]}")/tree-read.sh"

OPEN_TASKS_MAX_WALKS=5

# open_tasks_page <parent>: print `<id><TAB><task state><TAB><open descendant count>` for each row beneath <parent>, or
# for each root when <parent> is empty, page by page. A failed page that allows another walk returns its tree-read.sh
# status; any other failure returns 1 after its message.
open_tasks_page() {
  local parent=$1
  local cursor= reply rows status
  local -a args=()
  while :; do
    args=(session tree --include-archived --limit 500)
    [[ -z $parent ]] || args+=(--root "$parent")
    [[ -z $cursor ]] || args+=(--cursor "$cursor")
    if ! reply=$(charliebot "${args[@]}" 2>&1); then
      status=0
      tree_read_failure_status "$reply" || status=$?
      if tree_read_may_restart "$status"; then return "$status"; fi
      printf '%s\n' "$reply" >&2
      printf 'cannot read the open tasks: charliebot session tree failed; no owner was read\n' >&2
      return 1
    fi
    jq -e '(.items | type) == "array"' <<<"$reply" >/dev/null || {
      printf 'cannot read the open tasks: the tree page is not the expected JSON; no owner was read\n' >&2
      return 1
    }
    rows=$(jq -r '.items[] | [.id, .task_state, (.open_descendant_count | tostring)] | @tsv' <<<"$reply") || {
      printf 'cannot read the open tasks: the tree page is not the expected JSON; no owner was read\n' >&2
      return 1
    }
    [[ -z $rows ]] || printf '%s\n' "$rows"
    cursor=$(jq -r '.next_cursor // empty' <<<"$reply") || {
      printf 'cannot read the open tasks: the tree page has no readable next_cursor; no owner was read\n' >&2
      return 1
    }
    [[ -n $cursor ]] || return 0
  done
}

# open_tasks_open <rows>: print the ids of the rows whose task is open. The rows are the lines open_tasks_page prints.
open_tasks_open() {
  awk -F '\t' '$2 == "open" { print $1 }' <<<"$1"
}

# open_tasks_descend <rows>: print the ids of the rows with an open task beneath them: the parents of the next level.
open_tasks_descend() {
  awk -F '\t' 'NF == 3 && $3 != "0" { print $1 }' <<<"$1"
}

# open_tasks_walk_serial: print the open task ids, reading the tree one parent at a time.
open_tasks_walk_serial() {
  local -a level=("")
  local rows page parent
  while (( ${#level[@]} > 0 )); do
    rows=
    for parent in "${level[@]}"; do
      page=$(open_tasks_page "$parent") || return $?
      rows+=$page$'\n'
    done
    open_tasks_open "$rows"
    mapfile -t level < <(open_tasks_descend "$rows")
  done
}

# open_tasks_walk_parallel: open_tasks_walk_serial, with each level's rows read in parallel.
open_tasks_walk_parallel() {
  local -a level=("")
  local rows
  while (( ${#level[@]} > 0 )); do
    rows=$(run_each_in_order open_tasks_page "${level[@]}") || return $?
    open_tasks_open "$rows"
    mapfile -t level < <(open_tasks_descend "$rows")
  done
}

# open_task_ids: print the ids of the open tasks, one per line, in walk order. A walk that may start again (tree-read.sh)
# does so from the roots, up to OPEN_TASKS_MAX_WALKS walks; the walk that completes is the one printed. Any other failure
# returns 1 after its message.
open_task_ids() {
  local attempt status=0 ids reason
  for (( attempt = 1; attempt <= OPEN_TASKS_MAX_WALKS; attempt++ )); do
    if (( attempt > 1 )); then
      reason=$(tree_read_reason "$status") || return 1
      printf 'cannot read the open tasks: %s; restarting from the roots\n' "$reason" >&2
    fi
    status=0
    if launch_parallel_on; then
      ids=$(open_tasks_walk_parallel) || status=$?
    else
      ids=$(open_tasks_walk_serial) || status=$?
    fi
    if (( status == 0 )); then
      [[ -z $ids ]] || printf '%s\n' "$ids"
      return 0
    fi
    tree_read_may_restart "$status" || return 1
  done
  reason=$(tree_read_reason "$status") || return 1
  printf 'cannot read the open tasks: %s on the last of %d walks; no owner was read\n' \
    "$reason" "$OPEN_TASKS_MAX_WALKS" >&2
  return 1
}

# open_session_dirs <sessions>: read the open task ids on stdin, one per line, and print the session directory of each
# that exists, as `<sessions>/<task id>`. A task whose directory is missing holds no run record to read.
open_session_dirs() {
  local sessions=$1 task_id
  while IFS= read -r task_id; do
    [[ -n $task_id ]] || continue
    if [[ -e $sessions/$task_id ]]; then
      printf '%s\n' "$sessions/$task_id"
    fi
  done
}

# open_tagged_run_dirs <tag>... -- <session directory>...: print the run directories of the session directories that
# start with one of the tags, one per line. The find opens a session directory, its data directory and its runs
# directory. It prunes every other directory it meets, so no other directory beneath a session is opened, and it stops
# at the run directories, so no run's own contents are listed.
open_tagged_run_dirs() {
  local -a tags=() dirs=() name_terms=()
  local tag
  while [[ $1 != -- ]]; do
    tags+=("$1")
    shift
  done
  shift
  dirs=("$@")
  for tag in "${tags[@]}"; do
    name_terms+=(-o -name "$tag*")
  done
  find "${dirs[@]}" -mindepth 1 -maxdepth 3 \
    \( ! -path '*/data' ! -path '*/data/runs' ! -path '*/data/runs/*' -prune \) -o \
    \( -type d -path '*/data/runs/*' '(' "${name_terms[@]:1}" ')' -print \)
}
