#!/usr/bin/env bash
# The closed task roots, which the sweep reads once per run.
#
# Sourced by sweep.sh after common.sh. A closed task's tree takes the immediate-removal rule, and sweep-plan.pl reads
# these roots to find those trees.

REMOTE_RUN_CLOSED_ROOTS=''
# 1 when the last read reached its limit. The roots are then unknown: no tree is removed as closed in that run.
REMOTE_RUN_CLOSED_CUT=0
# The seconds that the read may take: REMOTE_RUN_CLOSED_READ_LIMIT_SECS, the slowest read measured on the agent host
# before the verb read only the records its answer needs (241 s, under the hourly load). The narrowed verb took 11 to
# 19 s at a load of 40, against 28 to 62 s for the verb it replaced at the same load. A read never outlasts the sweep,
# so its limit is the sweep's budget when the budget is the shorter.
REMOTE_RUN_CLOSED_READ_LIMIT_SECS=${REMOTE_RUN_CLOSED_READ_LIMIT_SECS-240}

# Reads the local roots whose task is closed into REMOTE_RUN_CLOSED_ROOTS, one per line. A read that reaches its limit
# is cut short: the roots stay empty and REMOTE_RUN_CLOSED_CUT is 1. The sweep then still applies its other rules and
# makes room. A failed read stops the run: a sweep without the closures would keep trees that it should remove.
remote_run_read_closed_roots() {
  local status=0 limit=$REMOTE_RUN_CLOSED_READ_LIMIT_SECS
  if (( REMOTE_RUN_SWEEP_BUDGET_SECS < limit )); then
    limit=$REMOTE_RUN_SWEEP_BUDGET_SECS
  fi
  REMOTE_RUN_CLOSED_ROOTS=''
  REMOTE_RUN_CLOSED_CUT=0
  REMOTE_RUN_CLOSED_ROOTS=$(timeout "$limit" charliebot closed-task-roots) || status=$?
  if (( status == 0 )); then
    return 0
  fi
  if (( status == 124 )); then
    REMOTE_RUN_CLOSED_ROOTS=''
    REMOTE_RUN_CLOSED_CUT=1
    printf 'sweep: the closed task roots read reached its %s s limit; no tree is removed as closed\n' "$limit" >&2
    return 0
  fi
  printf 'sweep: cannot read the closed task roots (status %s)\n' "$status" >&2
  return "$status"
}
