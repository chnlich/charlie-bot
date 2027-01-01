# CharlieBot server in Rust

`charliebot-server` serves the CharlieBot web page and API. The packages register their routes and page parts into it,
and it runs them behind an access gate, transport compression and a request log. It holds the home writer fence, so no
second server process serves the same home.

## Build

From `rust/`, with the toolchain that the CI workflow installs:

```sh
cargo build --release --locked -p charliebot-server -p charliebot-cli
```

The server refuses to start without the `charliebot` CLI beside its own binary.

An instance with build hosts (`remote_run.hosts`) sends the same Cargo command through
[`dev/remote-run/cargo-slot.sh`](../dev/remote-run/README.md).

The [CI workflow](../.github/workflows/ci.yml) defines the Rust jobs and their commands.

- `release-build` builds `charliebot-server` and `charliebot` in release mode without tests, so the binary stays a plain
  release build. A push to `main` uploads both binaries and their `sha256sums.txt` as the artifact
  `charliebot-server-<full commit sha>`, kept for 30 days; a manual run keeps its binaries for 1 day.
- `rust-test` runs the Rust tests through `cargo nextest`, the structure tests among them, and fails any doc-test that
  runs, because a doc-test carries no per-test time. It also fails a unit test over the alone-time gate: 0.15 s, or
  0.1 s for a test that the pull request touches ([dev/check-unit-test-time.mjs](../dev/check-unit-test-time.mjs)). An
  untouched test over the gate is measured again on a second machine, in `rust-test-recheck` (`frontend-test-recheck`
  does the same for `frontend-test`). The `-junit` artifacts of these jobs name the tests that the time check failed,
  and the landing gate compares them with main's.
- `rust-lint` runs clippy over all targets with warnings as errors, the formatter check and the static guards.

The same workflow runs the frontend and integration suites. The [PR body workflow](../.github/workflows/pr-body.yml)
checks the pull request contract.

## Run

A new home needs a configuration that lists a backend. From the checkout root, after the build:

```sh
mkdir -p /tmp/charliebot-demo/home
cp configs/config.example.yaml /tmp/charliebot-demo/home/config.yaml
CHARLIEBOT_REPO_ROOT="$PWD" \
CHARLIEBOT_HOME=/tmp/charliebot-demo/home \
  rust/target/release/charliebot-server
```

The example configuration binds `127.0.0.1:18498`; change `server.port` when another server holds that port. Add
`--check-config` to the last command to run the same configuration checks without starting the server or taking the home
writer fence. The check prints `config ok` and exits 0 on success. It exits 4 when the only problems are missing
credentials or programs named by `config.star`, and 1 for invalid configuration. See
[server_flags.rs](crates/infra/core/src/server_flags.rs) for how startup handles exit 4. Invalid command-line usage
exits 2.

- `CHARLIEBOT_REPO_ROOT` (required) names the charlie-bot checkout whose `configs/` the server serves. The server reads
  its served directories, `web/` (page templates, page packages `web/<kind>/<name>/static` and `templates`, and static
  assets), `prompts/`, `skills/` and the markdown of `dev/improve/` and `dev/cron/` (cron prompt files), from the
  directory of the running binary when that directory holds the directory, as a release directory does, and from the
  checkout otherwise. The binary exits 1 when the variable is unset or the `web/` tree it reads holds no
  `web/templates`.
- `CHARLIEBOT_HOME` selects the profile home: unset or blank is `~/.charliebot`, otherwise an absolute or `~` path.
- The home's `config.star`, else its `config.yaml`, sets `server.host` and `server.port`. `credentials.yaml` sets
  `charliebot.access_key`; an empty or absent key turns access-key auth off.

Startup loads and checks the configuration, and refuses one without a `backends.options` entry or a
`backends.calls.new_session` target; a configuration or `credentials.yaml` error exits 1 with a message naming it. It
then takes the home writer fence: when another process holds it, the binary logs
`server_startup_refused_home_writer_fence` and exits 3. Once the home is initialized and the port is bound, it logs
`server_ready`.

