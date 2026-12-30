# Check A of the standing switch rule: scripts/switch-server.sh sources this file, as it sources
# scripts/switch/readback.sh, and runs check_prior_switch in its preflight. It reads the switch's globals (LOG_DIR,
# APPROVE_UNACCOUNTED_RUNS) and calls its helper, home_helper, own_failure, log and fail.
#
# Check A (the prior switch accounted for every run): the prior switch is the newest switch record under
# CHARLIEBOT_LOG_DIR that passed preflight and was not refused by the last disk check. Each run in its `.runs` file must
# be reattached on a server that started after the stop: a task_recovery_resume record for it in that server's log,
# which `launch-has` reads. The readback adopts a run on that same record (`adopted`), so the two apply one rule: a
# refusal, an error or a quota end after the resume does not un-account a reattached run, whatever its later end. A run
# that kept running after the switch completed was reattached the same way. Or a later server relaunched it: a
# worker_spawned record for its thread (the run id) in its log. Or it must end with outcome success: the switch's own
# log says so (`readback: run <id> ended during the switch: outcome success`), or the run's own record holds success,
# because the prior readback may have logged the run died before the new server recorded its outcome. Or it must end
# failed on its provider's refusal, with a retry the server started in its session or, for a refused review, the
# session's first review of the same work run that started at or after the review's recorded end, or as a conditions
# check, which has none: `own_failure` reads that rule from the run's records, and the readback applies the same rule. Or its end was recorded before the prior
# switch's last `stopping the old server` line, whatever its outcome: the stop cannot lose a run that had ended.
# `ended-before-stop` reads that rule, which the readback applies too. Or its own record ends interrupted after that
# stop, its recorded process has ended, and the run its session continued in started after that end:
# `interrupted-after-stop` reads that settlement, which postdates the switch's readback, so the readback applies no such
# rule. Or a server that started after the first one after the stop drained it and its own record ends failed: its
# process ended unattended, and that later start recorded the end. A `failed` drain by the first server does not count:
# that is how a run the switch killed ends. The servers are those of every server log that holds a launch at or after
# the prior switch's last server stop, to the millisecond (its `stopping the old server` line, or its `no server
# listens` line), and no later than this check: a later restart can reattach or drain a run that the first one left. The
# prior switch's log may end before the first of them starts: a switch killed after its stop leaves the server's
# launcher to start it. A prior switch with no stop, or no server log in that span, names the gap in its refusal. A run
# that is neither refuses the switch and is named. No switch record, or a record without its runs file, refuses it too.
# `--approve-unaccounted-runs` is the only override: pass it once the user approves the restart over the named runs.

# Print the newest switch record with a pass line. Older releases logged the pass before the final disk
# check, so skip records that also report a refusal there.
prior_switch_log() {
  local log
  while IFS= read -r log; do
    if grep -Fq "switch: preflight passed: " "$log" \
      && ! grep -Fq "switch: preflight failed: disk check failed before the stop" "$log"; then
      echo "$log"
      return 0
    fi
  done < <(find "$LOG_DIR" -maxdepth 1 -name 'switch_*.log' | sort -r)
  return 1
}

# server_from_has FIRST EVENT KEY=VALUE: one of check A's server logs, in `servers` from index FIRST on, holds that
# record.
server_from_has() {
  local server first=$1
  shift
  for server in "${servers[@]:first}"; do
    if helper launch-has "$server" "$@"; then return 0; fi
  done
  return 1
}

# check_prior_switch: check A of the standing switch rule, as the header states it. A run that no rule there accounts for
# refuses the switch and is named. --approve-unaccounted-runs lets the switch proceed over the named runs, and nothing
# else does.
check_prior_switch() {
  local prior runs stop stop_stamp listing servers=() run session outcome facts kind successor ended why gap="" unaccounted=""
  if ! prior="$(prior_switch_log)"; then
    why="no switch record under $LOG_DIR passed its preflight"
  elif [ ! -f "${prior%.log}.runs" ]; then
    why="the prior switch $(basename "$prior") has no runs file"
  else
    runs="${prior%.log}.runs"
    stop="$(helper prior-stop-line "$prior")"
    if [ -z "$stop" ]; then
      gap="the prior switch stopped no server, so none of its runs was reattached on a server it started"
    else
      stop_stamp="$(cut -c1-23 <<<"$stop" | tr -dc '0-9')"
      listing="$(helper new-server-logs "$LOG_DIR" "$stop_stamp")" || fail "cannot read the server logs in $LOG_DIR"
      if [ -z "$listing" ]; then
        gap="no server log in $LOG_DIR started after the prior switch's last server stop at ${stop:0:23}"
      else
        mapfile -t servers <<< "$listing"
      fi
    fi
    while IFS=$'\t' read -r _state session run _rest; do
      if server_from_has 0 task_recovery_resume "run_id=$run"; then continue; fi
      if server_from_has 0 worker_spawned "thread=$run"; then
        log "check A: run $run was relaunched by the new server"
        continue
      fi
      if grep -Fq "readback: run $run ended during the switch: outcome success" "$prior"; then continue; fi
      outcome="$(home_helper outcome "$session" "$run")" || fail "cannot read the outcome of run $run"
      if [ "$outcome" = success ]; then
        log "check A: run $run ended with outcome success in its own record"
        continue
      fi
      ended="$(home_helper ended-before-stop "$session" "$run" "$prior")" \
        || fail "cannot read the records of run $run"
      if [ "$ended" = ended ]; then
        log "check A: run $run ended before the prior switch's last server stop: outcome $outcome"
        continue
      fi
      facts="$(own_failure "$session" "$run")" || fail "cannot read the records of run $run"
      if [ -n "$facts" ]; then
        read -r kind successor <<< "$facts"
        log "check A: run $run ended on its own failure, failure kind $kind, successor run $successor"
        continue
      fi
      successor="$(home_helper interrupted-after-stop "$session" "$run" "$prior")" \
        || fail "cannot read the records of run $run"
      if [ -n "$successor" ]; then
        log "check A: run $run ended interrupted after the prior switch's last server stop, successor run $successor"
        continue
      fi
      if [ "$outcome" = failed ] && server_from_has 1 task_recovery_drain "run_id=$run"; then
        log "check A: run $run ended unattended, and a later server recorded its outcome failed"
        continue
      fi
      unaccounted="$unaccounted $run"
    done < "$runs"
    if [ -z "$unaccounted" ]; then
      log "check A: every run of the prior switch $(basename "$prior") is accounted for"
      return 0
    fi
    why="the prior switch $(basename "$prior") left run(s) unaccounted:$unaccounted"
    [ -z "$gap" ] || why="$why; $gap"
  fi
  [ "$APPROVE_UNACCOUNTED_RUNS" = 1 ] \
    || fail "$why; after the user approves the restart, rerun with --approve-unaccounted-runs"
  log "check A: proceeding on --approve-unaccounted-runs: $why"
}
