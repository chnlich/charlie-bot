# charliebot-wiring

The composition root both binaries share. It owns the runtime registrations and the package registration list in
the server's order. The server binary and the CLI binary both register the packages through this crate, so a
package added here reaches both and the two lists cannot drift.

To add a package, add its `package(...)` call to `register_all` in [entry.rs](src/entry.rs); its place in that list is
its registration order. The server keeps the late cells of `register_all` and fills them with `build_objects`; a CLI
command that needs only the hooks calls `hooks`.

A binary calls `helper_entry::run` before it registers anything. A package that starts the running executable again as
its helper, such as the OpenCode relay, gets its argument check in [helper_entry.rs](src/helper_entry.rs), so neither
binary names the crate that starts the helper.
