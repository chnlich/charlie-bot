# charliebot CLI

The Rust `charliebot` binary: the dispatcher over the caller-bearing subcommands plus the
runtime-owned ones (`src/commands/<name>.rs`, one file per subcommand). The shared client contract — base URL, auth
headers, the retry/readback split, JSON output, session resolution — lives in `charliebot-cli-common`
(`rust/crates/infra/cli-common`). This is the only CLI codebase. Two runtime-owned commands serialize local work
that must not overlap: `scan-run` for heavy scans and `compile-run` for full-workspace compiles.

## Contract tests

`tests/cli_contract/` runs the built `charliebot` binary as a process against a stub server. The stub answers each
request with the next scripted `{"status", "body"}` (or drops the connection for `{"drop_after_request": true}`), and
answers 500 once the script is spent. `main.rs` holds the root tests and lists the modules; `stub.rs` is the stub, and
it records each request's method, path, query, authorization, caller session and body; `support.rs` is the sandbox,
with a temp `CHARLIEBOT_HOME` whose config names the stub's port, a cleared environment and a 20 s timeout. Each other
module covers one command group.

A test checks the exit code, the requests the stub received (the method, the path and the one or two fields that
matter), and for a refusal or a dry run that nothing was sent or deleted. Tests do not compare stdout or stderr in full,
so an intended wording change does not break them. Add a test for a behavior that would break silently and cost real
damage: a token, a lost response, a dry run, a path escape. Do not record a command's output as a fixture.

A test that needs an agent CLI puts a stub in the sandbox's `bin/` directory, so no test starts a real one. A test that
reads a shipped prompt or template reads it from the checkout through `support::CHECKOUT`.

The tests carry `#[ignore = "integration"]` because each one launches the binary, so `cargo test --workspace --locked`
skips them. Run them with the command for ignored tests in `AGENTS.md`, "Test and Verification".
