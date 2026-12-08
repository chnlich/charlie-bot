# The round's cgroup, which its guarded shell commands run in. remote-runner.sh sources this file from the launch
# directory and calls
#
#   round_cgroup_create <launch id>    (before the write boundary starts; exits 7 when the directory cannot be made)
#   round_cgroup_remove                (from the wrapper's exit trap; does nothing when no directory was made; returns 1
#                                      when a process or a trial serve unit of the round stays)
#   round_review_pids                  (from the in-scope form, after the agent exits)
#
# remote-runner.sh's header states the contract. The file defines functions and constants only. It relies on the
# runner's `fail` and STDERR_PREFIX, and on trial-serve-units.sh, which the runner sources before this file.

# The removal gives the round's processes SIGTERM and waits this many polls, 0.1 s apart, for them to end. A trial that
# gets TERM runs its cleanup in that wait, and the cleanup of a side's trial takes up to its 120 s stop bound plus the
# side's 10 s wait for its session, so the bound is longer than both.
readonly ROUND_CGROUP_TERM_POLLS=1800
# The removal waits this many polls after cgroup.kill for the processes that it ended to leave the round cgroup.
readonly ROUND_CGROUP_EMPTY_POLLS=100

# round_cgroup_create <launch id>: make the round's cgroup under this user's delegated cgroup base and export its
# path as CHARLIEBOT_SESSION_CGROUP, which the boundary and the foreground guard read. ROUND_CGROUP is set only once
# the directory exists, so an exit before that finds nothing to remove.
round_cgroup_create() {
  local uid cgroup
  uid=$(id -u)
  cgroup="/sys/fs/cgroup/user.slice/user-$uid.slice/user@$uid.service/charliebot-round-$1"
  mkdir -- "$cgroup" \
    || fail 7 "cannot make the round's cgroup $cgroup, which the write boundary and the round's guarded commands need"
  ROUND_CGROUP=$cgroup
  export CHARLIEBOT_SESSION_CGROUP=$cgroup
}

# round_cgroup_procs: print the pid of each process in the round's cgroup and in each call cgroup under it, one per
# line. A cgroup that cannot be read fails the listing, and the failure is printed.
round_cgroup_procs() {
  find "$ROUND_CGROUP" -mindepth 1 -maxdepth 2 -name cgroup.procs -exec cat -- {} + || {
    printf '%s cannot read the processes of the round cgroup %s\n' "$STDERR_PREFIX" "$ROUND_CGROUP" >&2
    return 1
  }
}

