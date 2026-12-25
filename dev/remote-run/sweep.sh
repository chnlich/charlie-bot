#!/usr/bin/env bash
# The build host sweep: removes each build host tree that today's rules select, keeps every other tree with its reason,
# and then makes room on each swept host up to the floor.
#
# Sourced by run.sh after common.sh, build-hosts.sh, build-dirs.sh and closed-trees.sh. The run side decides with
# sweep-plan.pl, which reads the build host's state once and the listing of the immediate-removal trees once, and the
# build host decides each tree it is given with remote-exec.sweep.pl. A sweep therefore makes a fixed number of calls
# however many trees there are: one state read, one listing and one batch, plus the room. No per-tree process runs in
# bash.
#
# The sweep has a time budget, REMOTE_RUN_SWEEP_BUDGET_SECS, counted from its start (run.sh sets it). The closed task
# roots are read first, within REMOTE_RUN_CLOSED_READ_LIMIT_SECS and never past the budget (closed-trees.sh). Each host
# then gets an equal part of the budget that is left: the time left divided by the hosts still to do, this one included,
# so a slow host leaves each later host its part. The listing may use REMOTE_RUN_SWEEP_LIST_PERCENT of the host's part
# and the batch REMOTE_RUN_SWEEP_TREE_PERCENT of it. A call stops before the tree after the one that passed its share,
# and always handles its first tree. Each host's room runs after its trees, also when they failed or were cut short, and
# gets the same part of what is then left. It removes the build directories of the finished trees (a closed task or a
# gone local root), also of a tree that is kept for its uncommitted entries or that the tree part did not reach. The
# trees a call reached have their owner records touched, so the next sweep, which reads the owner records oldest first,
# reaches the trees this one did not. A wait for the tree owner lock, in a batch or in a room, ends at the budget of its
# call too: a tree whose wait reaches it is not reached, the call stops there, and the sweep names the host on stderr once
# and in its result line.
#
# The rules that select a tree are the ones the sweep has always had: sweep-plan.pl applies the run-side part, and
# remote-exec.pl's sweep_build_tree applies the build host part with the activity lock, the in-use check and the checks
# before a removal.

REMOTE_RUN_SWEEP_LIST_PERCENT=40
REMOTE_RUN_SWEEP_TREE_PERCENT=70
# The counts and texts of the last sweep, for the result line that run.sh prints.
REMOTE_RUN_SWEEP_REMOVED=0
REMOTE_RUN_SWEEP_KEPT=0
REMOTE_RUN_SWEEP_UNDECIDED=0
REMOTE_RUN_SWEEP_ROOM=''
REMOTE_RUN_SWEEP_ROOM_CUT=0
# The first host whose tree owner lock stayed held to a call's budget, or empty; run.sh names it in the result line.
REMOTE_RUN_SWEEP_LOCK_HOST=''
# The first failure of a tree part, which run.sh exits with after the room of every host.
REMOTE_RUN_SWEEP_STATUS=0
# The clock at the sweep's start, at the start and end of the current host's part, and at the budget's end.
REMOTE_RUN_SWEEP_STARTED=0
REMOTE_RUN_SWEEP_HOST_STARTED=0
REMOTE_RUN_SWEEP_HOST_END=0
REMOTE_RUN_SWEEP_BUDGET_END=0
REMOTE_RUN_SWEEP_LEFT=0
# The finished trees of the current host, one name per line: a closed task or a gone local root.
REMOTE_RUN_SWEEP_FINISHED=''
# The trees a dry run selects on the hosts, and their allocated bytes.
dry_run_selected_count=0
dry_run_selected_bytes=0

