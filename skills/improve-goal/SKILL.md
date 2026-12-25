---
name: improve-goal
description: How to write effective improve loop goal prompts — for the master CC agent that writes the --goal-file content.
version: 1.0.0
---

# Improve Loop — Goal Prompt Construction

For the **master CC** (orchestrator): how to write the `--goal-file` content of `charliebot improve start` — the file
becomes the live, per-iteration goal. Workers read `improve-worker` instead.

## Goal Prompt Rules

1. Name `improve-worker` and each relevant domain or infrastructure skill.
2. Number the goals by importance: workers may not reach the later ones.
3. `## Goal` carries the aligned goal verbatim (`Intent First` in `prompts/master.md`): goals, not methods.
4. Give the target and rough gap size, not a measured baseline, which goes stale.
5. Point at existing working scripts to build on.
6. Leave prior attempts out: the loop feeds each iteration's report back.
7. For a measurable target, name the real data on which the loop's check measures it, beside the test number. A goal
   that wants more than the target sets a harder target.

## Master Discipline During Loop Execution

Each judged iteration delivers one child report to the manager and wakes it. The delivered header only locates the
report; audit it against the live goal — its verdict, declared KPI readings, and consistency with goal priority.

Drift signals are `report_valid=false` in the header, a failing semantic audit, or a reported runtime above the task's
budget.

On a drift signal, the master may edit `goal.md` without waiting for the user only by adding constraints or its runtime
decision to an end `## Steering appendix` (created on first use) or by reordering existing goals. Keep every other byte
unchanged, including KPI numbers, acceptance lines, iteration count, and merge-back setting. Quote the full diff in the
master's chat report. If the user reverts `goal.md`, undo the edit; it takes effect starting the next iteration.

The master may stop or cancel its own loop. Its reply states the stop and how to restart the loop. Without a drift
signal, no edit.

## Planner / Executor Separation

Large improvements split planning from execution; small ones omit `--plan-file`.

- **Planner**: The levers in `plan.md` and their acceptance criteria are the master's own, never a worker's: the master
  writes `plan.md`, passed with `--plan-file`. A separate `script-run` task may profile the repo and return its reading.
- **Executor**: Each iteration reads `goal.md`, optional `plan.md` and previous summaries, and takes the
  highest-priority incomplete lever. Order levers by impact, not ease. The user can edit either file mid-loop.
