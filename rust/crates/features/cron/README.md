# `charliebot-cron`

Scheduled tasks in `config.d/cron.d`: their `/api/cron/tasks` routes, loading and validation, the scheduler, the
scheduled handlers, the binding of a task to its session, and the recovery of a task's step sequence.
[entry.rs](src/entry.rs) registers each part, so start there.

- The scheduler ticks once a minute, and every due fire that a tick decides writes one outcome line to the server
  log   ([fire_timing.rs](src/fire_timing.rs) owns the tick and the causes of a late fire,
  [fire_log.rs](src/fire_log.rs) the line).
- A task that names an `improve_host` is held while that host awaits the user's approval, and the hold shows as a Waiting
  on you item ([host_gate.rs](src/host_gate.rs)).
- `boundary.rs` is the leaf module that the scheduler and the sequence controller share, which keeps the module graph free
  of a cycle.