# remote_run_sweep_hosts <dry run 0|1> <retention days> <sync root, or empty> <tree name, or empty> <make room 0|1>
#
# Sweeps the trees of every candidate build host (build-hosts.sh) in order, and makes room on each swept host when
# make room is 1; a dry run lists what that room would remove. The closed task roots are read once for the run, before any removal: a
# failed read stops the run with its status, and a read cut at its limit leaves the closed roots unknown
# (closed-trees.sh). A host whose check fails is skipped and named. A host whose tree part fails keeps its failure in
# REMOTE_RUN_SWEEP_STATUS and still gets its room, so the room of a slow or failing sweep is made. A host that asks for
# a Tailscale approval is skipped at any step. Returns REMOTE_RUN_SWEEP_STATUS.
remote_run_sweep_hosts() {
  local dry_run=$1 tree_retention_days=$2 sync_root=$3 tree_name=$4 make_room=$5 host status index
  local hosts_left
  REMOTE_RUN_SWEEP_REMOVED=0
  REMOTE_RUN_SWEEP_KEPT=0
  REMOTE_RUN_SWEEP_UNDECIDED=0
  REMOTE_RUN_SWEEP_ROOM=''
  REMOTE_RUN_SWEEP_ROOM_CUT=0
  REMOTE_RUN_SWEEP_LOCK_HOST=''
  REMOTE_RUN_SWEEP_STATUS=0
  REMOTE_RUN_SWEEP_STARTED=$(date +%s)
  REMOTE_RUN_SWEEP_BUDGET_END=$(( REMOTE_RUN_SWEEP_STARTED + REMOTE_RUN_SWEEP_BUDGET_SECS ))
  remote_run_read_closed_roots || remote_run_exit_step "$?"
  remote_run_candidate_hosts
  for (( index = 0; index < ${#REMOTE_RUN_CANDIDATES[@]}; index++ )); do
    host=${REMOTE_RUN_CANDIDATES[index]}
    hosts_left=$(( ${#REMOTE_RUN_CANDIDATES[@]} - index ))
    REMOTE_RUN_HOST=$host
    REMOTE_RUN_SWEEP_FINISHED=''
    REMOTE_RUN_SWEEP_HOST_STARTED=$(date +%s)
    REMOTE_RUN_SWEEP_HOST_END=$(( REMOTE_RUN_SWEEP_HOST_STARTED \
      + $(sweep_room_share "$REMOTE_RUN_SWEEP_BUDGET_END" "$REMOTE_RUN_SWEEP_HOST_STARTED" "$hosts_left") ))
    printf 'remote-run: sweeping build host %s\n' "$host" >&2
    status=0
    remote_run_check_host || status=$?
    if (( status != 0 )); then
      remote_run_skip_host "$host" "$status"
      continue
    fi
    remote_run_refresh_remote_exec || remote_run_exit_step "$?"
    remote_run_toolchain_preflight
    status=0
    remote_run_sweep_tree "$dry_run" "$tree_retention_days" "$sync_root" "$tree_name" || status=$?
    if (( status == REMOTE_RUN_TAILSCALE_STATUS )); then
      remote_run_skip_host "$host" "$status"
      continue
    fi
    if (( status != 0 && REMOTE_RUN_SWEEP_STATUS == 0 )); then
      REMOTE_RUN_SWEEP_STATUS=$status
    fi
    if (( make_room == 1 && REMOTE_RUN_MIN_FREE_GIB > 0 )); then
      remote_run_sweep_make_room "$host" "$tree_name" "$hosts_left" "$dry_run"
    fi
  done
  return "$REMOTE_RUN_SWEEP_STATUS"
}

# remote_run_sweep_make_room <host> <tree name, or empty> <hosts still to do, this one included> <dry run 0|1>
#
# Makes room on one host with its part of the budget that is left (sweep_room_share): the finished trees' build
# directories go, then the least recently used ones up to the floor. A dry run prints them instead. A Tailscale approval
# skips the host. The room's floor state and its cut are kept for the result line. Its owner lock waits end at the part's
# end.
remote_run_sweep_make_room() {
  local host=$1 tree_name=$2 hosts_left=$3 dry_run=$4 mode=delete status=0 floor_state='floor not reached'
  local finished
  if (( dry_run )); then
    mode=dry-run
  fi
  REMOTE_RUN_SWEEP_LEFT=$(sweep_room_share "$REMOTE_RUN_SWEEP_BUDGET_END" "$(date +%s)" "$hosts_left")
  finished=$(mktemp) || remote_run_fail 'sweep: cannot make the list of finished trees'
  printf '%s' "$REMOTE_RUN_SWEEP_FINISHED" > "$finished"
  remote_run_make_room "$host" "$mode" "$REMOTE_RUN_MIN_FREE_GIB" "${tree_name:--}" "$REMOTE_RUN_SWEEP_LEFT" budget \
    "$finished" || status=$?
  rm -f -- "$finished"
  if (( status == REMOTE_RUN_TAILSCALE_STATUS )); then
    remote_run_skip_host "$host" "$status"
    return 0
  fi
  if (( dry_run )); then
    printf 'dry-run: build directories of build host %s:\n%s\n' "$host" "$REMOTE_RUN_OUTPUT"
    return 0
  fi
  if (( REMOTE_RUN_ROOM_LOCK_HELD == 1 )); then
    remote_run_sweep_lock_stop "$host"
  fi
  if (( status == 0 )); then
    floor_state='floor reached'
  fi
  local free_gib=$(( REMOTE_RUN_ROOM_FREE_KIB / 1048576 ))
  REMOTE_RUN_SWEEP_ROOM+="${REMOTE_RUN_SWEEP_ROOM:+; }removed $REMOTE_RUN_ROOM_REMOVED build directories, "
  REMOTE_RUN_SWEEP_ROOM+="free $free_gib GiB on $host, $floor_state"
  if (( REMOTE_RUN_ROOM_CUT )); then
    REMOTE_RUN_SWEEP_ROOM_CUT=1
  fi
}

# remote_run_sweep_lock_stop <host>: a call's wait for the tree owner lock stayed held to its budget on $host. The first
# such stop of a sweep names the host on stderr and is kept for the result line; later stops say nothing more.
remote_run_sweep_lock_stop() {
  local host=$1
  if [[ -n "$REMOTE_RUN_SWEEP_LOCK_HOST" ]]; then
    return 0
  fi
  REMOTE_RUN_SWEEP_LOCK_HOST=$host
  printf 'sweep: build host %s: the tree owner lock stayed held past the sweep budget, so the sweep stopped there\n' \
    "$host" >&2
}

# Sets REMOTE_RUN_SWEEP_LEFT to the seconds left until the share of the current host's part that $1 percent gives
# (sweep_share_end). A share that has ended leaves 0.
remote_run_sweep_left() {
  local percent=$1 now end
  now=$(date +%s)
  end=$(sweep_share_end "$REMOTE_RUN_SWEEP_HOST_STARTED" "$REMOTE_RUN_SWEEP_HOST_END" "$percent")
  if (( end > now )); then
    REMOTE_RUN_SWEEP_LEFT=$(( end - now ))
  else
    REMOTE_RUN_SWEEP_LEFT=0
  fi
}

# remote_run_sweep_command <mode and arguments...>: the build host command that runs this checkout's remote-exec program
# with the arguments, in the remote base.
remote_run_sweep_command() {
  local argument
  printf 'REMOTE_RUN_REMOTE_BASE="%s" exec "%s/%s"' "$REMOTE_RUN_REMOTE_BASE" "$(remote_run_base_path)" \
    "$REMOTE_RUN_EXEC_NAME"
  for argument in "$@"; do
    printf ' %q' "$argument"
  done
}

# Reads the build host's state into the file $1 in one call: "D <name>" for each tree directory, "O <name> <mtime>
# <record>" for each owner record, and "L <name> <epoch>" for each last-use record.
remote_run_sweep_state() {
  local state_file=$1 status=0
  remote_run_capture "$(remote_run_sweep_command --sweep-state)" || status=$?
  if (( status != 0 )); then
    if (( status != REMOTE_RUN_TAILSCALE_STATUS )); then
      printf 'sweep: cannot read the state of build host %s (status %s): %s\n' "$REMOTE_RUN_HOST" "$status" \
        "$REMOTE_RUN_OUTPUT" >&2
    fi
    return "$status"
  fi
  # $(...) has dropped the output's final newline, and an empty state is an empty file. sweep-plan.pl reads a last line
  # without its newline and fails on a blank line, so the state gets no newline of its own.
  printf '%s' "$REMOTE_RUN_OUTPUT" > "$state_file"
}

# remote_run_list_trees <input file> <listing file> <budget seconds> <dry run 0|1>
#
# Lists the immediate-removal trees named by the input file's "<live|gone>TAB<name>" lines in one call, into the listing
# file. A call that fails or stops early leaves the trees it did not finish without a complete block, and keep then
# keeps those trees. Returns the call's status.
remote_run_list_trees() {
  local input=$1 listing=$2 budget=$3 dry_run=$4 status=0
  remote_run_capture "$(remote_run_sweep_command --sweep-list "$REMOTE_RUN_CALLER_HOST" "$budget" "$dry_run")" \
    "$input" || status=$?
  printf '%s\n' "$REMOTE_RUN_OUTPUT" > "$listing"
  if (( status != 0 && status != REMOTE_RUN_TAILSCALE_STATUS )); then
    printf 'sweep: the listing call to build host %s failed (status %s)\n' "$REMOTE_RUN_HOST" "$status" >&2
  fi
  return "$status"
}

# remote_run_sweep_batch <dry run 0|1> <retention days> <budget seconds> <input file> <output file>
#
# Decides and removes the trees of the input file's "<name>TAB<root state>TAB<digest or ->" lines in one call. The
# output file gets "<name>TAB<outcome>" lines, then "done", or "cut" when the budget ended the call. Returns the call's
# status.
remote_run_sweep_batch() {
  local dry_run=$1 tree_retention_days=$2 budget=$3 input=$4 output=$5 status=0
  remote_run_capture "$(remote_run_sweep_command --sweep-batch "$REMOTE_RUN_CALLER_HOST" "$budget" \
    "$tree_retention_days" "$dry_run")" "$input" || status=$?
  printf '%s\n' "$REMOTE_RUN_OUTPUT" > "$output"
  if (( status != 0 && status != REMOTE_RUN_TAILSCALE_STATUS )); then
    printf 'sweep: the batch call to build host %s failed (status %s)\n' "$REMOTE_RUN_HOST" "$status" >&2
  fi
  return "$status"
}

# Adds a tree to the counts of the result line: removed, kept, or none for a tree that is absent or dropped.
remote_run_sweep_count() {
  case "$1" in
    removed) REMOTE_RUN_SWEEP_REMOVED=$((REMOTE_RUN_SWEEP_REMOVED + 1)) ;;
    kept) REMOTE_RUN_SWEEP_KEPT=$((REMOTE_RUN_SWEEP_KEPT + 1)) ;;
    none) ;;
  esac
}

# remote_run_sweep_keep <tree name> <base64 reason>: prints a kept tree from the run side's listing check.
remote_run_sweep_keep() {
  local name=$1 reason
  reason=$(base64 -d <<< "$2")
  printf 'sweep: kept build host tree %s because %s\n' "$name" "$reason" >&2
  remote_run_sweep_count kept
}

# remote_run_report_sweep_outcome <name> <root state> <outcome> <root reason> <retention days>
#
# Prints one tree's outcome from remote-exec.pl's batch, and counts it. A closed task's tree names its closed task in
# the immediate-removal messages. An outcome that remote-exec.pl does not define ends the run.
remote_run_report_sweep_outcome() {
  local name=$1 root_state=$2 outcome=$3 root_reason=$4 tree_retention_days=$5
  local gone_reason='its recorded local directory is gone' selected_bytes process reason local_root_state
  if [[ "$root_reason" == closed ]]; then
    gone_reason='its task is closed'
  fi
  case "$outcome" in
    removed-gone)
      printf 'sweep: removed build host tree %s because %s\n' "$name" "$gone_reason" >&2
      remote_run_sweep_count removed
      ;;
    removed-age:*)
      printf 'sweep: removed build host tree %s because it was last used more than %s days ago\n' \
        "$name" "$tree_retention_days" >&2
      remote_run_sweep_count removed
      ;;
    would-remove-gone:*|would-remove-age:*)
      selected_bytes=${outcome##*:}
      dry_run_selected_count=$((dry_run_selected_count + 1))
      dry_run_selected_bytes=$((dry_run_selected_bytes + selected_bytes))
      reason=$gone_reason
      if [[ "$outcome" == would-remove-age:* ]]; then
        reason="it was last used more than $tree_retention_days days ago"
      fi
      printf 'dry-run: selected build host tree %s because %s (%s allocated bytes)\n' \
        "$name" "$reason" "$selected_bytes"
      remote_run_sweep_count removed
      ;;
    would-drop)
      printf 'dry-run: would drop the owner record of build host tree %s because the tree is missing\n' "$name"
      ;;
    dropped)
      local_root_state='is gone'
      if [[ "$root_state" == live ]]; then
        local_root_state='still exists'
      fi
      printf 'sweep: dropped the owner record of build host tree %s because the tree is missing; ' "$name" >&2
      printf 'its recorded local directory %s\n' "$local_root_state" >&2
      ;;
    absent)
      ;;
    kept|kept-young|kept-foreign)
      remote_run_sweep_count kept
      ;;
    kept-dirty)
      printf 'sweep: kept build host tree %s because it has uncommitted changes\n' "$name" >&2
      remote_run_sweep_count kept
      ;;
    kept-locked)
      printf 'sweep: kept build host tree %s because its activity lock is held\n' "$name" >&2
      remote_run_sweep_count kept
      ;;
    kept-in-use:*)
      process=${outcome#kept-in-use:}
      printf 'sweep: kept build host tree %s because process %s uses it\n' "$name" "$process" >&2
      remote_run_sweep_count kept
      ;;
    kept-bench)
      printf 'sweep: kept build host tree %s because a bench holds the bench lock\n' "$name" >&2
      remote_run_sweep_count kept
      ;;
    kept-changed)
      printf 'sweep: kept build host tree %s because its untracked or uncommitted entries changed after the safety '\
