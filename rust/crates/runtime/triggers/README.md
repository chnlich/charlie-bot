# `charliebot-triggers`

Delayed or watched triggers for the Rust server. The crate owns the internal schedule and cancel routes, durable
trigger records, waiters and startup recovery. The server starts the trigger step after task recovery has completed.
A call from a session cancels only that session's own triggers.

## Public API

- `register`
- `triggers::ScheduleTriggerRequest`, `triggers::TriggerCreateError` and `triggers::TriggerManager` with
  `TriggerManager::new`, `create_trigger`, `list_triggers`, `cancel_trigger` and `recover_pending`
- `triggers::LocalPid`, `triggers::RemotePid` and `triggers::SlurmJob`, the three watch targets
- `triggers::MAX_PENDING_TRIGGERS`
- `triggers::routes` and `triggers::ROUTE_PATTERNS`
- `charliebot_tasks::completion::PendingTriggerCancel`, implemented by `TriggerManager`; `build_handles` in
  `charliebot-session-api` hands the manager to task completion, and a worker's session cancel cancels the worker's
  pending triggers through it

A cancel of a `--cmd` trigger also ends its wrapper's process group, after the wrapper's PID, start tick and exit-file
marker check (`triggers/launch_end.rs`). A `--watch` target is never ended by a cancel. A `--cmd` trigger with no
recorded start tick is not signalled: a check that sends no signal lets the cancel complete when the wrapper has
ended, and otherwise the cancel answers 409 with the reason and the trigger stays pending.

When the end of a timed `--cmd` command fails (its ssh or local check fails, or its output is not one of the outcomes),
the trigger is saved cancelled and its waiter is aborted, all of the trigger's ends are still attempted, and the cancel
answers 409 with a statement that names the host and PID that may still run (`CommandEndFailed`). A repeat cancel of
the cancelled trigger retries the end of its timed commands: it answers 200 when it ended one, and 409 `already
cancelled` when none was left running. A repeat cancel does not retry the untimed refusal. A worker's session close
keeps its close and lists each failed end in `failures`, with the cancelled triggers in `cancelled_triggers`.

`TriggerManager::list_triggers` has the public signature
`pub async fn list_triggers(&self, session_id: &str) -> anyhow::Result<Vec<charliebot_store::trigger_files::PendingTrigger>>`.

A trigger that has not ended lies at the top of its session's `triggers` directory, and a fired or cancelled one in
`triggers/ended` (`charliebot_store::trigger_files` owns the layout). A release without `ended` reads only the top, so a
rollback hides ended records and never reads one as pending. The trigger step (`src/ended_move.rs`), held
with the other startup disk reads until the first session list, moves the ended files still at the top.

The models keep the discriminator and field order of the stored trigger records, so a recorded trigger file
loads unchanged. A scheduled trigger reaches the existing dispatch admission path with its trigger id as the stable
input id.
