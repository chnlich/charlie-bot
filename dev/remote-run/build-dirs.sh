#!/usr/bin/env bash
# Making room on a build host for a build, the reason a host without room is skipped, and the dry-run listing of the
# build directories that a real run would remove.
#
# Sourced by run.sh, build-hosts.sh and sweep.sh after common.sh. The build host's remote-exec.pl --make-room mode
# decides each removal under its owner lock; this file sends the request and reads its summary line.
# remote_run.min_free_gib is the water level: a host has room when its free space reaches it.

# The budget in seconds of a command's room. A command has no sweep budget to share, so its request removes until the
# floor is reached; this budget ends a host's removals only after an hour of them.
REMOTE_RUN_COMMAND_ROOM_BUDGET_SECS=3600

# The answer of the last make-room request, set by remote_run_make_room from its summary line.
REMOTE_RUN_ROOM_FREE_KIB=''
REMOTE_RUN_ROOM_REMOVED=0
REMOTE_RUN_ROOM_IN_USE=0
REMOTE_RUN_ROOM_RECENT=0
REMOTE_RUN_ROOM_CUT=0
REMOTE_RUN_ROOM_LOCK_HELD=0

# The remote command that asks the build host to make room. The mode is delete (removes build directories), dry-run
# (lists them) or read-only (measures only). The own tree's name is "-" when the request is not for a build. The floor
# is sent in KiB, and the budget in seconds bounds the removals: the host stops before the next build directory once it
# has passed, but it always handles the first candidate, so a request with no budget left still makes progress. The
# owner lock wait is budget (ends at the budget's deadline) or unbounded (a command's wait, which has no deadline).
remote_run_make_room_command() {
  local mode=$1 floor_gib=$2 own=$3 budget=$4 owner_wait=$5
  printf 'REMOTE_RUN_REMOTE_BASE="%s" exec "%s/%s" --make-room "%s" "%s" "%s" "%s" "%s" "%s"' \
    "$REMOTE_RUN_REMOTE_BASE" "$(remote_run_base_path)" "$REMOTE_RUN_EXEC_NAME" \
    "$REMOTE_RUN_CALLER_HOST" "$(( floor_gib * 1048576 ))" "$own" "$mode" "$budget" "$owner_wait"
}

# Asks $host to make room for a floor of $floor_gib GiB. The request runs this checkout's remote-exec program there, so
# the program is synced to the host first. Returns 0 when the host has the floor, 1 when it does not, and 86 when ssh
# asks for a Tailscale approval at the make-room request. A login at the program sync ends the run with 86 and the stop
# text, as a step after the host choice does. Any other failure stops the run. Sets REMOTE_RUN_ROOM_FREE_KIB, the
# removed, in-use and recent counts, REMOTE_RUN_ROOM_CUT (1 when the budget ended the removals) and
# REMOTE_RUN_ROOM_LOCK_HELD (1 when the owner lock stayed held to the budget) from the summary line, the last line of
# the output.
remote_run_make_room() {
  local host=$1 mode=$2 floor_gib=$3 own=$4 budget=$5 owner_wait=$6 status=0 summary
  local answer_pattern='^make-room: (enough|short) free_kib=([0-9]+) removed=([0-9]+) in_use=([0-9]+)'
  answer_pattern+=' recent=([0-9]+) cut=([01]) lock=([01])$'
  REMOTE_RUN_HOST=$host
  remote_run_refresh_remote_exec || status=$?
  if (( status == REMOTE_RUN_TAILSCALE_STATUS )); then
    remote_run_exit_step "$status"
  fi
  if (( status != 0 )); then
    remote_run_fail "cannot sync the remote-exec program to build host $host (status $status)"
  fi
  if remote_run_capture "$(remote_run_make_room_command "$mode" "$floor_gib" "$own" "$budget" "$owner_wait")"; then
    status=0
  else
    status=$?
  fi
  if (( status == REMOTE_RUN_TAILSCALE_STATUS )); then
    return "$status"
  fi
  if (( status != 0 )); then
    remote_run_fail "the make-room request to build host $host failed (status $status): $REMOTE_RUN_OUTPUT"
  fi
  summary=$(printf '%s\n' "$REMOTE_RUN_OUTPUT" | tail -n 1)
  if [[ ! "$summary" =~ $answer_pattern ]]; then
    remote_run_fail "cannot read the make-room answer of build host $host: $REMOTE_RUN_OUTPUT"
  fi
  REMOTE_RUN_ROOM_FREE_KIB=${BASH_REMATCH[2]}
  REMOTE_RUN_ROOM_REMOVED=${BASH_REMATCH[3]}
  REMOTE_RUN_ROOM_IN_USE=${BASH_REMATCH[4]}
  REMOTE_RUN_ROOM_RECENT=${BASH_REMATCH[5]}
  REMOTE_RUN_ROOM_CUT=${BASH_REMATCH[6]}
  REMOTE_RUN_ROOM_LOCK_HELD=${BASH_REMATCH[7]}
  [[ ${BASH_REMATCH[1]} == enough ]]
}

# The reason a host without the floor is skipped, from the mode that asked it and the last answer. A read-only host
# removes nothing. A delete host names the build directories it kept: those in use and those used in the last 10
# minutes.
remote_run_room_reason() {
  local mode=$1 floor_gib=$2 free_gib kept=()
  free_gib=$(( REMOTE_RUN_ROOM_FREE_KIB / 1048576 ))
  if [[ $mode == read-only ]]; then
    printf 'free %s GiB < floor %s GiB, build directories are not removed on this host' "$free_gib" "$floor_gib"
    return 0
  fi
  printf 'free %s GiB < floor %s GiB, no build directory left to remove' "$free_gib" "$floor_gib"
  if (( REMOTE_RUN_ROOM_IN_USE > 0 )); then
    kept+=("$REMOTE_RUN_ROOM_IN_USE in use")
  fi
  if (( REMOTE_RUN_ROOM_RECENT > 0 )); then
    kept+=("$REMOTE_RUN_ROOM_RECENT used in the last 10 minutes")
  fi
  if (( ${#kept[@]} > 0 )); then
    local item text=''
    for item in "${kept[@]}"; do
      text+="${text:+, }$item"
    done
    printf ' (%s)' "$text"
  fi
}

# The dry run's listing: the build directories that a real run would remove on REMOTE_RUN_FIRST_HOST, the only host that
# a run removes from. Prints the host's lines and its summary, and removes nothing. The listing has the whole sweep
# budget, since a dry run has no tree part to share it with, and its owner lock wait ends at that budget.
remote_run_dry_run_listing() {
  local status=0
  remote_run_make_room "$REMOTE_RUN_FIRST_HOST" dry-run "$REMOTE_RUN_MIN_FREE_GIB" - "$REMOTE_RUN_SWEEP_BUDGET_SECS" \
    budget || status=$?
  if (( status == REMOTE_RUN_TAILSCALE_STATUS )); then
    remote_run_exit_step "$status"
  fi
  printf '%s\n' "$REMOTE_RUN_OUTPUT"
}
