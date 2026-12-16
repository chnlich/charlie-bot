#!/usr/bin/env bash
# The build host sweep: removes each build host tree that the retention age or the immediate-removal rule selects, logs
# each kept tree with its reason, and then makes room on each swept host for the water level.
#
# Sourced by run.sh after common.sh, build-hosts.sh, build-dirs.sh and closed-trees.sh. The run-side decision is in this
# file: which trees to ask each build host about, and what each answer does. The build host's age and removal checks are
# in remote-exec.pl, and the entry-listing check is in closed-trees.sh. The sweep reads every owner record in one call
# and lists every tree that takes the immediate-removal rule in one call, so its calls grow only with the trees that
# receive a removal decision. run.sh calls remote_run_sweep_hosts for --dry-run and --sweep, and for a command when
# ENABLE_HOURLY_TREE_SWEEP is 0. Only --sweep and a command that needs room make room; a command without cargo sweeps its
# trees and leaves the build directories alone. A failed step exits the run with that step's status; 2 is this file's
# own check.

# The trees removed and kept by the sweep of every listed host. run.sh prints them for --sweep.
REMOTE_RUN_SWEEP_REMOVED=0
REMOTE_RUN_SWEEP_KEPT=0
# The room made on the first listed host, as text for the sweep's result line, when that host was swept and the floor is
# set.
REMOTE_RUN_SWEEP_ROOM=''
# The trees a dry run selects on one host, and their allocated bytes.
dry_run_selected_count=0
dry_run_selected_bytes=0
# The owner records of the build host by tree name: each record in base64, or "-" for an entry that is not a regular
# file.
declare -A REMOTE_RUN_OWNER_RECORDS=()
# The sweep state of the tree being decided, set by remote_run_tree_state.
TREE_ACTION=''
TREE_HAS_RECORD=0
TREE_RECORDED_ROOT=''
TREE_ROOT_STATE=live
TREE_ROOT_REASON=''
TREE_NEEDS_LISTING=0
TREE_OWNER_HOST=''

# remote_run_sweep_hosts <dry run 0|1> <retention days> <sync root, or empty> <tree name, or empty> <make room 0|1>
#
# Sweeps the trees of every candidate build host (build-hosts.sh), in order, and totals the removed and kept counts. A
# host whose check shows a login link, or fails otherwise, is skipped and named, and the sweep goes on to the next host,
# so one host's approval does not hold up another host's trees. A host that answers gets its remote-exec copy and
# toolchain checked, then its sweep, then, when make room is 1, the floor is set, and this is not a dry run, its room:
# the first listed host removes build directories to make room, and the other hosts only report their free space. A
# failure in a check stops the run with its status. The caller decides the exit from the skipped hosts
# (remote_run_exit_after_sweep).
remote_run_sweep_hosts() {
  local dry_run=$1 tree_retention_days=$2 sync_root=$3 tree_name=$4 make_room=$5 host status mode
  REMOTE_RUN_SWEEP_REMOVED=0
  REMOTE_RUN_SWEEP_KEPT=0
  REMOTE_RUN_SWEEP_ROOM=''
  REMOTE_RUN_SKIPPED=()
  REMOTE_RUN_SKIP_STATUS=0
  remote_run_candidate_hosts
  for host in "${REMOTE_RUN_CANDIDATES[@]}"; do
    REMOTE_RUN_HOST=$host
    printf 'remote-run: sweeping build host %s\n' "$host" >&2
    status=0
    remote_run_check_host || status=$?
    if (( status != 0 )); then
      remote_run_skip_host "$host" "$status"
      continue
    fi
    remote_run_refresh_remote_exec || remote_run_exit_step "$?"
    remote_run_toolchain_preflight
    remote_run_sweep "$dry_run" "$tree_retention_days" "$sync_root" "$tree_name"
    if (( dry_run == 0 && make_room == 1 && REMOTE_RUN_MIN_FREE_GIB > 0 )); then
      mode=read-only
      if [[ "$host" == "${REMOTE_RUN_HOSTS[0]}" ]]; then
        mode=delete
      fi
      status=0
      remote_run_make_room "$host" "$mode" "$REMOTE_RUN_MIN_FREE_GIB" "${tree_name:--}" || status=$?
      if (( status == REMOTE_RUN_TAILSCALE_STATUS )); then
        remote_run_skip_host "$host" "$status"
        continue
      fi
      if [[ "$mode" == delete ]]; then
        REMOTE_RUN_SWEEP_ROOM="removed $REMOTE_RUN_ROOM_REMOVED build directories, free"
        REMOTE_RUN_SWEEP_ROOM+=" $(( REMOTE_RUN_ROOM_FREE_KIB / 1048576 )) GiB on $host"
      fi
    fi
  done
}

