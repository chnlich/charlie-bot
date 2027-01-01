# charliebot-agents

This crate owns the process transport below the agent backends and the launch machinery they build on: spawning,
following the output, cgroups and kill, backend pools and quota cooling, the agent environment, and the ACP client.
[lib.rs](src/lib.rs) lists the modules.

Raw-log children write to inherited append files, and a follower checkpoints processed lines, so a restarted server
can resume the same run ([transport](src/transport/mod.rs)).

A child with a parent-death signal is spawned from one thread that lives as long as the process, because
`PR_SET_PDEATHSIG` follows the thread that created the child ([spawn.rs](src/transport/spawn.rs), which also states how
each spawn setup sets nice).

`register` installs the session cgroup step before recovery ([entry.rs](src/entry.rs)).

## Tests

The crate tests process transport with `/bin/sh`, `/bin/sleep` and synthetic NDJSON. Fake agent programs are not written
as executables: Cargo builds `src/bin/fake_program.rs` once, and each fake is a symlink named for its role that points at
that binary. The tests of the backend crate under `rust/crates/backends/all` link the same helper. No test starts an
agent CLI or server.

## Backend crates

The agent backends are one crate, `charliebot-backends` under `rust/crates/backends/all`, with one driver per backend
type under `src/drivers/<name>`. Cargo and the structure test hold the backend group boundaries around that crate.

To add a backend type, write its driver there, list it in `drivers/mod.rs`, give it a `register` that adds the type to
the hooks, and add its
package to `register_all` in the [wiring crate](../../app/wiring/src/entry.rs).