During startup the server handles a stop signal at the next safe point. After startup, WebSocket closure, HTTP
drain and service shutdown share one deadline from the signal ([stop_budget.rs](crates/app/server/src/stop_budget.rs)
and [lifespan.rs](crates/runtime/services/src/lifespan.rs)). The server releases the fence and logs
`charliebot_shutdown`. SIGTERM then raises its default signal action and skips the let-go steps. SIGINT runs them
outside the deadline, then exits 0 ([main.rs](crates/app/server/src/main.rs)). A failed bind logs `bind_failed` with
no `server_ready`, runs the let-go steps and exits 1.

Logs are text lines on stdout in the `logline` grammar, which `charliebot_core::logline` writes, reads and documents.
Every HTTP response logs one `http_request` line ([request_log.rs](crates/app/server/src/request_log.rs) names its
fields); a request whose client left before the response has `left=true` in place of `status`.

## Test

- With build hosts configured, run compiles and tests through `dev/remote-run/`: `run.sh` for any command,
  `cargo-slot.sh` for Cargo.
- The Rust suite is `cargo test --workspace --locked` from `rust/`; CI runs the same suite through
  `cargo nextest run --locked --profile ci`. The suite skips the `#[ignore = "integration"]` tests:
  `dev/check-pre-land.sh` runs the static checks, `cargo fmt --check`, and the structure tests with the ignored tests
  included, and `charliebot land` runs that script on a head before it writes main. For another crate's ignored
  tests, use the command in `AGENTS.md`, "Test and Verification".
- The frontend JavaScript tests are `node --test` from `web/`, as CI does.
- The agent environment on the agent host refuses the toolchains that `dev/remote-run/README.md` lists.
- When the runner exits 86 or 87, end the run and report the blocker with the link it prints.

Some tests compare output with recorded expectations, which live beside the tests that read them.

### Shell-script tests

`charliebot-shell-harness` (`crates/infra/shell-harness`) runs a repository shell script for real, against stub
commands. The sandbox puts the stub directory first on `PATH`. This example runs a Bash stub in the sandbox.

```rust
use charliebot_shell_harness::{self as harness, Sandbox};

let sandbox = Sandbox::new();
sandbox.stub("tmux", "exit 0\n");
let mut command = harness::command("tmux", &sandbox.env());
let run = harness::run(&mut command);
assert_eq!(run.code, 0, "{}", run.describe());
```

`harness::spawn` starts a background process, such as a stand-in server. Stubs are shell scripts or Rust programs.
`sandbox.install_systemd_stubs()` adds the `systemctl` and `systemd-run` stubs for the
launcher, and `sandbox.scope_records()` lists the scopes `systemd-run` started. A service that the stub starts (one
without `--scope`) expands its command's `${...}` forms as systemd does, unless the call passes
`--expand-environment=no`. The switch tests in `crates/app/script-tests/tests/switch_server/` show the full pattern,
including the stand-in servers that the release roots copy.

A test that runs a program of another workspace package takes it from `harness::built_binary(name)`. Cargo builds only
the selected packages' own programs, so when anything in the tree is newer than the program there, the call has
`cargo build` rebuild it or find it current. A test unpacked from an archive, as in CI, runs the programs that came with it.

A test that writes an executable and then runs it writes it with `harness::write_executable(path, body)`, or copies a
built program with `harness::copy_file(from, to)`. It does not write the file with `fs::write` or `fs::copy` and then set
its mode. A fork copies the write descriptors its process holds, and a copy held open for writing makes the run fail
with ETXTBSY when another test thread forks. Both helpers write the file in a `cp` child, so the test process never
holds a write descriptor on it.

