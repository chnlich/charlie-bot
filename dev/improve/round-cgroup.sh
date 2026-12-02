# The round's cgroup, which its guarded shell commands run in. remote-runner.sh sources this file from the launch
# directory and calls
#
#   round_cgroup_create <launch id>    (before the write boundary starts; exits 7 when the directory cannot be made)
#   round_cgroup_remove                (from the wrapper's exit trap; does nothing when no directory was made)
#   round_review_pids                  (from the in-scope form, after the agent exits)
#
# remote-runner.sh's header states the contract. The file defines functions and constants only. It relies on the
# runner's `fail` and STDERR_PREFIX.

# The removal waits for the processes it ended to leave the round cgroup: this many polls, 0.1 s apart.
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

# round_cgroup_remove: end every process under the round's cgroup, stop the guard unit of each call the round left,
# and remove the call cgroups and then the round's cgroup. The round's scope has ended before this runs, so no new
# call starts. Each process it ends is printed with its command line, read before the kill. Each failure is printed and
# the removal goes on, so the wrapper still writes its exit record.
round_cgroup_remove() {
  local call procs pid command_line
  [[ -n ${ROUND_CGROUP:-} ]] || return 0
  for call in "$ROUND_CGROUP"/call-*; do
    [[ -d $call ]] || continue
    if systemctl --user is-active --quiet "charliebot-fg-${call##*/call-}"; then
      systemctl --user stop "charliebot-fg-${call##*/call-}" \
        || printf '%s cannot stop the guard unit of the call cgroup %s\n' "$STDERR_PREFIX" "$call" >&2
    fi
  done
  if ! procs=$(find "$ROUND_CGROUP" -mindepth 1 -maxdepth 2 -name cgroup.procs -exec cat -- {} +); then
    printf '%s cannot read the processes of the round cgroup %s\n' "$STDERR_PREFIX" "$ROUND_CGROUP" >&2
    procs=
  fi
  for pid in $procs; do
    command_line=$(tr '\0\n' '  ' 2>/dev/null <"/proc/$pid/cmdline") || command_line='(command line unreadable)'
    printf '%s ended the process %s that the round left in its cgroup %s: %s\n' \
      "$STDERR_PREFIX" "$pid" "$ROUND_CGROUP" "$command_line" >&2
  done
  printf '1' >"$ROUND_CGROUP/cgroup.kill" \
    || printf '%s cannot end the processes of the round cgroup %s\n' "$STDERR_PREFIX" "$ROUND_CGROUP" >&2
  for _ in $(seq 1 "$ROUND_CGROUP_EMPTY_POLLS"); do
    grep -qx 'populated 1' "$ROUND_CGROUP/cgroup.events" || break
    sleep 0.1
  done
  for call in "$ROUND_CGROUP"/call-*; do
    [[ -d $call ]] || continue
    rmdir -- "$call" || printf '%s cannot remove the call cgroup %s\n' "$STDERR_PREFIX" "$call" >&2
  done
  rmdir -- "$ROUND_CGROUP" || printf '%s cannot remove the round cgroup %s\n' "$STDERR_PREFIX" "$ROUND_CGROUP" >&2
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
