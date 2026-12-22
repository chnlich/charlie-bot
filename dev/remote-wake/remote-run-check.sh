#!/usr/bin/env bash
# The remote runner's check for a remote-wake bench run. dev/remote-run/module-checks.sh runs it on the tree before each
# sync, and it passes every command but a run of dev/remote-wake/run.sh.
#
# The bench runs on the build host its caller names, and holds that host's bench lock (dev/poor-network/lock.sh) while
# its container runs. The order of remote_run.hosts must not choose the host, so the check refuses a bench run unless
# REMOTE_RUN_BUILD_HOST names the host and ENABLE_BUILD_HOST_FAILOVER=0 keeps the run on it. A bench run it passes exits
# 3, which tells the runner that the run holds that bench lock (REMOTE_RUN_BENCH_LOCK_STATUS in module-checks.sh).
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
if [[ -n ${REMOTE_RUN_BUILD_HOST-} && ${ENABLE_BUILD_HOST_FAILOVER-1} =~ ^(0|false)$ ]]; then
  exit 3
fi
printf 'remote-run: the remote-wake bench runs on the build host its caller names: ' >&2
printf 'set REMOTE_RUN_BUILD_HOST=<listed alias> and ENABLE_BUILD_HOST_FAILOVER=0\n' >&2
exit 1