Every test removes its temporary roots when it ends, whether it passed, failed or panicked. A root is a `TempRoot`
(a `Sandbox` holds one), and `TempRoot` is the only code that creates or removes these directories. A sandbox root is
named `charliebot-script-<pid>.<start tick>.<random>`: the name carries its owner, set by the one call that makes the
directory. Before a sandbox, `TempRoot::new` or `in_dir` creates a root, it checks the same parent directory and
removes each `charliebot-script-*` root whose owner has ended, leaving roots whose owners are alive. A directory of
an older name, with no owner part, is never removed. A root that cannot be removed or read panics with its path. Roots made with
`TempRoot::new` or `in_dir` carry no owner, so those roots themselves are not reclaimed after a kill.
To keep the roots of a failed test for inspection, set `KEEP_FAILED_SCRIPT_TEST_ROOTS=1`; it is off by default, so the
roots are removed. The keep switch is an environment variable because the test binaries use libtest's default harness,
which rejects an argument it does not know. A kept root carries a `KEPT_FOR_INSPECTION` marker, so the sweep leaves it.
A removal that a still-running process races with retries for up to 10 seconds before it fails the test.

## Development rules

- **A name that two crates agree on has one owner.** A file or directory name, an environment variable name, an event
  name or an HTTP path has one owner module, and the other crates reference that module's const or function.
  A `CHARLIEBOT_` environment variable name has one owner too: a shared foundation name sits in `infra/core`, and a
  feature's name beside its feature, as in `runtime/agents/src/gh_wrapper.rs`. The structure test
  `no_name_is_spelled_outside_its_owner` in
  `crates/app/structure/tests/structure.rs` protects each kind of name.
  A session layout name has one row each in `OWNER_TABLE`, and the crate that owns a new shared file or directory name
  adds its row in the same commit. A name that is also a feature id or an asset path segment (`artifacts`) has its row
  in `PATH_ARGUMENT_OWNER_TABLE`, which fails only a path call's argument. An event name needs no table edit: the rule reads `infra/core/src/event_types.rs`
  and takes one row for each whitespace-free value that holds `_`, except the names in `EXTERNAL_EVENT_NAMES`, whose
  spellings also appear in backend output the rule cannot tell apart. A `CHARLIEBOT_` environment variable name, an
  `/api/` route path or a package label has no table; the rule fails the name when two crates spell the same one. A route path lives where
  its route registers: that crate exports the path as a `pub const`, and `charliebot_cli_common::route::fill` fills its
  `{}` parameters.
  *Purpose:* a rename in one crate otherwise leaves the other crate compiling, and the break shows only at run time.
- **The process environment changes only at startup.** `runtime/agents/src/agent_environment.rs` is the one production
  module allowed to set or remove a process environment variable, and any such change runs before any thread starts.
  The server builds its agent environment as a value rather than rewriting its own process environment. The structure
  test `no_global_state_outside_its_owner` in `crates/app/structure/tests/structure.rs` checks the rule: a production
  call to `set_var`, `remove_var`, `setenv`, `unsetenv`, `putenv` or `clearenv`, and a production `use` of one, fail
  outside that file.
  *Purpose:* a write to the environment races with every thread that reads it, so one owner that runs first keeps that
  race out of the server.
- **A production `static` stays private to its module.** A production `static` has no visibility modifier; its module
  exposes mutable state through functions, and shared data that never changes is a `const` or an access function. The
  structure test `no_global_state_outside_its_owner` in `crates/app/structure/tests/structure.rs` checks the rule, a
  `static` declared inside `thread_local!` included.
  *Purpose:* a public static lets any module change shared state without the owning module's checks, so no reader can
  tell which code changed it, and the access function gives those checks one place to live.
- **The wiring list alone decides registration order.** The `register_all` calls in
  `rust/crates/app/wiring/src/entry.rs` set the order in which runtime and packages register, and each call names its
  package label.
  *Purpose:* routes, page parts, metadata keys, template paths and lifespan steps follow registration order
  ([docs/registry.md](../docs/registry.md)), so a second list that set that order would change the server's output
  with no diff to the wiring list.
