#!/usr/bin/env bash
# The remote runner's check for a poor-network bench run. dev/remote-run/module-checks.sh runs it on the tree before each
# sync, and it passes every command but a run of dev/poor-network/run.sh.
#
# The bench runs on the build host its caller names, and holds that host's bench lock. The order of remote_run.hosts
# must not choose the host, so the check refuses a bench run unless REMOTE_RUN_BUILD_HOST names the host and
# ENABLE_BUILD_HOST_FAILOVER=0 keeps the run on it. A bench run it passes exits 3, which tells the runner that the run
# holds that bench lock (REMOTE_RUN_BENCH_LOCK_STATUS in module-checks.sh).
#
# A bench run takes the host's run lock through bench_run_lock_run in lock.sh. That function came in e9ba1d6535. A tree
# whose lock.sh lacks it would run its builds and trial server beside a locked run on the bench host, so the check
# refuses the run before the upload.
#
#   remote-run-check.sh <sync root> <tree commit> <working dir> <command> [args...]
#
# Each argument is resolved against the working dir, the run's directory relative to the sync root, so `./run.sh` and
# `run.sh` started inside dev/poor-network name the script, as an absolute path does. The sync root is the tree the
# upload copies, and lock.sh is read from it. A file that cannot be read stops the run.
set -euo pipefail

# The commit that added the run lock, and the definition that takes it in lock.sh.
readonly RUN_LOCK_COMMIT=e9ba1d6535
readonly RUN_LOCK_DEFINITION='bench_run_lock_run()'

root=$1
tree_commit=$2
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
    */dev/poor-network/run.sh) bench_run=1 ;;
  esac
done
if (( bench_run == 0 )); then
  exit 0
fi
if [[ -z ${REMOTE_RUN_BUILD_HOST-} || ! ${ENABLE_BUILD_HOST_FAILOVER-1} =~ ^(0|false)$ ]]; then
  printf 'remote-run: the poor-network bench runs on the build host its caller names: ' >&2
  printf 'set REMOTE_RUN_BUILD_HOST=<listed alias> and ENABLE_BUILD_HOST_FAILOVER=0\n' >&2
  exit 1
fi

lock_file=$root/dev/poor-network/lock.sh
if ! lock_text=$(cat -- "$lock_file"); then
  printf 'remote-run: cannot read the poor-network lock file %s; the run is refused\n' "$lock_file" >&2
  exit 1
fi
case $lock_text in
  *"$RUN_LOCK_DEFINITION"*) exit 3 ;;
esac
printf 'remote-run: refused the poor-network run: the tree at commit %s has a lock.sh without the run-wide lock.\n' \
  "${tree_commit:-none recorded}" >&2
printf 'remote-run: commit %s added the run-wide lock; sync a tree at that commit or later.\n' "$RUN_LOCK_COMMIT" >&2
exit 1
