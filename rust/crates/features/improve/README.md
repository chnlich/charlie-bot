# `charliebot-improve`

The improve loop: `charliebot improve start` runs an iterative worker loop on the task tree as one sequence. The loop's
state lives under `sessions/<sid>/loops/`; the sequence controller owns every Run whose `sequence_ref.kind` is
`improve`. `register` mounts the routes and the controller ([entry.rs](src/entry.rs)); the wiring crate's package list,
[entry.rs](../../app/wiring/src/entry.rs), calls it.

- An iteration that waits for a job registers a trigger and ends its run, and the loop continues it in the same
  conversation when the trigger fires ([round.rs](src/round.rs)).
- An iteration that reports its goal's target as met is checked by a second worker, and a confirmed target ends the loop
  ([target_check.rs](src/target_check.rs)).
- The loop takes its backend from the request, else from `backends.calls.improve`, else from the session that starts it.
  A pooled
  iteration whose member fails on quota cools it, so the next iteration selects again.
- A restarted server goes on with a running loop, so the child id is derived from the loop id, and each Run id from
  the loop id and the iteration number ([sequence.rs](src/sequence.rs)). A change to an id scheme
  would launch a duplicate for a loop that is already running.