'check\n' "$name" >&2
      remote_run_sweep_count kept
      ;;
    *)
      remote_run_fail "sweep: build host tree $name returned an unknown outcome: $outcome"
      ;;
  esac
}

# remote_run_sweep_tree <dry run 0|1> <retention days> <sync root, or empty> <tree name, or empty>
#
# Sweeps the trees of REMOTE_RUN_HOST: the state read, the listing of the immediate-removal trees, the batch of the
# trees that are left, and the outcome of each tree. The scratch directory is removed on return. Returns the status
# of the first failed call or check, and 86 for a Tailscale approval.
remote_run_sweep_tree() {
  local tmp status=0
  dry_run_selected_count=0
  dry_run_selected_bytes=0
  tmp=$(mktemp -d) || return 2
  remote_run_sweep_decide "$tmp" "$@" || status=$?
  rm -rf -- "$tmp"
  if [[ "$1" == 1 ]]; then
    remote_run_sweep_dry_total
  fi
  return "$status"
}

# Prints the dry run's total for the host: the allocated bytes, then their GiB to two decimals, truncated.
remote_run_sweep_dry_total() {
  local gib_whole gib_part
  gib_whole=$(( dry_run_selected_bytes / 1073741824 ))
  gib_part=$(( (dry_run_selected_bytes % 1073741824) * 100 / 1073741824 ))
  printf 'dry-run: selected %s trees, %s allocated bytes (%s.%02d GiB)\n' "$dry_run_selected_count" \
    "$dry_run_selected_bytes" "$gib_whole" "$gib_part"
}

