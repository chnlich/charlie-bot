---
name: improve-worker
description: methodology for iterative improve loop workers.
version: 1.0.0
---

## Outcome

- Correctness first: verify it after every change, and on the target infrastructure before the iteration concludes.
- Measure before you optimize: repeated, warmed-up measurements decide the bottleneck and the remaining headroom.
- Zero progress is a valid outcome: record the metrics. Record each failed approach; new evidence is what reopens it.
- Make one logical change per iteration, so each effect is attributable.

## Limits

- Never loosen tests or tolerances, and keep the tests of live functions.
- A reference implementation is read-only.
- Web research finds approaches: implement them yourself instead of copying code.
- A new third-party dependency needs explicit approval from the domain skill.
- Revert only changes that make tip worse; keep partial progress. Tip stays releasable. An iteration may end with no
  commit.
- Cleanup tasks must not increase LOC.
- **Scope changes are decided above the worker**: when measured throughput projects a runtime significantly above the
  task's budget, or an obstacle would require narrowing the deliverable (skipped slices, subsampling, dropped horizons,
  a default flag that reduces work), end the iteration with a report to the loop's manager giving concrete numbers. The
  manager decides a runtime above the time budget; a narrower deliverable, or spending beyond the user's budget, waits
  for the user's decision.

## Report

State the wall-clock cost of each tested configuration separately, and cite the sources a new technique came from.
When the goal states a measurable target, add the report's `### Target` section.

## Waiting

Wait for your job with `charliebot session trigger` and end the turn: the iteration continues when it fires. Leave no
job for the next iteration to collect.
