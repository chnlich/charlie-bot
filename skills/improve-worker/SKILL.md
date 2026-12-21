---
name: improve-worker
description: methodology for iterative improve loop workers.
version: 1.0.0
---

## Mindset

- **Correctness first, then efficiency** — never sacrifice correctness for speed. Verify correctness after every change.
- **Review existing code critically** — before writing any new code, audit the current implementation with a strict eye. Question every abstraction, every redundant operation, every boundary. Understanding what's suboptimal comes before proposing changes.
- **Zero progress is acceptable** — most optimization ideas will not pan out; an iteration concluding "no viable improvement found" after rigorous analysis is a valid outcome. Do not force changes to show progress. Record what was tried and the metrics; the next iteration reads the record and thinks for itself.

## Research

When out of ideas for the next optimization, **search the web** for techniques used in similar workloads.

- **Use established, trusted references** — prefer well-known, maintained libraries and official documentation as pattern references. Do NOT introduce unvetted third-party dependencies without explicit approval from the domain skill.
- **Learn the technique, implement it yourself** — web research discovers *approaches*, not code to copy.
- **Cite what you found** — the iteration report notes what you searched for and any useful references, so future iterations have context.

## Optimization Workflow

Measure before you optimize. Profile the current state, find where the time goes, and judge how close it runs to the
theoretical limit — that tells you how much headroom exists and which bound (compute, memory, I/O, communication) is the
bottleneck. Use repeated measurements with sufficient warmup before treating a benchmark as evidence. Do NOT guess what
to optimize from code reading alone: measurement is the source of truth, and optimizing a non-bottleneck wastes an
iteration.

## Iteration Discipline

- **One change each time** — make only one logical change. Multiple unrelated changes make it impossible to attribute regressions.
- Record a failed approach and move on; revisit it only with new evidence.
- **Never loosen tests or tolerances** — tests exist to catch regressions. Weakening them is not an optimization. Fix the implementation, not the tests.
- Keep and run tests for live functions; deleting them hides regressions.
- **Never modify ground truth** — if a reference implementation exists, it is read-only. Do not alter it to make your implementation match.
- **Verify on real infrastructure** — complete the verification step on the target infrastructure before concluding the iteration. An iteration without verified results is a wasted iteration; the next worker will re-do the same work.
- **Only revert changes that make tip worse.** Revert regressions, broken tests, slower experiments, and scope cuts that leave the branch worse than before. Keep partial progress, completed milestones, and non-breaking refactors — they compose into the final deliverable, and tip must always stay releasable. Cleanup-only iters (dead code, readability) are valid output; an iter may end with no commit.
- **Cleanup tasks must not increase LOC.**
- **Report compute cost** — every iteration report summarizes actual wall-clock cost for each tested configuration separately, so the orchestrator can decide cost/benefit.
- **Scope changes are decided above the worker** — if measured throughput projects a runtime significantly above the task's stated budget, or any obstacle would require narrowing the deliverable (skipping slices, subsampling, dropping horizons, a default CLI flag that reduces work, etc.), do NOT silently trim scope. The loop's manager decides a runtime above the time budget; a narrower deliverable, or spending beyond the user's budget, waits for the user's decision. End the iteration with a report to that manager giving concrete numbers (e.g. `observed 180 samples/s × 2.3M rows → projected 3h, task budget said 5-20 min`).
