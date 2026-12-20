---
name: improve-goal
description: How to write effective improve loop goal prompts — for the master CC agent that writes the --goal-file content.
version: 1.0.0
---

# Improve Loop — Goal Prompt Construction

This skill is for the **master CC** (orchestrator). It guides construction of the goal prompt written to the file passed via `--goal-file` to `charliebot improve start` (the file content becomes the live, per-iteration goal). Workers do NOT need this skill — they read `improve-worker` instead.

## Goal Prompt Rules

When writing the `--goal-file` content for an improve loop:

1. **Name worker skills** — list `improve-worker` and each relevant domain or infrastructure skill in the goal.
2. **Order goals by importance** — list goals from most important to least important, numbered (1), (2), (3)... Workers may not reach later goals if earlier ones consume all iterations.
3. **State goals, not methods** — `## Goal` carries the aligned goal verbatim (`Intent First` in `prompts/master.md`); say "close the performance gap" not "try fusing kernel X with Y". Workers decide their own approach, and the goal directs them to measure and analyze before they guess.
4. **Include reference numbers** — target and rough gap size, so workers can judge whether a change matters. Don't paste a precise measured baseline: the A/B protocol re-measures it every iteration, so a hard-coded number just goes stale.
5. **Zero-progress outcome** — `improve-worker` defines the acceptable no-change outcome.
6. **Point at existing working scripts** — if a benchmark/training script
   already exists and works, say "base your work on `<path>`, do not write
   from scratch". Otherwise workers reinvent the wrapper and re-hit known
   pitfalls.
7. **Keep it lean** — don't re-list prior attempts; the loop already feeds each iteration's work report back, so past tries are visible there. Cut anything the worker re-derives. A shorter goal re-reads better every iteration.

## Master Discipline During Loop Execution

Each judged iteration delivers one child report to the manager and wakes it. Use the delivered header only to locate the
report; audit that report against the live goal, checking its verdict, declared KPI readings, and consistency with goal
priority.

Drift signals are `report_valid=false` in the header, a failing semantic audit, or a reported runtime above the task's budget.

On a drift signal, the master may edit `goal.md` without waiting for the user only by adding constraints or its
runtime decision to an end `## Steering appendix` (created on first use) or by reordering existing goals.
Keep every other byte unchanged, including KPI numbers, acceptance lines, iteration count, and merge-back setting.
Quote the full diff in the master's chat report. If the user reverts `goal.md`, undo the edit; it takes effect starting
the next iteration.

The master may stop or cancel its own loop. Its reply states the stop and how to restart the loop. Without a drift
signal, no edit.

## Planner / Executor Separation

For large "elephant" improvements, split planning from execution:

- **Planner**: Optional pre-loop planning orchestrated by the master. A separate `script-run` task may profile the repo and return its reading in small material. The levers in `plan.md` and their acceptance criteria are the master's own, never a worker's: the master writes `plan.md`, passed to the loop with `--plan-file`. The profiling task may use a different backend/model through `delegate --backend <id>`.
- **Executor**: Improve loop iterations read `goal.md`, optional `plan.md`, and previous iteration summaries. Each worker decides how to implement the current highest-priority incomplete lever, not what to tackle. Ordering comes from `plan.md`.
- **Elephants first**: Order levers by impact/headroom, not ease. Multi-iteration levers are expected and normal.
- **Plan is optional**: Small tasks can skip the planner and omit `--plan-file`, preserving the original thin-goal behavior.
- **Re-steering**: Both `goal.md` and `plan.md` are re-read each iteration. The user can edit either mid-loop to steer subsequent workers.

## Example Structure

```
Read skills: improve-worker, <domain-skill-1>, <domain-skill-2>, <infra-skill>.

<Context: current metrics, target, gap size.>

Focus on:
(1) <highest priority goal — what to achieve, not how>
(2) <second priority goal>
(3) <lowest priority — cleanup, readability, etc.>

Follow the methodology in improve-worker and <domain-skill> strictly.
Zero progress is acceptable — record what was tried and metrics.
```
