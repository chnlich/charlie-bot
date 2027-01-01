# `charliebot-store`

The store is the single writer for session metadata and chat event logs. It also keeps run records, task facts and
prompt bodies. Keep feature-specific files with the package that uses them.

This page gives the contracts a caller must keep. Read the signatures and doc comments in the crate
(run `cargo doc -p charliebot-store` from `rust/`), whose source is in [rust/crates/runtime/store/src](../rust/crates/runtime/store/src).

## How it fits

`Store::new` takes the config, the metadata slots that packages registered and the runtime hooks (`StoreHooks`).
A missing hook fails the construction. The store calls these interfaces directly. The
[plug-in registry](registry.md) implements them.

Features can supply a metadata slot for fields in `metadata.json`, and an event
renderer for an event type of their own (`RuntimeEventHooks`). A built-in event type, or one that two renderers claim,
fails the construction.

## Metadata and listing

- An update reads the file again under the session's lock and saves it atomically. No public method saves a metadata
  object that the caller has cached.
- `update_slot_fields` and its variants accept a nonempty set of fields registered by the named owner.
  Check their types before calling. The timed variant also sets the activity time. Use explicit times for replay.
  [store.rs](../rust/crates/runtime/store/src/store.rs) owns these updates and their fresh read-back.
- Slots at the same position follow registration order. Unknown extra keys survive an update.
  [metadata.rs](../rust/crates/runtime/store/src/metadata.rs) defines placement and transient fields.
- A metadata write does not wait for the disk. [fsutil.rs](../rust/crates/infra/core/src/fsutil.rs) states what a power
  loss can leave and which reader copes with it.
- Session listings show the archived state that the task-tree facts imply, and leave the metadata files as they are.

## Chat event log

- Pass a JSON object. An append adds `id` and `timestamp` when the respective keys are absent.
  `append_chat_event` returns after the line is on disk.
- `append_chat_event_locked` does not wait for the sync, so the control lock is not held across the sync. Release the guard
  with `ControlGuard::release` before you report success.
- In a range read, the index counts physical lines: blank and malformed lines keep their index and hold no event. An index
  counts the archived events first, then the live lines.
  Use the whole history for task facts and the live segment for current chat. See
  [events.rs](../rust/crates/runtime/store/src/events.rs) for how the archive offset bounds the history.
- A shared read returns an `Arc` snapshot that a later append leaves unchanged.
- To read a live log incrementally, use [log_growth.rs](../rust/crates/runtime/store/src/log_growth.rs), and check
  `LiveLogRead::resumed` before you reuse an earlier result.
- `archive_events_before` moves old events to the archive. Invalid UTF-8 in the live log, or an event before the split
  point that [recycle_split.rs](../rust/crates/runtime/store/src/recycle_split.rs) refuses, fails it and writes nothing.
  Events appended during the move stay live.
  [archive_recycle.rs](../rust/crates/runtime/store/src/archive_recycle.rs) describes the locks and the crash repair.

## Run records

[run_records.rs](../rust/crates/runtime/store/src/run_records.rs) owns the record format, the methods and the facts a
run writes to the chat log.

- The `_locked` methods take the `ControlGuard`, a guard bound to the store that issued it.
- Supply the task spec at registration to pin its body for the run. A retry can pin its own spec.
  Registering or claiming input ids records their claim time in the same write.
- The finish fact is written before the record that mirrors it. A repeated finish repairs a missing mirror, and the
  payload of the first fact stays. For histories with multiple finishes, the last fact determines the outcome.
- A stop request is recorded before the process is checked or signalled outside the lock.
- A listing cursor carries its order, and reading it under the other order is refused.

## Task tree

[task_tree.rs](../rust/crates/runtime/store/src/task_tree.rs) owns the task nodes, the state folded from their facts and
the delegation rules.

- Task state, run outcomes and acknowledged inputs come from the facts in the chat log, archive included.
- `check_task_authorization` accepts only an open manager task and rejects a closed ancestor it finds.
  A missing ancestor ends the walk as if open. This check does not prove the tree is complete.
- Which fields of a node a caller may change depends on who calls (`patch_task`). The system caller can only
  move a node. Supply blockers for pending inputs and undelivered reports. For subtree archive and its authority
  checks see [completion.rs](../rust/crates/runtime/tasks/src/completion.rs).
- When starting a fresh native conversation, request a reset with `record_native_anchor_with_reset` so that
  the previous conversation id cannot be reused.
- Prompt bodies are immutable files named by their hash, and prompt-change facts point to them.
- A task-tree change notice tells the sidebar to fetch the row again. A failed notice does not fail the write.

## Session fork and elone

A fork copies a prefix of a session's history into a new session. An elone replaces a manager session: the successor takes
over its child tasks, listened places and schedule bindings, and the source is closed and archived. The elone of a worker session
is a fork that also moves the places and archives the source.

Both elones carry over status and closed item ids. A plain fork starts without status.
[history_spawn.rs](../rust/crates/runtime/store/src/history_spawn.rs) publishes the child log as a unit.
Waiting messages move with their places. If a place transfer fails, the source is still open but some places
may already belong to the successor. Check ownership before retrying.
[session_fork.rs](../rust/crates/runtime/store/src/session_fork.rs) owns blocker checks and close-report
redelivery for a manager replacement and defines the callbacks the caller supplies.

Pending triggers do not transfer. [triggers.rs](../rust/crates/runtime/triggers/src/triggers.rs) handles
cancellation when the archived source can no longer receive a trigger.
[fork_routes.rs](../rust/crates/runtime/session-api/src/fork_routes.rs) resolves the backend and dispatches the
first run. The elone prompt lists pending waits for the successor to recreate when the route can read them.
An unreadable list produces a warning and the takeover can still proceed.

## Task errors

[error.rs](../rust/crates/runtime/store/src/error.rs) defines the refusal and failure classes. Routes turn them into HTTP
answers with [task_errors.rs](../rust/crates/runtime/services/src/task_errors.rs).

## Runtime event bus, message model and busy state

- `persist_and_broadcast` appends an event and sends it to subscribers when the session has a live aggregator. The
  append creates none, so a caller that wants live delivery calls `prime_aggregator` first.
- A caller that appends under the control lock primes before taking it, appends, and announces with
  `announce_appended_event` after the release, passing the epoch that `prime_aggregator` returned.
  A stale epoch suppresses delivery. Priming skips creation while aggregator builds are held.
- [streaming.rs](../rust/crates/runtime/store/src/streaming.rs) owns the channels and how stream frames are merged.
  [session_events.rs](../rust/crates/runtime/store/src/session_events.rs) owns event delivery, and
  [store.rs](../rust/crates/runtime/store/src/store.rs) the busy marks.

## Test write faults (`write-faults` feature, test-only)

[write_faults.rs](../rust/crates/runtime/store/src/write_faults.rs) makes the store's own chat appends and run-record
writes fail with a chosen errno. No production crate enables the feature. A crate that needs it in tests adds a
`[dev-dependencies]` entry with `features = ["write-faults"]`.

Keep the fault guard alive for the test. Dropping it removes the fault from that store. A failed record write
can leave its directory in place. Use the guard's hits to distinguish a failed attempt from a later retry.
