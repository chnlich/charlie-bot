# charliebot-wiring

The composition root both binaries share. It owns the runtime registrations and the package registration list in
the server's order. The server binary and the CLI binary both register the packages through this crate, so a
package added here reaches both and the two lists cannot drift.

## Public API

| Rust item | Role |
| --- | --- |
| `register_all` and `hooks` | the composition root both binaries share |
| `helper_entry::run` | the argv entries a binary serves before it registers, the OpenCode relay among them |

The registration order lives in [entry.rs](src/entry.rs). The server uses `register_all` to retain the late cells
that `build_objects` fills. CLI callers that need only the hooks use `hooks`.

`helper_entry` owns the argv check both binaries make before registration. The OpenCode backend spawns its relay as a
child of `std::env::current_exe()`, so the server and the CLI both re-enter themselves through `--opencode-relay`; the
check lives here, and neither binary names the backend crate that spawns it.
