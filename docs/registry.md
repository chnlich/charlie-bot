# The plug-in registry

The registry lets a package add routes, pages and behavior to the server without the shared code naming the package.
`charliebot-services` defines the hooks (`RuntimeHooks`) and the runtime services. `charliebot-wiring` calls each
package's `register` on one `RuntimeHooks`, freezes it, and shares it read-only. See the hook signatures and doc comments
in [runtime_hooks.rs](../rust/crates/runtime/services/src/hooks/runtime_hooks.rs) and
[registration.rs](../rust/crates/runtime/services/src/hooks/registration.rs). This page gives the
contracts that hold across hooks or that a signature does not show.

A named hook table rejects a repeated name, and a single-entry table rejects a second registration
([HookTable](../rust/crates/runtime/services/src/hooks/contracts.rs)).

## Composition root

[entry.rs](../rust/crates/app/wiring/src/entry.rs) owns the registration list, one call per package, and its order is the
server's registration order. Routers, page parts, template paths and lifespan steps follow that order.
`charliebot_wiring::hooks()` runs the same list for CLI processes that read the config and serve no route.

The hooks freeze before the objects they serve exist, because those objects hold the feature context. A registration that
needs one captures a `Late<T>` cell ([late.rs](../rust/crates/runtime/services/src/late.rs)) and reads it when it serves
a request or starts. `build_objects` ([objects.rs](../rust/crates/app/wiring/src/objects.rs)) fills the task, trigger
and session handles. Reading an empty cell or setting one twice panics.

## Adding a package or a hook

To add a package, add its dependency to [wiring](../rust/crates/app/wiring/Cargo.toml), write its
`register` function and add one `package(...)` call to the list. The package label
(`features.notes`) must be unique. It also names the package's page directory: its `static/` mounts at
`/static/<kind>/<name>/` and its `templates/` join the template search path.

To add a hook kind, add its table to `RuntimeHooks` with one registration method and one reader. A consumer reads it
through `FeatureContext`. A required provider can be missing even after registration succeeds. Propagate
lookup errors, for example when building on-demand context without a
[memory reader](../rust/crates/runtime/services/src/memory_slots.rs).

## Hooks with contracts

### Routers

`router_patterns` takes a builder and the axum route patterns it mounts. `router` takes a match function for a router
whose claims are not patterns. The server merges the routers after its own route families.
Keep claims in sync with the routes so the trailing-slash redirect recognizes them
([routes/mod.rs](../rust/crates/app/server/src/routes/mod.rs)).

### Stored-input hooks

Each hook in `stored_input_hooks` gets the event of each new input that the task dispatcher stores (`admit_input` in
[dispatch.rs](../rust/crates/runtime/tasks/src/dispatch.rs)), whatever its type or sender, so filter in the hook.
A replayed request does not run it again. Each call runs in its own task, and the send does not wait for it.
Do not rely on a call finishing before the send is answered or the agent starts, or on calls finishing in input
order. Nothing reruns a call that a restart cut off. The hook returns no error, so log failures inside it.

### WebSocket routes

`websocket` registers an authenticated route, and `*` matches one non-empty path segment. `extension_websocket` registers
a route for a browser extension, without requiring an access key. The server admits only a `chrome-extension` `Origin`,
and the handler must admit the peer by its first message.
[websockets.rs](../rust/crates/app/server/src/routes/websockets.rs) owns the checks that run before a handler.

### Checks

- A `startup_check` runs at server start and under `--check-config`, after the config loads. An `Err` refuses the start.
  `credential_check` is for a check that only tests credentials.
- A `config_check` runs on full loads through `RuntimeHooks`, hot reloads included.
  A failed reload keeps the previous config.
  [config_section.rs](../rust/crates/infra/core/src/config_section.rs) reads a single section without these checks.
  See [check.rs](../rust/crates/app/server/src/config_watch/check.rs) for when credentials can block startup.

### Config sections and option models

A `ConfigSection` owns one top-level key. An absent section parses from an empty mapping, a parse failure fails the load,
and `CharlieBotConfig::section::<T>` panics on an unregistered key or a wrong type. A backend type's `option_model`
checks the type-specific keys of each `backends.options` entry.
For a serde model, implement `SectionModel` and use `ConfigSection::of::<T>(&[])`. Supply a custom parser for checks on
the raw input ([config.rs](../rust/crates/infra/core/src/config.rs)).

### Metadata slots

An owner can register at most one slot per metadata file kind. Use a declared field for `after`. The
[store](store-api.md) validates the list when it is built.
Use `metadata_slot_with_validator` for session slots.
[Session creation](../rust/crates/runtime/session-api/src/write_routes.rs) requires a validator even when
the request supplies no fields for that slot. Direct store updates bypass these request checks.

### Scheduled handlers

A cron task with `handler: <name>` passes `handler_args` (an empty map by default) to the named handler.
[scheduler.rs](../rust/crates/features/cron/src/scheduler.rs) posts its summary to the bound session and records
an error as a failed fire. An empty success posts nothing unless there is a delay to report.

