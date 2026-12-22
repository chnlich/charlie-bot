---
name: language-port
description: >
  Rules for porting a live service to another language behind a parity harness.
  Use when you plan, split, specify or run such a port.
---

# Language port

A language port rewrites a live service in another language; traffic switches when the new version matches the old. A
port takes its longest parallel chain plus its serial tail (catch-up with the old main line, scale checks, trial,
rehearsal, switch), so keep work and failures off the tail.

## Production-scale gate

- From the first stage, measure boot time, peak memory and read-endpoint latency against the old version on a sandboxed
  copy of the production data: the server writes only its copy, with no network, its own port and its own process group.
- Gate each stage and the switch on these values and on parity.
- Parity compares results only: name in the spec each read the old code caches, and add a test that counts the reads.

## Libraries

- Use a maintained library of the new language wherever one does the job, and name it in the spec for each library the
  old code calls. A hand-written replacement passes parity and can run far slower.
- For an old-version format that no library produces, hand-write only the format layer, not scanning, escaping or
  compression.

## The old main line during the port

- Merge the old main line into the port branch throughout; a parity row a merge turns red goes to the line that owns
  its module.
- From the final catch-up to the switch, pause scheduled jobs that change the main line and hold behavior changes. Move
  the baseline before the checks that measure it.

## Specs and tests

- Size each task to land in one pass: list the old tests it ports and the private interfaces the ported code calls.
- A blocked review takes no answer: a merge spec states the resolution of each two-sided change and every decision the
  review can raise.
- Time-dependent tests take an injected clock, and every test and acceptance command has a timeout.

Dispatch of ready tasks follows `prompts/task_manager.md`.
