#!/usr/bin/env bash
# The remote runner's check for a remote-wake bench run. dev/remote-run/module-checks.sh runs it on the tree before each
# sync, and it passes every command but a run of dev/remote-wake/run.sh.
#
# The bench holds the host's bench lock (dev/poor-network/lock.sh) while its container runs, and that lock lives on the
# first listed build host only. A run that could move to another listed host would measure there, so the check refuses a
# bench run unless ENABLE_BUILD_HOST_FAILOVER=0 keeps it on the first listed host. A bench run it passes exits 3, which
# tells the runner that the run holds that bench lock (REMOTE_RUN_BENCH_LOCK_STATUS in module-checks.sh).
#
#   remote-run-check.sh <sync root> <tree commit> <working dir> <command> [args...]
set -euo pipefail

root=$1
working_dir=$3
shift 3

bench_run=0
for argument in "$@"; do
  if [[ $argument == /* ]]; then
    candidate=$argument
  else
    candidate=$root/$working_dir/$argument
  fi
  resolved=$(realpath -m -- "$candidate")
  case $resolved in
    */dev/remote-wake/run.sh) bench_run=1 ;;
  esac
done
if (( bench_run == 0 )); then
  exit 0
fi
case ${ENABLE_BUILD_HOST_FAILOVER-1} in
  0|false) exit 3 ;;
esac
printf 'remote-run: the remote-wake bench runs on the first listed build host only: set ENABLE_BUILD_HOST_FAILOVER=0\n' >&2
exit 1
