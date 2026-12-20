# The load5 capacity gate of a page-load/perf measurement serve side. dev/improve/trial-side.sh sources this file
# and calls side_capacity_gate for a serve trial whose command names perf-side.sh, before the side takes the bench
# lock, writes its side record or starts any trial, server or browser work.
#
# The gate reads the second field of the local host's /proc/loadavg, the five-minute load average. The threshold is
# the fixed 10 of the round launch's capacity gate in dev/improve/remote-launch.sh: the capacity owner set one value
# for every direction and member, so it is a literal here, not a setting. At 10.00 or higher the measurement side does
# not start: the gate prints one stderr line that carries the marker `capacity-skip`, the host's hostname, the
# measured load5, the fixed threshold 10 and that the measurement side was not started, and exits 10, the status the
# launch's capacity skip uses. A load that cannot be read or parsed is a preflight failure: the gate prints the
# reason, exits 3 and starts nothing, and its line does not carry the capacity-skip marker. Below 10 the gate returns
# and the side runs as it did before the gate existed.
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

# side_capacity_gate: apply the gate described above. It returns when the load is below the threshold, and exits 10
# or 3 otherwise.
side_capacity_gate() {
  local loadavg load5 whole
  if ! loadavg=$(cat -- /proc/loadavg 2>/dev/null); then
    printf 'improve trial side: preflight failed: cannot read /proc/loadavg for the capacity check; '\
'the measurement side was not started\n' >&2
    exit 3
  fi
  # /proc/loadavg is one line of five fields; the second is the five-minute average, as launch-steps.sh reads it.
  read -r _load1 load5 _rest <<<"$loadavg"
  if [[ ! $load5 =~ ^[0-9]+\.[0-9]+$ ]]; then
    printf 'improve trial side: preflight failed: cannot parse the five-minute load average of /proc/loadavg,'\
' field 2 is %s; the measurement side was not started\n' "${load5:-<empty>}" >&2
    exit 3
  fi
  whole=${load5%%.*}
  if (( 10#$whole >= 10 )); then
    printf 'capacity-skip: the improve host %s reports load5 %s, at or above the fixed threshold 10; '\
'the measurement side was not started\n' "$HOSTNAME" "$load5" >&2
    exit 10
  fi
}
