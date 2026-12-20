#!/usr/bin/env bash
# The release lab's synthetic switch history. Sourced by run.sh; this file defines functions only.

# switch_history_prime LOG_DIR FROM PORT: the generated production world has one prior switch, made while no run was
# live. The standing switch rule's check A then reads a real record instead of refusing a world that has none. The
# record is regenerated for each reset world, so a measurement attempt's own record never becomes the next attempt's
# prior state. Its empty runs file is correct: the seed's live runs start after this switch.
switch_history_prime() {
  local log_dir=$1 from=$2 port=$3 base="$1/switch_20000101_000000"
  rm -f "$log_dir"/switch_*.log "$log_dir"/switch_*.runs
  cat > "$base.log" <<EOF_RECORD
2000-01-01 00:00:00.000 switch: preflight passed: rust $from -> rust $from; clone at $from; pane lab; port $port
2000-01-01 00:00:01.000 switch: stopping the old server, pid 1 (rust $from): SIGTERM, 60s budget
2000-01-01 00:00:02.000 switch: SWITCH COMPLETE: rust $from serves port $port
EOF_RECORD
  : > "$base.runs"
}

# switch_history_keep LOG_FILE RUN_DIR: move one measurement's switch record and runs file beside its run output. The
# next reset primed world then starts from the same one-record history, and the detailed record stays available for
# debugging. A missing or synthetic priming record is left alone.
switch_history_keep() {
  local log_file=${1:-} run_dir=$2 runs_file
  [[ -n $log_file && -f $log_file ]] || return 0
  case $log_file in
    */switch_20000101_000000.log) return 0 ;;
  esac
  runs_file=${log_file%.log}.runs
  mv "$log_file" "$run_dir/" || return 1
  if [[ -f $runs_file ]]; then
    mv "$runs_file" "$run_dir/" || return 1
  fi
}