# Prints one sweep outcome from remote-exec.pl, and adds a dry-run selection to the totals. Every outcome passes here,
# so an outcome that remote-exec.pl adds fails the run rather than passing silently. The retention age is the fourth
# argument's days, and the root reason is `closed` for a closed task's tree.
remote_run_report_sweep_outcome() {
  local name=$1 root_state=$2 outcome=$3 root_reason=$4 tree_retention_days=$5
  local selected_bytes process reason local_root_state gone_reason
  gone_reason='its recorded local directory is gone'
  if [[ "$root_reason" == closed ]]; then
    gone_reason='its task is closed'
  fi
  case "$outcome" in
    removed-gone)
      REMOTE_RUN_SWEEP_REMOVED=$((REMOTE_RUN_SWEEP_REMOVED + 1))
      printf 'sweep: removed build host tree %s because %s\n' "$name" "$gone_reason" >&2
      ;;
    removed-age:*)
      REMOTE_RUN_SWEEP_REMOVED=$((REMOTE_RUN_SWEEP_REMOVED + 1))
      printf 'sweep: removed build host tree %s because it was last used more than %s days ago\n' \
        "$name" "$tree_retention_days" >&2
      ;;
    would-remove-gone:*|would-remove-age:*)
      selected_bytes=${outcome##*:}
      dry_run_selected_count=$((dry_run_selected_count + 1))
      dry_run_selected_bytes=$((dry_run_selected_bytes + selected_bytes))
      if [[ "$outcome" == would-remove-gone:* ]]; then
        reason=$gone_reason
      else
        reason="it was last used more than $tree_retention_days days ago"
      fi
      printf 'dry-run: selected build host tree %s because %s (%s allocated bytes)\n' \
        "$name" "$reason" "$selected_bytes"
      ;;
    would-drop)
      printf 'dry-run: would drop the owner record of build host tree %s because the tree is missing\n' "$name"
      ;;
    dropped)
      if [[ "$root_state" == live ]]; then
        local_root_state='still exists'
      else
        local_root_state='is gone'
      fi
      printf 'sweep: dropped the owner record of build host tree %s because the tree is missing; ' "$name" >&2
      printf 'its recorded local directory %s\n' "$local_root_state" >&2
      ;;
    absent)
      ;;
    kept|kept-young|kept-foreign)
      REMOTE_RUN_SWEEP_KEPT=$((REMOTE_RUN_SWEEP_KEPT + 1))
      ;;
    kept-dirty)
      REMOTE_RUN_SWEEP_KEPT=$((REMOTE_RUN_SWEEP_KEPT + 1))
      printf 'sweep: kept build host tree %s because it has uncommitted changes\n' "$name" >&2
      ;;
    kept-locked)
      REMOTE_RUN_SWEEP_KEPT=$((REMOTE_RUN_SWEEP_KEPT + 1))
      printf 'sweep: kept build host tree %s because its activity lock is held\n' "$name" >&2
      ;;
    kept-in-use:*)
      REMOTE_RUN_SWEEP_KEPT=$((REMOTE_RUN_SWEEP_KEPT + 1))
      process=${outcome#kept-in-use:}
      printf 'sweep: kept build host tree %s because process %s uses it\n' "$name" "$process" >&2
      ;;
    kept-changed)
      REMOTE_RUN_SWEEP_KEPT=$((REMOTE_RUN_SWEEP_KEPT + 1))
      reason='its untracked or uncommitted entries changed after the safety check'
      printf 'sweep: kept build host tree %s because %s\n' "$name" "$reason" >&2
      ;;
    *)
      printf 'sweep: build host tree %s returned an unknown outcome: %q\n' "$name" "$outcome" >&2
      exit 2
      ;;
  esac
}

