# The readback's adoption of the runs that the old server's stop left: scripts/switch-server.sh sources this file, as it
# sources scripts/switch/live-runs.sh. It reads the switch's globals (RUNS_FILE, LOG, DIED_RUNS, OUTCOME_WAIT_S) and calls
# its home_helper, launch_has, own_failure, check_clock and log.
#
# The new server records the outcome of a run that ended during the switch in its post-port launch pass, which can run
# after the readback. So an ended run with no outcome recorded yet is waited for. The wait ends at the first of three
# signs: the run's outcome is recorded (`home-helper outcome`); the new server relaunches the run, which its launch log
# shows as worker_spawned for the run's thread (a worker's thread is its run id); or OUTCOME_WAIT_S passes from the
# wait's start. The runs wait together under that one bound. A run still without an outcome at the bound is judged as a
# run with no outcome, and it is logged with whether the recovery drained it (task_recovery_drained).

# run_process_ended PID PID_START: the process instance the run recorded has ended, so its pid may be free or belong to
# another process now.
run_process_ended() {
  [ "$(home_helper alive "$1" "$2")" = ended ]
}

# adopted: every live run recorded before the stop is accounted for by this launch's recovery. A run whose process still
# runs must have a task_recovery_resume line. A run whose process has ended is judged on its outcome (ended_run_verdict),
# and a run with no outcome yet is waited for (wait_for_outcomes). A death is logged and counted in DIED_RUNS without
# failing the readback: no switch back can adopt an ended run, so switch_forward keeps the new server and exits 4.
adopted() {
  local session_id run_id _ pid pid_start outcome
  local -a pending=()
  while IFS=$'\t' read -r _ session_id run_id _ pid pid_start; do
    if launch_has task_recovery_resume "run_id=$run_id"; then
      continue
    fi
    if ! run_process_ended "$pid" "$pid_start"; then
      log "readback: run $run_id was not adopted"
      return 1
    fi
    outcome="$(home_helper outcome "$session_id" "$run_id")" || {
      log "readback: cannot read the outcome of run $run_id"
      return 1
    }
    if [ -n "$outcome" ]; then
      ended_run_verdict "$session_id" "$run_id" "$outcome" || return 1
    else
      log "readback: run $run_id has no outcome recorded yet; waiting up to ${OUTCOME_WAIT_S}s for it"
      pending+=("$session_id"$'\t'"$run_id")
    fi
  done < "$RUNS_FILE"
  [ "${#pending[@]}" -gt 0 ] || return 0
  wait_for_outcomes "${pending[@]}"
}

# ended_run_verdict SESSION RUN OUTCOME: the verdict on a run whose process ended, from its outcome (empty when none is
# recorded). A success completes it. An end that the old server recorded before the stop (`ended-before-stop`), whatever
# the outcome, or a refusal that `own_failure` accepts — the session's retry, a refused review's later review of the
# same work, or `none` for a conditions check — accounts for it. Any other run died during the
# switch: the death is logged and counted.
ended_run_verdict() {
  local session_id=$1 run_id=$2 outcome=$3 ended facts kind successor
  if [ "$outcome" = success ]; then
    log "readback: run $run_id ended during the switch: outcome success"
    return 0
  fi
  # A recorded end carries an outcome and a quota end shows it failed, so neither can account for a run with none.
  if [ -n "$outcome" ]; then
    ended="$(home_helper ended-before-stop "$session_id" "$run_id" "$LOG")" || {
      log "readback: cannot read the records of run $run_id"
      return 1
    }
    if [ "$ended" = ended ]; then
      log "readback: run $run_id ended before the old server stopped: outcome $outcome"
      return 0
    fi
    facts="$(own_failure "$session_id" "$run_id")" || {
      log "readback: cannot read the records of run $run_id"
      return 1
    }
    if [ -n "$facts" ]; then
      read -r kind successor <<< "$facts"
      log "readback: run $run_id ended on its own failure during the switch: outcome $outcome, failure kind $kind," \
        "successor run $successor"
      return 0
    fi
  fi
  log "readback: run $run_id died during the switch: outcome ${outcome:-none recorded}"
  DIED_RUNS=$((DIED_RUNS + 1))
}

# wait_for_outcomes PENDING...: each argument is a session and a run id, tab-separated, for an ended run with no outcome
# yet. Each round reads every pending run's outcome and whether the new server relaunched it. A run that shows either
# is judged, or is accounted for, and leaves the wait. Once OUTCOME_WAIT_S has passed from the wait's start, the runs
# still pending are judged with no outcome. A round can run past the bound by one outcome read per manager turn, since
# that read waits up to the helper's own 10 s for the turn's finish record.
wait_for_outcomes() {
  local start end session_id run_id outcome entry drained
  local -a pending=("$@") round=()
  start=$(check_clock)
  end=$((start + OUTCOME_WAIT_S * 1000000))
  while :; do
    round=()
    for entry in "${pending[@]}"; do
      IFS=$'\t' read -r session_id run_id <<< "$entry"
      outcome="$(home_helper outcome "$session_id" "$run_id")" || {
        log "readback: cannot read the outcome of run $run_id"
        return 1
      }
      if [ -n "$outcome" ]; then
        log "readback: run $run_id waited $(waited_for "$start") for its outcome: recorded"
        ended_run_verdict "$session_id" "$run_id" "$outcome" || return 1
      elif launch_has worker_spawned "thread=$run_id"; then
        log "readback: run $run_id waited $(waited_for "$start"): relaunched by the new server, so it is not judged"
      else
        round+=("$entry")
      fi
    done
    pending=("${round[@]}")
    [ "${#pending[@]}" -gt 0 ] || return 0
    [ "$(check_clock)" -lt "$end" ] || break
    readback_sleep "$end"
  done
  for entry in "${pending[@]}"; do
    IFS=$'\t' read -r session_id run_id <<< "$entry"
    drained=no
    if launch_has task_recovery_drained "run_id=$run_id"; then
      drained=yes
    fi
    log "readback: run $run_id waited $(waited_for "$start") for its outcome: none within ${OUTCOME_WAIT_S}s;" \
      "recovery drained it: $drained"
    ended_run_verdict "$session_id" "$run_id" "" || return 1
  done
}

# readback_sleep END: sleeps a second, or until END when that comes sooner. A round reads the run records and the
# session's chat events, so it does not run more often than that.
readback_sleep() {
  local remaining_us=$(($1 - $(check_clock))) sleep_s
  [ "$remaining_us" -gt 0 ] || return 0
  if [ "$remaining_us" -gt 1000000 ]; then
    sleep 1
  else
    printf -v sleep_s '%d.%06d' "$((remaining_us / 1000000))" "$((remaining_us % 1000000))"
    sleep "$sleep_s"
  fi
}

# waited_for START: the seconds since START, a check_clock reading, to one decimal place.
waited_for() {
  local elapsed_us=$(($(check_clock) - $1))
  printf '%d.%01ds' "$((elapsed_us / 1000000))" "$((elapsed_us % 1000000 / 100000))"
}
