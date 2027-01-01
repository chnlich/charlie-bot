# charliebot-tasks

This crate owns manager turns and task execution: delegation, worker runs, the worktree lifecycle, review and landing.
`MasterQueue` holds the per-session work queues. Each session consumer runs one manager turn at a time and persists its
events through `charliebot-store`. `Dispatcher` owns the durable task inputs, run claims and child reports.

[TaskRuntime::build](src/task_runtime.rs) connects the queue, dispatcher, completion handler and execution adapter.
[register](src/entry.rs) adds the routes, the recovery and let-go steps and the crate's other hooks.

## Task completion

`completion::TaskCompletion` owns closing, cancelling, reopening and acknowledging a task ([completion.rs](src/completion.rs)).

- A run end that pauses delivery, because the worker holds a pending trigger or unprocessed input, tells the initiator
  nothing.
- A child manager turn that ends with an error sends its initiator one notice with the error, the run id, the inputs the
  turn consumed and what runs again.
- A close is refused while a run of the session is live or waiting to start.
- A queued or live retry holds an older failure report. A later failure, interruption or report to the parent
  supersedes it. A successful run blocked for lack of a reviewer is held only while the later run is pending
  ([later_run.rs](src/later_run.rs)).

## Git worktree and remote helpers

Task runs and the improve loop share the Git helpers in [git.rs](src/git.rs). [git/process.rs](src/git/process.rs) runs
Git with a time limit through `charliebot_core::git::output_within`, and the `test-hooks` feature exposes timeout
overrides.

## Input dispatch and master triggers

The execution and completion stages supply the dispatcher's executor and post-finish traits
([dispatch.rs](src/dispatch.rs)). The dispatcher also implements `charliebot_services::sequence::SequenceDispatch` for
sequence controllers. It deduplicates inputs by input id.

A Run with a sequence kind that no registered controller claims, because its package was deleted, is never launched. A
finish logs `sequence_run_without_controller`, a launch fails before any process starts, and recovery closes an unlaunched
run as `interrupted` while it leaves a launched one alone.

## Startup recovery and shutdown

The recovery step runs before the port opens. It settles each node: it re-attaches the manager turns that are still alive
and collects the runs that exited while the server was down. The launch steps run after the port opens. They replay the
follow-ups that the crash window lost, deliver pending close reports, launch pending inputs and restart held runs
([recovery.rs](src/recovery.rs) and [recovery/launch.rs](src/recovery/launch.rs)).

A new recovery step must keep two properties:

- Each step consumes its work under the control lock or applies it under a stable id, because a live message for the same
  session may arrive first.
- The boot marker is written only after every launch ends, so a stop before then makes the next boot repeat the pass.

A resumed manager turn carries no input ids and waits behind the session's queued turns, and the boot pass never waits on
it. A re-attached or drained worker run ends through the same handling as its first launch
(`TaskExecutionAdapter::end_worker_run`). A resume whose backend or model no longer resolves fails the run and tells the
parent ([resume_refusal.rs](src/resume_refusal.rs)).

A running agent keeps running across a restart, and the next boot re-attaches it. On SIGINT and on a failed bind, the
let-go step runs after the services stop: a turn with a durable record detaches, and an uncovered turn terminates.
SIGTERM skips that step ([recovery.rs](src/recovery.rs)).

## Task-run worker

`worker::Worker` runs one task run's process, or a chain of processes when the backend lifecycle relays it. Each process's
events are appended to the run's events log and broadcast on the thread's channel, and terminal events close the run
([worker.rs](src/worker.rs)). A process ended by a signal records the negated signal number as its exit code.

Before a successful turn of an open task ends, a missing declared output goes back to the run in the same turn, unless
the session has a pending trigger or the run declared a blocker. The close checks the outputs again as the final gate
([expected_outputs_turn.rs](src/expected_outputs_turn.rs)).

The `test-hooks` feature of the crate lets tests reach the worker's build and event paths directly.

## Prompt assembly

[Prompt assembly](src/prompts/coherent.rs) builds a snapshot of the instructions for a run, and
[prompts/mod.rs](src/prompts/mod.rs) states the block order. A change to a source while the snapshot is read starts
another pass, and a source that keeps moving fails the launch. Use `prompts::assemble_coherent_snapshot_for_launch` for a
launch: it offloads the blocking reads. A new turn contribution registers its segments through the hooks, as the
[memory contribution](../../features/memory/src/turn_contribution.rs) does.

## Tests

`tests/` holds the integration cases by area, such as `dispatch.rs`, `recovery.rs`, `delegate.rs` and `worker.rs`.
`tests/prompt_snapshot_golden.rs` checks the block order of each contract and refuses a stored snapshot that does not
match its content. It compares no prompt text, so a wording edit does not change it. `tests/turn_golden.rs` replays
recorded streams through the queue. Tests run scripted `/bin/sh` processes and start no agent CLI.