# round_cgroup_remove: stop the round's processes and the trial serve units of the trials among them, then remove the
# call cgroups and the round's cgroup. The round's scope has ended before this runs, so no new call starts. The guard
# unit of each call the round left is stopped first. Every process of the round then gets SIGTERM, so a trial runs its
# cleanup, and the removal waits ROUND_CGROUP_TERM_POLLS polls for the round's cgroup to empty. What still runs gets
# cgroup.kill, and each serve unit of a trial that the round held is stopped after that, by the trial's pid. Each
# signal to a process is printed with the round's cgroup it was in, the cause the process was signalled for, and its
# command line, read before the signal. Each failure is printed and the removal goes on, so
# the wrapper still writes its exit record. Returns 1 when a process or a serve unit of the round stays.
round_cgroup_remove() {
  local call pid command_line procs polls status=0
  local -a seen=()
  [[ -n ${ROUND_CGROUP:-} ]] || return 0
  for call in "$ROUND_CGROUP"/call-*; do
    [[ -d $call ]] || continue
    if systemctl --user is-active --quiet "charliebot-fg-${call##*/call-}"; then
      if systemctl --user stop "charliebot-fg-${call##*/call-}"; then
        printf '%s stopped the guard unit charliebot-fg-%s of the call cgroup %s, %s\n' \
          "$STDERR_PREFIX" "${call##*/call-}" "$call" "because the round ended before its call ended" >&2
      else
        printf '%s cannot stop the guard unit of the call cgroup %s\n' "$STDERR_PREFIX" "$call" >&2
      fi
    fi
  done
  # A trial can start during the wait, so each poll records the pids that the round's cgroup holds.
  procs=$(round_cgroup_procs) || { status=1; procs=; }
  for pid in $procs; do
    seen+=("$pid")
    command_line=$(tr '\0\n' '  ' 2>/dev/null <"/proc/$pid/cmdline") || command_line='(command line unreadable)'
    # A process that ended since the listing needs no signal, so the signal's failure is not an error.
    if kill -TERM -- "$pid" 2>/dev/null; then
      printf '%s sent SIGTERM to the process %s that the round left in its cgroup %s, %s: %s\n' \
        "$STDERR_PREFIX" "$pid" "$ROUND_CGROUP" "because its owner did not stop it before the round ended" \
        "$command_line" >&2
    fi
  done
  for (( polls = 0; polls < ROUND_CGROUP_TERM_POLLS; polls++ )); do
    grep -qx 'populated 1' "$ROUND_CGROUP/cgroup.events" || break
    sleep 0.1
    procs=$(round_cgroup_procs) || { status=1; procs=; }
    for pid in $procs; do
      seen+=("$pid")
    done
  done
  procs=$(round_cgroup_procs) || { status=1; procs=; }
  for pid in $procs; do
    seen+=("$pid")
    command_line=$(tr '\0\n' '  ' 2>/dev/null <"/proc/$pid/cmdline") || command_line='(command line unreadable)'
    printf '%s ended the process %s in the round cgroup %s, %s: %s\n' \
      "$STDERR_PREFIX" "$pid" "$ROUND_CGROUP" "because it stayed after SIGTERM" "$command_line" >&2
  done
  printf '1' >"$ROUND_CGROUP/cgroup.kill" \
    || printf '%s cannot end the processes of the round cgroup %s\n' "$STDERR_PREFIX" "$ROUND_CGROUP" >&2
  for _ in $(seq 1 "$ROUND_CGROUP_EMPTY_POLLS"); do
    grep -qx 'populated 1' "$ROUND_CGROUP/cgroup.events" || break
    sleep 0.1
  done
  if grep -qx 'populated 1' "$ROUND_CGROUP/cgroup.events"; then
    printf '%s the round cgroup %s still holds processes after cgroup.kill\n' "$STDERR_PREFIX" "$ROUND_CGROUP" >&2
    status=1
  fi
  stop_trial_serve_units "${seen[@]}" || status=1
  for call in "$ROUND_CGROUP"/call-*; do
    [[ -d $call ]] || continue
    rmdir -- "$call" || printf '%s cannot remove the call cgroup %s\n' "$STDERR_PREFIX" "$call" >&2
  done
  rmdir -- "$ROUND_CGROUP" || printf '%s cannot remove the round cgroup %s\n' "$STDERR_PREFIX" "$ROUND_CGROUP" >&2
  return "$status"
}

# round_review_pids: print the pid of each process that runs `charliebot backend run`, one per line, from the cgroups a
# round's review can sit in: the cgroup the in-scope form runs in (the round's scope), the round cgroup that
# CHARLIEBOT_SESSION_CGROUP names, and each call cgroup under it. round-job.sh moves a review into the round cgroup, so
# a review that outlives its agent is found there. Fails when one of those cgroups cannot be read, so the caller decides
# what an unreadable cgroup means.
round_review_pids() {
  local scope pid index program cgroup
  local -a arguments=() cgroups=()
  scope=$(sed -n 's/^0:://p' /proc/self/cgroup)
  [[ -n $scope && -n ${CHARLIEBOT_SESSION_CGROUP:-} ]] || return 1
  cgroups=("/sys/fs/cgroup$scope" "$CHARLIEBOT_SESSION_CGROUP")
  for cgroup in "$CHARLIEBOT_SESSION_CGROUP"/call-*; do
    if [[ -d $cgroup ]]; then
      cgroups+=("$cgroup")
    fi
  done
  for cgroup in "${cgroups[@]}"; do
    [[ -r $cgroup/cgroup.procs ]] || return 1
    while read -r pid; do
      mapfile -d '' -t arguments 2>/dev/null <"/proc/$pid/cmdline" || continue
      for index in 0 1; do
        program=${arguments[index]-}
        if [[ ${program##*/} == charliebot && ${arguments[index + 1]-} == backend \
          && ${arguments[index + 2]-} == run ]]; then
          printf '%s\n' "$pid"
          break
        fi
      done
    done <"$cgroup/cgroup.procs"
  done
}