Disconnecting from run-now does not cancel the handler. Another run-now for the same task gets HTTP 409
while a scheduled or manual handler run is in progress
([handler_run.rs](../rust/crates/features/cron/src/scheduler/handler_run.rs),
[api.rs](../rust/crates/features/cron/src/api.rs)).

### Backend types and account providers

`backend_type` registers a backend's option model, factory, lifecycle and capabilities
([BackendTraits](../rust/crates/runtime/services/src/hooks/contracts.rs)). At most one type serves the translate
fallback. `account_provider` adds login discovery, usage reading and login switching policy for a type
([AccountProvider](../rust/crates/runtime/services/src/account_usage.rs)).

A launch context carries the shared `session_meta` and, for a manager turn, a `running_turns` callback that reads the
other running manager turns when called. Workers pass no callback. Release the metadata mutex before awaiting.
Use the launch environment and run kind supplied by the caller. Child environment edits apply in registration order.

Reject unsupported attachments in `accept_uploads` so [runner.rs](../rust/crates/runtime/agents/src/runner.rs)
can report the error without starting a process. For one-shot fallback see
[one_shot.rs](../rust/crates/runtime/agents/src/one_shot.rs), and for recovering captured output see
[final_stdout.rs](../rust/crates/runtime/agents/src/transport/final_stdout.rs).

### Usage sources and resolvers

A usage source declares the operations it defines in `UsageOps`, and the default methods panic.
Call only declared operations.
`attribute_backend_type` may name a source that registers later. A missing source fails at lookup.
[usage.rs](../rust/crates/runtime/services/src/usage.rs)
holds the traits. Read existing usage in the provider instead of starting a second poller.
Use the loaded config to discover accounts. A discovery error stops the poll round, while a fetch error
affects one account ([ext_usage.rs](../rust/crates/features/usage/src/ext_usage.rs)).
[SessionUsage](../rust/crates/runtime/agents/src/usage.rs) owns the usage fold and retains resolvers.

### Turn contributions

A `TurnContribution` adds to a turn: instructions, input preamble, status goal, event renderers and turn-end
checks. Read instructions through the supplied repo root so they match the served release. Two contributions
may not render the same event type. Implement the checks you name and notice delivery for checks that issue
notices. The default handlers for both return errors.

The turn-end check list is `hooks/turn_end.json` in the served checkout. Each applicable contribution that names a check
answers it. [master_queue.rs](../rust/crates/runtime/tasks/src/master_queue.rs) checks before `master_done`
unless the finish marks a failure or quota handoff. [Worker turns](../rust/crates/runtime/tasks/src/worker/turns.rs) also
use the checkpoint. A name that no applicable contribution answers passes.
[turn_hooks.rs](../rust/crates/runtime/tasks/src/turn_hooks.rs) owns the outcomes.

### Sequence controllers

A [SequenceController](../rust/crates/runtime/services/src/sequence.rs) launches and recovers a sequence of runs. A
caller of `SequenceCompletion::restore_chain_locked` sends the returned announcements with their epochs
after releasing the control lock. Supply the dispatcher, completion and session-event services for the tree.
Allow for recovery before an executor is available.

### Lifespan steps

Pre-recovery, recovery, trigger and let-go steps run at the points that
[lifespan.rs](../rust/crates/runtime/services/src/lifespan.rs) describes. Only one trigger step can register.
Early services can overlap recovery. Wait for recovery before using repaired state. Trigger work waits for
the port to open. Services stop in reverse order within each phase.
Do not rely on let-go for cleanup on SIGTERM. The server skips it on that signal.

## Route helpers

- To distinguish an operator, a caller session and a verified run, take the `CallerIdentity` extractor
  ([caller.rs](../rust/crates/runtime/services/src/caller.rs)). Run identity requires a store check as well as a
  verified token.
- The shared mappings from store errors to HTTP answers are in
  [task_errors.rs](../rust/crates/runtime/services/src/task_errors.rs).
- For dependencies that must run between parsing and validation, use `extract::read_json` first and then
  `ValidatedJson` ([extract.rs](../rust/crates/infra/compat/src/extract.rs)). `extract::read_form` stages multipart files
  before dependencies. Check required fields afterwards.

## Runtime services and rendering pages

`FeatureContext` holds the config, the credentials, the store, the hooks and `RuntimeServices`, whose typed fields a
handler reads directly. The server builds the services before the lifespan starts.

A page renders through `features.services.templating.render_page`
([templating.rs](../rust/crates/runtime/services/src/templating.rs)), which adds the registered template globals and the
request. Use `template_global_stable` for a global that depends only on the config and credentials. A template name must
be unique across `web/templates` and every package's `templates/`.

## Store hooks

The store declares `StoreHooks`. [runtime_impls.rs](../rust/crates/runtime/services/src/hooks/runtime_impls.rs)
connects them to the registered lifecycles, sequence controllers and turn contributions.

## Excluded from the seam

CLI commands and setup steps are not registrations. The `charliebot` CLI owns its subcommands.
