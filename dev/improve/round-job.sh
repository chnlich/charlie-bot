#!/usr/bin/env bash
# Start one round background job in the round's cgroup, so it outlives the shell call that started it and ends with the
# round.
#
#   dev/improve/round-job.sh <command> [args...]
#
# Every shell call of a round runs in a call cgroup under the round cgroup, and the call's guard SIGTERMs every process
# still in that call cgroup at the call's deadline (895 s). The entry moves itself into the cgroup that
# CHARLIEBOT_SESSION_CGROUP names, the round cgroup, and then replaces itself with setsid and the command, so the job
# and every process it starts sit outside the call cgroup and no deadline ends them. The runner ends every process
# that the round cgroup still holds when the round ends (round-cgroup.sh), so the job never outlives its round.
#
# The command also starts in a session of its own (setsid). Codex kills the process group of a shell call about 0.1 s
# after the call returns (Codex 0.177.1, measured), so a job that stays in that group dies with the call. The session
# keeps the job out of that group, and the round cgroup still ends it.
#
# A job that stays in the call cgroup is ended by the deadline, so this entry never falls back to it. An unset, empty,
# missing or unwritable round cgroup refuses the job by name and starts nothing. The entry takes no argument naming the
# cgroup: the round's own guarded commands read it from CHARLIEBOT_SESSION_CGROUP, and the runner exports it.
#
# Start the job in the background and keep its pid. From a shell without job control, setsid execs the command in place,
# so the pid is the job's. From a shell that leads a process group, setsid forks: the pid then waits for the command and
# returns its exit status, so the status still reaches the caller. A signal to that pid ends only the wait, and the
# command keeps running, so such a caller stops the job through the round cgroup.
# landing.md's background-job category rule states the contract, and its "A side past one tool call" recipe shows a
# side.
set -euo pipefail

readonly STDERR_PREFIX='improve round job:'

if (( $# == 0 )); then
  printf '%s name the job to run: %s <command> [args...]\n' "$STDERR_PREFIX" "${BASH_SOURCE[0]}" >&2
  exit 2
fi
if [[ -z ${CHARLIEBOT_SESSION_CGROUP:-} ]]; then
  printf '%s CHARLIEBOT_SESSION_CGROUP is unset or empty; the job does not start in the call cgroup\n' \
    "$STDERR_PREFIX" >&2
  exit 2
fi
cgroup=${CHARLIEBOT_SESSION_CGROUP%/}
if [[ ! -d $cgroup ]]; then
  printf '%s CHARLIEBOT_SESSION_CGROUP names no directory: %s; the job does not start\n' \
    "$STDERR_PREFIX" "$cgroup" >&2
  exit 2
fi
# A cgroup directory holds this file, and an ordinary directory does not. The check also keeps the write below from
# creating a file at a path that is no cgroup.
if [[ ! -f $cgroup/cgroup.procs ]]; then
  printf '%s CHARLIEBOT_SESSION_CGROUP names no cgroup: %s holds no cgroup.procs; the job does not start\n' \
    "$STDERR_PREFIX" "$cgroup" >&2
  exit 2
fi
# Writing 0 moves this process. The exec below then carries the job, and every process it starts, into the same cgroup.
if ! { printf '0' >"$cgroup/cgroup.procs"; } 2>/dev/null; then
  printf '%s this user cannot write the cgroup.procs of CHARLIEBOT_SESSION_CGROUP=%s; the job does not start\n' \
    "$STDERR_PREFIX" "$cgroup" >&2
  exit 2
fi
# The move is the contract, so it is checked on the process itself: a call cgroup is never a fallback.
self=$(sed -n 's/^0:://p' /proc/self/cgroup)
if [[ -z $self ]] || [[ $(cd -- "$cgroup" && pwd -P) != "/sys/fs/cgroup$self" ]]; then
  printf '%s the job is in %s, not in CHARLIEBOT_SESSION_CGROUP=%s; the job does not start\n' \
    "$STDERR_PREFIX" "${self:-an unknown cgroup}" "$cgroup" >&2
  exit 2
fi
# setsid puts the command in a session of its own, so the calling shell's process group does not reach it. --wait
# returns the command's exit status to the caller.
exec setsid --wait -- "$@"