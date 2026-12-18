#!/usr/bin/env bash
# The time shares of a sweep as pure arithmetic. Each function takes the clock as an argument, so a test sets it and
# runs without a real wait.
#
# Sourced by run.sh before sweep.sh. The sweep's budget runs from its start to its budget end. The closed task roots
# are read first. The listing and the batch take their shares of the time after that read ends, and each host's room
# takes its part of the time that is left when its turn comes.

# sweep_share_end <read end> <budget end> <percent>: the second at which the given percent of the time after the read
# ends. A read that ends at or after the budget end leaves no time, so the share ends with the read.
sweep_share_end() {
  local read_end=$1 budget_end=$2 percent=$3 span=0
  if (( budget_end > read_end )); then
    span=$(( budget_end - read_end ))
  fi
  printf '%s\n' $(( read_end + span * percent / 100 ))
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