# remote_run_sweep_decide <scratch dir> <dry run 0|1> <retention days> <sync root, or empty> <tree name, or empty>
#
# The decision of one host's trees. A tree that the listing or the budget did not reach is left undecided and counted.
# A sync-root mismatch for the command's tree ends the sweep with status 2 after the other trees are decided.
remote_run_sweep_decide() {
  local tmp=$1 dry_run=$2 tree_retention_days=$3 sync_root=$4 tree_name=$5
  local now status=0 tree_status=0 name mtime action state reason listing young root host record
  local digest root_state outcome recorded_root decided=0 undecided=0
  local -A plan_state=() plan_reason=() plan_root=() plan_record=() keep_status=() keep_digest_of=() keep_reason_of=()
  local -A outcome_of=()
  local -a batch_names=()

  printf '%s\n' "$REMOTE_RUN_CLOSED_ROOTS" > "$tmp/closed"
  remote_run_sweep_state "$tmp/state" || return $?
  now=$(date +%s)
  perl "$REMOTE_RUN_SCRIPT_DIR/sweep-plan.pl" plan --caller "$REMOTE_RUN_CALLER_HOST" --now "$now" \
    --retention "$tree_retention_days" --state "$tmp/state" --closed "$tmp/closed" > "$tmp/plan" || return 2

  : > "$tmp/list-input"
  while IFS=$'\t' read -r name mtime action state reason listing young root host record; do
    plan_state[$name]=$state
    plan_reason[$name]=$reason
    if [[ "$reason" == - ]]; then
      plan_reason[$name]=''
    fi
    plan_root[$name]=$root
    plan_record[$name]=$record
    if [[ "$action" == sweep && "$record" == 1 && ( "$state" == gone || "$reason" == closed ) ]]; then
      REMOTE_RUN_SWEEP_FINISHED+="$name"$'\n'
    fi
    if [[ "$action" == sweep && "$listing" == 1 ]]; then
      printf '%s\t%s\n' "$state" "$name" >> "$tmp/list-input"
    fi
  done < "$tmp/plan"

  if [[ -s "$tmp/list-input" ]]; then
    remote_run_sweep_left "$REMOTE_RUN_SWEEP_LIST_PERCENT"
    status=0
    remote_run_list_trees "$tmp/list-input" "$tmp/listing" "$REMOTE_RUN_SWEEP_LEFT" "$dry_run" || status=$?
    if (( status == REMOTE_RUN_TAILSCALE_STATUS )); then
      return "$status"
    fi
    if (( status != 0 )); then
      tree_status=$status
    fi
  else
    : > "$tmp/listing"
  fi
  perl "$REMOTE_RUN_SCRIPT_DIR/sweep-plan.pl" keep --plan "$tmp/plan" --listing "$tmp/listing" > "$tmp/keep" || return 2
  while IFS=$'\t' read -r name keep_state keep_digest keep_reason_b64; do
    keep_status[$name]=$keep_state
    keep_digest_of[$name]=$keep_digest
    keep_reason_of[$name]=$keep_reason_b64
  done < "$tmp/keep"

  : > "$tmp/batch"
  while IFS=$'\t' read -r name mtime action state reason listing young root host record; do
    if [[ "$action" == foreign ]]; then
      printf 'sweep: kept build host tree %s owned by caller host %s; this caller host is %s\n' \
        "$name" "$host" "$REMOTE_RUN_CALLER_HOST" >&2
      outcome_of[$name]=kept-foreign
      remote_run_sweep_count kept
      continue
    fi
    if [[ "$action" != sweep ]]; then
      continue
    fi
    root_state=$state
    if [[ "$reason" != - ]]; then
      root_state=closed
    fi
    digest='-'
    if [[ "$listing" == 1 ]]; then
      case "${keep_status[$name]-}" in
        ''|undecided)
          undecided=$((undecided + 1))
          continue
          ;;
        keep)
          outcome_of[$name]=kept
          remote_run_sweep_keep "$name" "${keep_reason_of[$name]}"
          continue
          ;;
        ready)
          digest=${keep_digest_of[$name]}
          ;;
        *)
          remote_run_fail "sweep: the listing check of build host tree $name has an unknown status: \
${keep_status[$name]}"
          ;;
      esac
    fi
    if [[ "$young" == 1 ]]; then
      outcome_of[$name]=kept-young
      remote_run_sweep_count kept
      continue
    fi
    printf '%s\t%s\t%s\n' "$name" "$root_state" "$digest" >> "$tmp/batch"
    batch_names+=("$name")
  done < "$tmp/plan"

  if (( ${#batch_names[@]} > 0 )); then
    remote_run_sweep_left "$REMOTE_RUN_SWEEP_TREE_PERCENT"
    status=0
    remote_run_sweep_batch "$dry_run" "$tree_retention_days" "$REMOTE_RUN_SWEEP_LEFT" "$tmp/batch" "$tmp/outcomes" \
      || status=$?
    if (( status == REMOTE_RUN_TAILSCALE_STATUS )); then
      return "$status"
    fi
    if (( status != 0 )); then
      tree_status=$status
    fi
  else
    : > "$tmp/outcomes"
  fi
  while IFS=$'\t' read -r name outcome; do
    if [[ -z "$outcome" ]]; then
      continue
    fi
    if [[ "$outcome" == lock-held ]]; then
      remote_run_sweep_lock_stop "$REMOTE_RUN_HOST"
      continue
    fi
    decided=$((decided + 1))
    outcome_of[$name]=$outcome
    if [[ "$outcome" == error:* ]]; then
      printf 'sweep: failed to decide build host tree %s (status %s)\n' "$name" "${outcome#error:}" >&2
      tree_status=2
      remote_run_sweep_count kept
      continue
    fi
    remote_run_report_sweep_outcome "$name" "${plan_state[$name]}" "$outcome" "${plan_reason[$name]}" \
      "$tree_retention_days"
  done < "$tmp/outcomes"
  undecided=$(( undecided + ${#batch_names[@]} - decided ))
  REMOTE_RUN_SWEEP_UNDECIDED=$(( REMOTE_RUN_SWEEP_UNDECIDED + undecided ))

  # A command's tree must belong to its local directory: a live-root tree of another root that the batch decided and
  # kept ends the run. A tree that was removed, dropped, kept by its listing, kept for another caller host, or not
  # reached is not checked here; the command's own tree check still refuses it.
  if (( dry_run == 0 )) && [[ -n "$tree_name" && "${plan_record[$tree_name]-}" == 1 \
      && "${plan_state[$tree_name]-}" == live ]]; then
    recorded_root=$(base64 -d <<< "${plan_root[$tree_name]}")
    outcome=${outcome_of[$tree_name]-}
    case "$outcome" in
      ''|kept|kept-foreign|removed-*|dropped|absent) ;;
      *)
        if [[ "$recorded_root" != "$sync_root" ]]; then
          printf 'sync: build host tree %s belongs to local directory %s, not %s\n' \
            "$tree_name" "$recorded_root" "$sync_root" >&2
          tree_status=2
        fi
        ;;
    esac
  fi
  return "$tree_status"
}
