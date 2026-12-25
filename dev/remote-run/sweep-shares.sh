#!/usr/bin/env bash
# The time shares of a sweep as pure arithmetic. Each function takes the clock as an argument, so a test sets it and
# runs without a real wait.
#
# Sourced by run.sh before sweep.sh. The sweep's budget runs from its start to its budget end. The closed task roots
# are read first. Each host then takes its part of the time that is left, its listing and batch take their shares of that
# part, and its room takes its part of what is left after them.

# sweep_share_end <start> <end> <percent>: the second at which the given percent of the time from start to end has
# passed. A span that ends at or before its start leaves no time, so the share ends at the start.
sweep_share_end() {
  local start=$1 end=$2 percent=$3 span=0
  if (( end > start )); then
    span=$(( end - start ))
  fi
  printf '%s\n' $(( start + span * percent / 100 ))
}

# sweep_room_share <budget end> <now> <hosts still to do>: the seconds of room that one host gets. The time left until
# the budget end is divided by the hosts still to do, this one included, so a slow host leaves each later host its
# part. Zero when the budget has ended.
sweep_room_share() {
  local budget_end=$1 now=$2 hosts_left=$3 left=0
  if (( budget_end > now )); then
    left=$(( budget_end - now ))
  fi
  printf '%s\n' $(( left / hosts_left ))
}
