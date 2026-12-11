#!/usr/bin/env bash
# The build host sweep: removes each build host tree that the retention age or the immediate-removal rule selects, and
# logs each kept tree with its reason.
#
# Sourced by run.sh after common.sh, build-hosts.sh and closed-trees.sh. The run-side decision is in this file: which trees
# to ask each build host about, and what each answer does. The build host's age and removal checks are in remote-exec.pl,
# and the entry-listing check is in closed-trees.sh. run.sh calls remote_run_sweep_hosts for --dry-run and --sweep, and for
# a command when ENABLE_HOURLY_TREE_SWEEP is 0. A failed step exits the run with that step's status; 2 is this file's own
# check.

# The trees removed and kept by the sweep of every listed host. run.sh prints them for --sweep.
REMOTE_RUN_SWEEP_REMOVED=0
REMOTE_RUN_SWEEP_KEPT=0
# The trees a dry run selects on one host, and their allocated bytes.
dry_run_selected_count=0
dry_run_selected_bytes=0

# remote_run_sweep_hosts <dry run 0|1> <retention days> <sync root, or empty> <tree name, or empty>
#
# Sweeps the trees of every candidate build host (build-hosts.sh), in order, and totals the removed and kept counts. A host
# whose check shows a login link, or fails otherwise, is skipped and named, and the sweep goes on to the next host, so one
# host's approval does not hold up another host's trees. A host that answers gets its remote-exec copy and toolchain
# checked, then its sweep; a failure there stops the run with its status. The caller decides the exit from the skipped
# hosts (remote_run_exit_after_sweep).
remote_run_sweep_hosts() {
  local dry_run=$1 tree_retention_days=$2 sync_root=$3 tree_name=$4 host status
  REMOTE_RUN_SWEEP_REMOVED=0
  REMOTE_RUN_SWEEP_KEPT=0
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
    remote_run_refresh_remote_exec
    remote_run_toolchain_preflight
    remote_run_sweep "$dry_run" "$tree_retention_days" "$sync_root" "$tree_name"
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

# remote_run_sweep <dry run 0|1> <retention days> <sync root, or empty> <tree name, or empty>
#
# Sweeps the trees and owner records of REMOTE_RUN_HOST by name. The caller checks each recorded local root, then the build
# host decides under its owner lock whether the tree is removed. A current gone-root or closed-task tree takes the
# immediate-removal rule after the entry check; every other tree, including a legacy path-only record and a tree with
# no record, follows the retention age. Current records for other hosts stay untouched. A sync root and tree name come
# from a command's call, which checks that the build host's tree of that name belongs to the sync root; a sweep alone
# passes both empty.
remote_run_sweep() {
  local dry_run=$1 tree_retention_days=$2 sync_root=$3 tree_name=$4
  local base remote_tree_names remote_record_names remote_names remote_last_use_command remote_last_use_lines
  local remote_name listed root_reason entry_listing_digest remote_record_command owner_record status has_record
  local recorded_root root_state sweep_root_state outcome sweep_command sweep_now gib_tenths
  local -A last_use_epochs=()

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
  if remote_run_capture "find \"$base/tree-owners\" -mindepth 1 -maxdepth 1 -printf \"%f\\n\""; then
    remote_record_names=$REMOTE_RUN_OUTPUT
  else
    status=$?
    printf 'preflight: cannot list the build host tree owner records (status %s): %s\n' \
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

  while IFS= read -r remote_name; do
    [[ -n "$remote_name" ]] || continue
    if [[ ! "$remote_name" =~ ^[A-Za-z0-9._-]+$ ]]; then
      printf 'sweep: build host name is unsafe: %s\n' "$remote_name" >&2
      exit 2
    fi
    if grep -Fxq -- "$remote_name" <<< "$remote_tree_names"; then
      listed=1
    else
      listed=0
    fi
    root_reason=''
    entry_listing_digest='-'
    # An entry of any kind counts as a record, so a symlink or directory reaches the read and fails there.
    remote_record_command=$(remote_run_owner_record_query "$base/tree-owners/$remote_name")
    if remote_run_capture "$remote_record_command"; then
      owner_record=$REMOTE_RUN_OUTPUT
    else
      status=$?
      printf 'sweep: cannot read the local-root record for build host tree %s (status %s): %s\n' \
        "$remote_name" "$status" "$REMOTE_RUN_OUTPUT" >&2
      exit "$status"
    fi
    if [[ "$owner_record" == '__NO_LOCAL_ROOT_RECORD__' ]]; then
      # A name that only the record listing showed had its record removed since the listing: nothing is left.
      if (( listed == 0 )); then
        continue
      fi
      # A tree without a record has no recorded local root. The sweep applies its age rule alone, as for a live root.
      has_record=0
      recorded_root=''
      root_state=live
    else
      if ! remote_run_parse_owner_record "$owner_record"; then
        printf 'sweep: build host tree %s has an invalid owner record: %q\n' \
          "$remote_name" "$owner_record" >&2
        exit 2
      fi
      has_record=1
      recorded_root=$REMOTE_RUN_OWNER_ROOT
      if [[ "$REMOTE_RUN_OWNER_FORMAT" == current && "$REMOTE_RUN_OWNER_HOST" != "$REMOTE_RUN_CALLER_HOST" ]]; then
        printf 'sweep: kept build host tree %s owned by caller host %s; this caller host is %s\n' \
          "$remote_name" "$REMOTE_RUN_OWNER_HOST" "$REMOTE_RUN_CALLER_HOST" >&2
        REMOTE_RUN_SWEEP_KEPT=$((REMOTE_RUN_SWEEP_KEPT + 1))
        continue
      fi
      # remote-exec.pl applies the gone rule only to a current record, so a legacy record's root state changes nothing.
      if [[ -d "$recorded_root" ]]; then
        root_state=live
      else
        root_state=gone
      fi
      # A closed task's tree goes through the gone rule unless it holds a file that exists nowhere else. An already-gone
      # root gets the same file check. Only a current record reaches the gone rule, so a legacy record keeps the age
      # rule.
      if [[ "$REMOTE_RUN_OWNER_FORMAT" == current && "$root_state" == live ]] \
          && remote_run_root_is_closed "$recorded_root"; then
        root_reason=closed
      fi
      # A missing tree has no contents to protect; let the existing sweep drop its stale owner record. For an immediate
      # removal, pass the checked listing digest so remote-exec can reject contents that change before it removes them.
      if [[ "$REMOTE_RUN_OWNER_FORMAT" == current && "$listed" == 1 ]] \
          && { [[ "$root_state" == gone ]] || [[ "$root_reason" == closed ]]; }; then
        if remote_run_tree_keep_reason "$base/trees/$remote_name" "$recorded_root"; then
          :
        else
          status=$?
          printf 'sweep: failed to check build host tree %s before immediate removal (status %s): %s\n' \
            "$remote_name" "$status" "$REMOTE_RUN_OUTPUT" >&2
          exit "$status"
        fi
        if [[ -n "$REMOTE_RUN_KEEP_REASON" ]]; then
          printf 'sweep: kept build host tree %s because %s\n' "$remote_name" "$REMOTE_RUN_KEEP_REASON" >&2
          REMOTE_RUN_SWEEP_KEPT=$((REMOTE_RUN_SWEEP_KEPT + 1))
          continue
        fi
        entry_listing_digest=$REMOTE_RUN_ENTRY_LISTING_DIGEST
      fi
    fi
    sweep_root_state=$root_state
    if [[ -n "$root_reason" ]]; then
      sweep_root_state=gone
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
    remote_run_report_sweep_outcome "$remote_name" "$root_state" "$outcome" "$root_reason" "$tree_retention_days"
    if (( dry_run == 0 && has_record == 1 )) && [[ "$root_state" == live && "$remote_name" == "$tree_name" \
        && "$recorded_root" != "$sync_root" ]] && \
        [[ "$outcome" != removed-age:* && "$outcome" != removed-gone && "$outcome" != dropped \
        && "$outcome" != absent ]]; then
      printf 'sync: build host tree %s belongs to local directory %s, not %s\n' \
        "$remote_name" "$recorded_root" "$sync_root" >&2
      exit 2
    fi
  done <<< "$remote_names"

  if (( dry_run )); then
    gib_tenths=$(((dry_run_selected_bytes * 10 + 536870912) / 1073741824))
    printf 'dry-run: selected %s trees, %s allocated bytes (%s.%s GiB)\n' \
      "$dry_run_selected_count" "$dry_run_selected_bytes" "$((gib_tenths / 10))" "$((gib_tenths % 10))"
  fi
}
