# The load5 capacity gate of a page-load/perf measurement serve side. dev/improve/trial-side.sh sources this file
# and calls side_capacity_gate for a serve trial whose command names perf-side.sh, before the side takes the bench
# lock, writes its side record or starts any trial, server or browser work.
#
# The gate reads the second field of the local host's /proc/loadavg, the five-minute load average. The threshold is
# 10 for every direction and member, because the side times things, so it is a literal here, not a setting. Below 10
# the gate returns at once. At 10.00 or higher it waits: it reads the file again every 15 s and returns at the first
# reading under 10. stderr gets one line when the wait starts and one when it ends, with the seconds waited and the
# last load5. After IMPROVE_TRIAL_LOAD_WAIT_SECONDS (900 in a round) with no reading under 10, the gate prints one
# more stderr line that carries the marker `capacity-skip`, the host's hostname, the last load5, the fixed threshold
# 10, that the measurement side was not started and the seconds waited, and exits 10, the status the launch's capacity
# skip uses. A load that cannot be read or parsed, at the first reading or a later one, is a preflight failure: the
# gate prints the reason and exits 3 at once, and its line does not carry the capacity-skip marker. SIGTERM, SIGINT or
# SIGHUP during the wait ends the side with 128 plus the signal number. The gate takes no lock and writes no file.
#
# The file defines functions and runs nothing.

# side_runs_perf_side <args...>: succeed when an argument names perf-side.sh, the page-load/perf measurement driver
# of a serve side. The basename match is the one side_preload_pair_row makes for the same driver.
side_runs_perf_side() {
  local arg
  for arg in "$@"; do
    if [[ ${arg##*/} == perf-side.sh ]]; then
      return 0
    fi
  done
  return 1
}

# side_read_load5: set side_load5 to the five-minute load average, or return 3 when it cannot be read or parsed.
side_read_load5() {
  local loadavg _load1 load5 _rest
  if ! loadavg=$(cat -- /proc/loadavg 2>/dev/null); then
    printf 'improve trial side: preflight failed: cannot read /proc/loadavg for the capacity check; '\
'the measurement side was not started\n' >&2
    return 3
  fi
  # /proc/loadavg is one line of five fields; the second is the five-minute average, as launch-steps.sh reads it.
  read -r _load1 load5 _rest <<<"$loadavg"
  if [[ ! $load5 =~ ^[0-9]+\.[0-9]+$ ]]; then
    printf 'improve trial side: preflight failed: cannot parse the five-minute load average of /proc/loadavg,'\
' field 2 is %s; the measurement side was not started\n' "${load5:-<empty>}" >&2
    return 3
  fi
  side_load5=$load5
}

# side_load_is_high: succeed when side_load5 is at or above the threshold.
side_load_is_high() {
  (( 10#${side_load5%%.*} >= 10 ))
}

# side_load_wait_stop <signal name> <signal number> <start>: end the side for a signal during the wait.
side_load_wait_stop() {
  # The signal can come before the gate stored the sleep's pid, so the shell's own job list names it.
  local sleeps
  sleeps=$(jobs -p)
  # The sleep may have ended on its own already.
  [[ -z $sleeps ]] || kill $sleeps 2>/dev/null
  printf 'improve trial side stopped by %s after %s s of waiting for load5 under 10; last load5 %s; '\
'the measurement side was not started\n' "$1" "$(( SECONDS - $3 ))" "$side_load5" >&2
  exit $(( 128 + $2 ))
}

# side_capacity_gate [wait seconds, default 900]: apply the gate described above. It returns when a reading is below
# the threshold, and exits 10, 3 or 128 plus a signal number otherwise. It leaves the TERM, INT and HUP traps at
# their defaults, so the caller sets its own after the gate.
side_capacity_gate() {
  local wait_seconds=${1:-900} side_load5 start=$SECONDS left sleep_pid= status=0
  side_read_load5 || exit 3
  side_load_is_high || return 0
  trap 'side_load_wait_stop TERM 15 "$start"' TERM
  trap 'side_load_wait_stop INT 2 "$start"' INT
  trap 'side_load_wait_stop HUP 1 "$start"' HUP
  printf 'improve trial side: load5 %s is at or above 10; waiting up to %s s for it to fall\n' \
    "$side_load5" "$wait_seconds" >&2
  while side_load_is_high && (( (left = wait_seconds - (SECONDS - start)) > 0 )); do
    # A background sleep, so that a trapped signal ends the wait at once.
    sleep "$(( left < 15 ? left : 15 ))" &
    sleep_pid=$!
    wait "$sleep_pid"
    side_read_load5 || { status=3; break; }
  done
  trap - TERM INT HUP
  printf 'improve trial side: load wait ended after %s s; last load5 %s\n' "$(( SECONDS - start ))" "$side_load5" >&2
  (( status == 0 )) || exit "$status"
  if side_load_is_high; then
    printf 'capacity-skip: the improve host %s reports load5 %s, at or above the fixed threshold 10; '\
'the measurement side was not started; waited %s s\n' "$HOSTNAME" "$side_load5" "$(( SECONDS - start ))" >&2
    exit 10
  fi
}
