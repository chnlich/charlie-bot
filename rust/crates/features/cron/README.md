# `charliebot-cron`

Scheduled cron tasks in `config.d/cron.d`. The crate owns the five `/api/cron/tasks` routes, cron task loading and
validation, the 60-second scheduler, scheduled handlers, task bindings and sequence recovery. The step-boundary
waiters in `boundary.rs` are the leaf module the scheduler and the sequence controller share. `host_gate.rs` holds the
host gate of a fire whose task names an `improve_host`, and the Waiting on you items that the gate's hosts
derive.

## Public API

- `register`, which adds the routes, the `cron` turn contribution, the session metadata slot, the startup backend
  reference check, the scheduler service, the sequence owner and the derived Waiting on you reader
- `GET /api/cron/tasks`, `PUT /api/cron/tasks/{name}`, `POST /api/cron/tasks`, `POST /api/cron/tasks/{name}/run`
  and `DELETE /api/cron/tasks/{name}`
- `config::StepConfig`, `config::ScheduledTaskConfig`, `config::ScheduledTaskError`,
  `config::validate_task`, `config::task_from_value`, `config::CREATE_MODEL` and `config::UPDATE_MODEL`
- `seed::SeedReport`, `seed::seed_default_cron_tasks` and `seed::setup_step`
- the `scheduler` service and its 60-second tick, which wakes on the minute grid; each due fire writes one outcome line
  to the server log, and a late fire's line and session message name its delay and cause (`fire_log.rs`,
  `fire_timing.rs`, and the prompt-fire admission in `scheduler/admission.rs`)
- the notice of a task file that stops loading (`scheduler/broken_files.rs`), and the record of a handler run that a
  crash cut off (`scheduler/cut_runs.rs`)
- the cron sequence binding, the stale-anchor wake duties, the weekly chat-history recycle and the recovery hooks
- the scheduled handler registration and lookup