# The build host command that prints every owner record of the base in $1 as "<name> <base64 record>", or "<name> -" for
# an entry that is not a regular file. One call reads them all.
remote_run_owner_records_command() {
  local base=$1
  cat <<EOF
find "$base/tree-owners" -mindepth 1 -maxdepth 1 2>/dev/null | while IFS= read -r f; do
  n=\${f##*/}
  if [ -f "\$f" ] && [ ! -L "\$f" ]; then printf '%s %s\n' "\$n" "\$(base64 -w0 < "\$f")"; \
  else printf '%s -\n' "\$n"; fi
done
EOF
}

# Sets the sweep state of one tree from its owner record, with no call to the build host. TREE_ACTION is skip (no
# record, and not listed, so nothing is left), foreign (a current record of another caller host), or sweep.
# TREE_NEEDS_LISTING is 1 when the tree takes the immediate-removal rule, whose listing remote_run_list_trees reads
# before the decision.
remote_run_tree_state() {
  local name=$1 listed=$2 record
  TREE_ACTION=sweep
  TREE_HAS_RECORD=0
  TREE_RECORDED_ROOT=''
  TREE_ROOT_STATE=live
  TREE_ROOT_REASON=''
  TREE_NEEDS_LISTING=0
  TREE_OWNER_HOST=''
  if [[ ! -v "REMOTE_RUN_OWNER_RECORDS[$name]" ]]; then
    if (( listed == 0 )); then
      TREE_ACTION=skip
    fi
    return 0
  fi
  if [[ "${REMOTE_RUN_OWNER_RECORDS[$name]}" == '-' ]]; then
    printf 'sweep: cannot read the local-root record for build host tree %s (status 2): %s\n' \
      "$name" 'tree owner record is not a regular file' >&2
    exit 2
  fi
  record=$(printf '%s' "${REMOTE_RUN_OWNER_RECORDS[$name]}" | base64 -d)
  if ! remote_run_parse_owner_record "$record"; then
    printf 'sweep: build host tree %s has an invalid owner record: %q\n' "$name" "$record" >&2
    exit 2
  fi
  TREE_HAS_RECORD=1
  TREE_RECORDED_ROOT=$REMOTE_RUN_OWNER_ROOT
  TREE_OWNER_HOST=$REMOTE_RUN_OWNER_HOST
  if [[ "$REMOTE_RUN_OWNER_FORMAT" == current && "$REMOTE_RUN_OWNER_HOST" != "$REMOTE_RUN_CALLER_HOST" ]]; then
    TREE_ACTION=foreign
    return 0
  fi
  # remote-exec.pl applies the gone rule only to a current record, so a legacy record's root state changes nothing.
  if [[ -d "$TREE_RECORDED_ROOT" ]]; then
    TREE_ROOT_STATE=live
  else
    TREE_ROOT_STATE=gone
  fi
  # A closed task's tree goes through the gone rule unless it holds a file that exists nowhere else. An already-gone
  # root gets the same file check. Only a current record reaches the gone rule, so a legacy record keeps the age rule.
  if [[ "$REMOTE_RUN_OWNER_FORMAT" == current && "$TREE_ROOT_STATE" == live ]] \
      && remote_run_root_is_closed "$TREE_RECORDED_ROOT"; then
    TREE_ROOT_REASON=closed
  fi
  if [[ "$REMOTE_RUN_OWNER_FORMAT" == current && "$listed" == 1 ]] \
      && { [[ "$TREE_ROOT_STATE" == gone ]] || [[ -n "$TREE_ROOT_REASON" ]]; }; then
    TREE_NEEDS_LISTING=1
  fi
}

# remote_run_sweep <dry run 0|1> <retention days> <sync root, or empty> <tree name, or empty>
#
# Sweeps the trees and owner records of REMOTE_RUN_HOST by name. The owner records are read in one call, and the trees
# that take the immediate-removal rule are listed in one more. Then the caller checks each recorded local root, and the
# build host decides under its owner lock whether each tree is removed. A current gone-root or closed-task tree takes
# the immediate-removal rule after the entry check; every other tree, including a legacy path-only record and a tree
# with no record, follows the retention age. Current records for other hosts stay untouched. A sync root and tree name
# come from a command's call, which checks that the build host's tree of that name belongs to the sync root; a sweep
# alone passes both empty.
remote_run_sweep() {
  local dry_run=$1 tree_retention_days=$2 sync_root=$3 tree_name=$4
  local base remote_tree_names remote_record_names remote_names remote_last_use_command remote_last_use_lines
  local remote_name listed entry_listing_digest status outcome sweep_command sweep_now gib_tenths sweep_root_state
  local record_name record_encoded
  local -A last_use_epochs=()
  local -a listing_args=()
  # The root decision of each tree, as the first pass took it. The second pass uses it, so a local root that changes
  # between the passes cannot ask for a listing that was never read.
  local -A decided_root_state=() decided_root_reason=() decided_needs_listing=()

  dry_run_selected_count=0
  dry_run_selected_bytes=0

  # The closed task roots are read before the sweep, so a sweep that cannot read them removes nothing.
  remote_run_read_closed_roots
  base=$(remote_run_base_path)

  if remote_run_capture "find \"$base/trees\" -mindepth 1 -maxdepth 1 -type d -printf \"%f\\n\""; then
    remote_tree_names=$REMOTE_RUN_OUTPUT
  else
    status=$?
    printf 'preflight: cannot list the build host trees (status %s): %s\n' "$status" "$REMOTE_RUN_OUTPUT" >&2
    exit "$status"
  fi
  if remote_run_capture "$(remote_run_owner_records_command "$base")"; then
    remote_record_names=''
    REMOTE_RUN_OWNER_RECORDS=()
    while read -r record_name record_encoded; do
      [[ -n "$record_name" ]] || continue
      REMOTE_RUN_OWNER_RECORDS[$record_name]=$record_encoded
      remote_record_names+="$record_name"$'\n'
    done <<< "$REMOTE_RUN_OUTPUT"
  else
    status=$?
    printf 'preflight: cannot read the build host tree owner records (status %s): %s\n' \
      "$status" "$REMOTE_RUN_OUTPUT" >&2
    exit "$status"
  fi
  remote_names=$(printf '%s\n%s\n' "$remote_tree_names" "$remote_record_names" | sort -u)

  # One read of every tree's last-use record. A live-root tree whose record is younger than the retention age is kept
  # without a sweep call, because remote-exec.pl would answer kept-young for it. Every other tree, a tree without a
  # record, and a tree whose recorded root is gone still goes to remote-exec.pl, which decides it under the owner lock.
  remote_last_use_command="if [[ -d \"$base/tree-last-use\" ]]; then \
  for f in \"$base/tree-last-use\"/*; do \
  [[ -f \"\$f\" ]] && printf '%s %s\\n' \"\${f##*/}\" \"\$(cat -- \"\$f\")\"; done; fi"
  if remote_run_capture "$remote_last_use_command"; then
    remote_last_use_lines=$REMOTE_RUN_OUTPUT
  else
    status=$?
    printf 'preflight: cannot read the build host tree last-use records (status %s): %s\n' \
      "$status" "$REMOTE_RUN_OUTPUT" >&2
    exit "$status"
  fi
  local last_use_name last_use_epoch
  while read -r last_use_name last_use_epoch; do
    [[ -n "$last_use_name" ]] || continue
    last_use_epochs[$last_use_name]=$last_use_epoch
  done <<< "$remote_last_use_lines"
  sweep_now=$(date +%s)

  # The first pass decides which trees take the immediate-removal rule, and the one listing call reads them all.
  while IFS= read -r remote_name; do
    [[ -n "$remote_name" ]] || continue
    if [[ ! "$remote_name" =~ ^[A-Za-z0-9._-]+$ ]]; then
      printf 'sweep: build host name is unsafe: %s\n' "$remote_name" >&2
      exit 2
    fi
    listed=0
    if grep -Fxq -- "$remote_name" <<< "$remote_tree_names"; then
      listed=1
    fi
    remote_run_tree_state "$remote_name" "$listed"
    decided_root_state[$remote_name]=$TREE_ROOT_STATE
    decided_root_reason[$remote_name]=$TREE_ROOT_REASON
    decided_needs_listing[$remote_name]=$TREE_NEEDS_LISTING
    if [[ "$TREE_NEEDS_LISTING" == 1 ]]; then
      listing_args+=("$TREE_ROOT_STATE" "$remote_name")
    fi
  done <<< "$remote_names"
  if (( ${#listing_args[@]} > 0 )); then
    remote_run_list_trees "$base" "${listing_args[@]}" || exit $?
  fi

  # The second pass decides each tree, and reports its outcome.
  while IFS= read -r remote_name; do
    [[ -n "$remote_name" ]] || continue
    listed=0
    if grep -Fxq -- "$remote_name" <<< "$remote_tree_names"; then
      listed=1
    fi
    remote_run_tree_state "$remote_name" "$listed"
    if [[ "$TREE_ACTION" == skip ]]; then
      continue
    fi
    if [[ "$TREE_ACTION" == foreign ]]; then
      printf 'sweep: kept build host tree %s owned by caller host %s; this caller host is %s\n' \
        "$remote_name" "$TREE_OWNER_HOST" "$REMOTE_RUN_CALLER_HOST" >&2
      REMOTE_RUN_SWEEP_KEPT=$((REMOTE_RUN_SWEEP_KEPT + 1))
      continue
    fi
    # The root decision is the first pass's, the one its listing was read for. A root that changed since then keeps it.
    TREE_ROOT_STATE=${decided_root_state[$remote_name]}
    TREE_ROOT_REASON=${decided_root_reason[$remote_name]}
    TREE_NEEDS_LISTING=${decided_needs_listing[$remote_name]}
    entry_listing_digest='-'
    if [[ "$TREE_NEEDS_LISTING" == 1 ]]; then
      # For an immediate removal, the checked listing digest goes to remote-exec, which rejects contents that change
      # before it removes them. The check prints its own reason, so a failed check exits with its status.
      remote_run_tree_keep_reason "$remote_name" "$TREE_RECORDED_ROOT" "$TREE_ROOT_STATE" || exit $?
      if [[ -n "$REMOTE_RUN_KEEP_REASON" ]]; then
        printf 'sweep: kept build host tree %s because %s\n' "$remote_name" "$REMOTE_RUN_KEEP_REASON" >&2
        REMOTE_RUN_SWEEP_KEPT=$((REMOTE_RUN_SWEEP_KEPT + 1))
        continue
      fi
      entry_listing_digest=$REMOTE_RUN_ENTRY_LISTING_DIGEST
    fi
    sweep_root_state=$TREE_ROOT_STATE
    if [[ -n "$TREE_ROOT_REASON" ]]; then
      sweep_root_state=closed
    fi
    if [[ "$sweep_root_state" == live && -n "${last_use_epochs[$remote_name]-}" ]] \
        && (( sweep_now - last_use_epochs[$remote_name] < tree_retention_days * 86400 )); then
      outcome=kept-young
    else
      sweep_command=$(remote_run_sweep_tree_command \
        "$REMOTE_RUN_CALLER_HOST" "$base/trees/$remote_name" "$sweep_root_state" "$tree_retention_days" "$dry_run" \
        "$entry_listing_digest")
      if remote_run_capture "$sweep_command"; then
        outcome=$REMOTE_RUN_OUTPUT
      else
        status=$?
        printf 'sweep: failed to sweep build host tree %s (status %s): %s\n' \
          "$remote_name" "$status" "$REMOTE_RUN_OUTPUT" >&2
        exit "$status"
      fi
    fi
    remote_run_report_sweep_outcome "$remote_name" "$TREE_ROOT_STATE" "$outcome" \
      "$TREE_ROOT_REASON" "$tree_retention_days"
    if (( dry_run == 0 && TREE_HAS_RECORD == 1 )) && [[ "$TREE_ROOT_STATE" == live && "$remote_name" == "$tree_name" \
        && "$TREE_RECORDED_ROOT" != "$sync_root" ]] && \
        [[ "$outcome" != removed-age:* && "$outcome" != removed-gone && "$outcome" != dropped \
        && "$outcome" != absent ]]; then
      printf 'sync: build host tree %s belongs to local directory %s, not %s\n' \
        "$remote_name" "$TREE_RECORDED_ROOT" "$sync_root" >&2
      exit 2
    fi
  done <<< "$remote_names"

  if (( dry_run )); then
    gib_tenths=$(((dry_run_selected_bytes * 10 + 536870912) / 1073741824))
    printf 'dry-run: selected %s trees, %s allocated bytes (%s.%s GiB)\n' \
      "$dry_run_selected_count" "$dry_run_selected_bytes" "$((gib_tenths / 10))" "$((gib_tenths % 10))"
  fi
}
