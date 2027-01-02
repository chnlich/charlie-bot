---
name: improve-worker
description: Use for work whose goal is speed, latency, throughput or resource use, and in improve loop iterations.
version: 1.0.0
---

## Outcome

- Correctness first: verify it after every change, and on the target infrastructure before the iteration concludes.
- Measure before you optimize, repeatedly, on the data and in the cold or warm state that the user waits on. For a
  path that runs often, or whose work grows with data, calculate the least time its needed work takes from its
  bytes, operations or cycles and the hardware's rates, under the constraints that hold, and show that calculation
  in the report. Take the largest gap first, and continue until the rest is explained or too small for the user to
  notice.
- Remove work that the answer does not need before you make that work faster. A cache is a repair when that least
  time itself misses the target. Give a path that is neither frequent nor growing its smallest fix.
- Zero progress is a valid outcome: record the metrics. Record each failed approach; new evidence is what reopens it.
- Make one logical change per iteration, so each effect is attributable.

## Limits

- Never loosen tests or tolerances, and keep the tests of live functions.
- A reference implementation is read-only.
- Web research finds approaches: implement them yourself instead of copying code.
- A new third-party dependency needs explicit approval from the domain skill.
- Revert changes that make tip worse and speed changes with no measured gain; keep other partial progress. Tip stays
  releasable. An iteration may end with no commit.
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
