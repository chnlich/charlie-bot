# `charliebot-triggers`

Delayed or watched triggers for the Rust server. The crate owns the internal schedule and cancel routes, durable
trigger records, waiters and startup recovery. The trigger step is registered after task recovery has completed.
The cancel route answers an agent run token only for the triggers of the session that token names.

## Public API

- `register`
- `triggers::ScheduleTriggerRequest`, `triggers::TriggerCreateError` and `triggers::TriggerManager` with
  `TriggerManager::new`, `create_trigger`, `list_triggers`, `cancel_trigger` and `recover_pending`
- `triggers::LocalPid`, `triggers::RemotePid` and `triggers::SlurmJob`, the three watch targets
- `triggers::MAX_PENDING_TRIGGERS`
- `triggers::routes`, `triggers::ROUTE_PATTERNS` and `triggers::trigger_step`
- `charliebot_tasks::completion::PendingTriggerCancel`, implemented by `TriggerManager` and registered in startup state
  by `trigger_step`; a worker's session cancel cancels the worker's pending triggers through it

A cancel of a `--cmd` trigger also ends its wrapper's process group, after the wrapper's PID, start tick and exit-file
marker check (`triggers/launch_end.rs`). A `--watch` target is never ended by a cancel. A `--cmd` trigger with no
recorded start tick is not signalled: a check that sends no signal lets the cancel complete when the wrapper has
ended, and otherwise the cancel answers 409 with the reason and the trigger stays pending.

`TriggerManager::list_triggers` has the public signature
`pub async fn list_triggers(&self, session_id: &str) -> anyhow::Result<Vec<charliebot_store::trigger_files::PendingTrigger>>`.

The models keep the discriminator and field order of the stored trigger records, so a recorded trigger file
loads unchanged. A scheduled trigger reaches the existing dispatch admission path with its trigger id as the stable
input id.