- **Each file kind has one owner.** The owner module holds the file's paths, its record type, its line rules and the
  functions that decode and encode its lines, and other modules read and write the file through those functions, also
  when they only pass the path to a helper: the owner's decoder and encoder are the only ones code outside the owner
  reaches. The format table in the structure test (`FORMAT_TABLE` in `crates/app/structure/tests/structure.rs`) names
  each kind's owner and its functions, and fails a function that names one of them and also decodes or encodes a line
  in its body. A new file kind adds its row there.
  *Purpose:* a change to a file's format, location or bad-line handling then happens in one module, and a function
  that opens a kind's path and decodes its lines in one body fails `cargo test` instead of reading the file wrong at
  run time.

## Layout

The [workspace manifest](Cargo.toml) lists the members, all under `crates/`. Follow the crate links below for their
guides; `cargo doc` lists each crate's public items.

`crates/app/` — the two binaries and their composition:

- [`cli`](crates/app/cli/README.md) — the `charliebot` command line, and the helpers that `scripts/switch-server.sh` calls
- `mock-home` — the synthetic session home: `generate` writes it, `check` reads a served copy back against its manifest
- [`wiring`](crates/app/wiring/README.md) — the composition root both binaries share: the runtime registrations, the package list in registration order, and the process objects the registrations serve
- `script-tests` — the stand-in servers (`src/bin`) and the switch-server tests (`tests/switch_server/`)
- `server` — `charliebot-server`: startup, the middleware stack (access gate, transport compression, request log), the route families and graceful shutdown
- `structure` — the structure tests, which hold the "Development rules" above and the crate and module boundaries

`crates/backends/all/` — `charliebot-backends`, one driver per LLM CLI or endpoint backend under `src/drivers/<name>/`:

- [`anthropic_compatible`](crates/backends/all/src/drivers/anthropic_compatible/README.md) — Claude Code against a configured Anthropic-compatible endpoint
- [`antigravity`](crates/backends/all/src/drivers/antigravity/README.md) — the `agy acp` backend: each turn runs over the Agent Client Protocol, and mid-turn messages join the running turn
- [`charlie_code`](crates/backends/all/src/drivers/charlie_code/README.md) — the CharlieCode CLI against an OpenAI-compatible endpoint
- [`claude_code`](crates/backends/all/src/drivers/claude_code/README.md) — the cc-claude backend: option, lifecycle, environment, event translation, and the Claude Code usage source
- [`codex`](crates/backends/all/src/drivers/codex/README.md) — the codex backend type, its usage resolver and the Codex quota accounts
- [`devin`](crates/backends/all/src/drivers/devin/README.md) — the Devin CLI over ACP
- [`gemini`](crates/backends/all/src/drivers/gemini/README.md) — the gemini CLI in stream-json mode
- [`openai_compatible`](crates/backends/all/src/drivers/openai_compatible/README.md) — the `cc-openai-compatible` backend and the Anthropic Messages proxy its calls go through
- [`opencode`](crates/backends/all/src/drivers/opencode/README.md) — the opencode backend's shared server, session backend and usage source

`crates/features/` — one crate per product feature:

- `artifacts` — the session plan registry with its routes and verbs, the publish config, and the `artifact`/`publish` CLI
- `browser` — the shared Chrome connection and the routing of browser commands to the extension
- `chat_threads` — the Slack, Discord and Feishu thread sessions: their gateways, internal routes, thread verbs and turn contribution
- `code_server` — the code-server config section, the open route and the template global
- [`cron`](crates/features/cron/README.md) — scheduled tasks in `config.d/cron.d` and the scheduled handlers, such as the home backup, the run-log compaction and the remote runner's tree sweep
- `diag` — the write-only client timing telemetry route
- `diff_view` — the `/diff` page and the `/api/git` routes it calls
- `disk_sweep` — disk cleanup: the daily handler, the classes it may delete and their guards ([standing/](crates/features/disk_sweep/src/standing)), and the read-only `disk-sweep list` verb
- `drafts` — the approval card of a message or publication in the operator's name, and the send route
- `failure_triage` — the failure-triage scan: failed runs and error logs grouped by signature, judged in code and by one model one-shot
- `english` — the short English line shown beneath a web message
- `files` — the file server at `/absolute_filepath/{path}`
- `google` — the `charliebot google` command group: the account table, the consent and code exchange, and the authenticated requests
- `github` — the `charliebot github` command group, its draft-target validation and the draft sender
- `host_auth` — the host login status table at `/host-auth`
- [`improve`](crates/features/improve/README.md) — the improve loop: `charliebot improve start` runs an iterative worker loop on the task tree as one sequence
- `memory` — the labeled-entry memory store's server half and its turn contribution
- `side_question` — a side question asked beside a running manager session, answered by a read-only fork of its conversation
- `slack_auto_reply` — the list of automatic replies and their corrections
- `talk` — the Talk tab of the session page
- `taste` — the user's choice precedents: the append-only store, the `taste` CLI and the turn contribution
- `terminal` — the `/ws/terminal` route and its per-profile tmux and PTY relay
- `trace` — the Perfetto trace viewer and the merged-trace cache
- `usage` — the quota panel, the usage ledger capture and the token usage page
- `voice` — voice input: the live preview relay, the online upload transcription and the turn contribution
- `web_reply` — the internal routes behind `charliebot web` and the page's web-reply surface
- [`web_search`](crates/features/web_search/README.md) — the MCP web-search endpoint at `POST /api/web-search/mcp`

`crates/infra/` — the pieces every other crate builds on:

- `cli-common` — the shared subcommand plumbing: argument parsing, session resolution, the internal-API client and the exit codes
- `compat` — the request and response pieces every crate shares: JSON bodies, validation errors, routing, static files and the chat page's session links
- `config-star` — `config.star`, the host configuration in Starlark, and the schema that checks its value; `core` reads it in place of `config.yaml` when the profile home has one. The running server takes a changed file only after it passes the whole startup check, and tells the owner when it refuses one ([config_watch](crates/app/server/src/config_watch))
- [`core`](crates/infra/core/README.md) — the foundation: profile home, configuration, credentials, log lines and run tokens
- [`html`](crates/infra/html/README.md) — the HTML tokenizer, character references and page-open fold primitives
- `improve-sandbox` — the sandbox that runs one improve round's command under a Landlock boundary that limits writes and signals
- `shell-harness` — the harness that runs the repository's shell scripts for real, against stub commands
- `web_paths` — the classification of changed paths for the web page and screenshot checks

`crates/runtime/` — the machinery a session runs on:

- [`agents`](crates/runtime/agents/README.md) — agent process transport, backend launch planning, environment setup, the ACP client and the session usage projection
- `backend_check` — the scan that finds each hardcoded backend choice in the source text
- `services` — the typed runtime services and the hooks every feature and backend crate fills through its `register`
- `session-api` — the session listing routes and the shared listing helpers
- `state-db` — the library that owns the state database, `state.sqlite3` under the profile home: its callers never see SQL
- [`store`](crates/runtime/store/README.md) — the single writer for session metadata and chat event logs
- [`tasks`](crates/runtime/tasks/README.md) — manager turns and task execution: delegation, worker runs, the worktree lifecycle and review
- [`triggers`](crates/runtime/triggers/README.md) — delayed and watched triggers that admit scheduled task inputs
- `user_text_checks` — the shared checks for user-facing page and reply text

## Behavior notes

- Transport compression negotiates brotli, zstd or gzip with the client; [gzip.rs](crates/app/server/src/gzip.rs) states
  which responses it codes and at what level.
- YAML loads as YAML 1.2 (serde_yaml): unquoted `yes`, `no`, `on` and `off` are strings.
- Startup also checks the `voice:` section that the page reads: each `voice.backends` entry must be whole.
- A run token whose base64 holds characters outside the base64url alphabet is refused.
