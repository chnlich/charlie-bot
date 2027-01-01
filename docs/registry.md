# The plug-in registry

`charliebot-services` defines the hooks and runtime services that packages share. At startup, `charliebot-wiring`
collects the registrations in `RuntimeHooks`, then builds the feature context and fills the late cells captured by
the registrations.

A named hook table rejects a repeated key, and a single-entry table rejects a second registration.
[HookTable](../rust/crates/runtime/services/src/hooks/contracts.rs) defines these checks and preserves insertion order.
The wiring also rejects duplicate page package labels.

## Composition root

`rust/crates/app/wiring/src/entry.rs` owns the registration list, one call per package. The call order is the server's
registration order:

```rust
package(hooks_ref, "runtime.agents", charliebot_agents::register)?;
package(hooks_ref, "runtime.session_api", |hooks| charliebot_session_api::register(hooks, &late.handles))?;
package(hooks_ref, "features.cron", |hooks| charliebot_cron::register(hooks, &late.tasks))?;
// ...
```

A package that serves the session routes, the task objects or the trigger manager captures a late cell (`Late<T>`,
in `charliebot_services`). `LateObjects` holds those cells, and `build_objects` fills them once the feature context
exists. `package` runs the registration and then lists the package's page part. A package label appears once; the
wiring's `register_all` fails the server's start on a second listing.

`charliebot_wiring::hooks()` runs the same list for the CLI processes that read the config and never serve a route.
`seed_default_cron_tasks` and `seed_memory_store` are the boot-time seeds the list owns.

## Hook kinds

The examples use `registry` for a mutable `RuntimeHooks`. See
[registration.rs](../rust/crates/runtime/services/src/hooks/registration.rs) for the method signatures.

### Routers

- `router_patterns` accepts a builder that can capture state and a list of axum route patterns.
  The builder receives the shared feature context and returns a router. matchit matches these patterns and
  rejects empty parameter captures. `router(build, matches: PathMatch)` takes a `PathMatch = fn(&str) -> bool` for a
  router whose claims are not route patterns. The server merges the routers in registration order, after its own route
  families. The redirect for a trailing slash asks each router's claim.
- Example: `registry.router_patterns(notes_routes, &["/api/notes/{note_id}"])?;`

### WebSocket routes

- Rust: `websocket(pattern: &'static str, handler: WebSocketHandler)`. A `*` matches one non-empty decoded path segment.
  `WebSocketRequest` carries the decoded path, captured segments, raw query string, and axum upgrade. The server checks
  WebSocket auth before it calls the handler. `extension_websocket` registers a route for a browser extension: the server
  takes only a `chrome-extension` `Origin`, and the handler admits the peer by its first message. A repeated pattern fails registration.
- Example: `registry.websocket("/ws/voice/*", preview)?;`

### Services

- Rust: `service(service: Arc<dyn Service>)`. `Service` has `name`, `phase` (`Phase::Early` or `Phase::Ready`),
  `start(ServiceContext) -> BoxFuture<anyhow::Result<()>>` and `stop() -> BoxFuture<anyhow::Result<()>>`.
  `ServiceContext` carries the `FeatureContext` and the crash-recovery future.
- Example: `registry.service(Arc::new(Indexer::default()))?;`

### File views

- Rust: `file_view(name: &'static str, view: Arc<dyn FileView>)`. `FileView::view` receives the request's
  `FeatureContext`, request parts and path. It answers the request or passes it on.
- Example: `registry.file_view("artifacts", Arc::new(ArtifactView))?;`

### Startup checks

- Rust: `startup_check(name: &'static str, check: StartupCheckFn)`, where
  `StartupCheckFn = fn(&RuntimeHooks, &CharlieBotConfig) -> Result<(), String>`. The check reads the registry, so it can
  resolve the usage sources and backend attributions the packages registered. The server runs each check once, after
  the config loads, and refuses to start on an `Err`.
- Example: `registry.startup_check("backend_ids", check_backend_ids)?;`

### Config checks

- Rust: `config_check(name: &'static str, check: CheckFn)`. The checks run after every config load, including a hot
  reload. If a check fails during reload, the previous config stays in use.

### Diff roots

- Rust: `diff_root(name: &'static str, root: DiffRootFn)`, where `DiffRootFn = fn(&CharlieBotConfig) -> PathBuf`.
- Example: `registry.diff_root("workspace", workspace_root)?;`

### Scheduled handlers

- `scheduled_handler` registers an asynchronous callback by name. The callback receives the feature context and
  a map of arguments and returns a summary or an error.
  A cron task with `handler: <name>` awaits it with the task's `handler_args` (an empty map when it sets none). The `Ok`
  string is the fire's summary; an empty summary posts no row to the bound session. An `Err` posts its message as a
  failed fire. A run started through the run-now route finishes its handler even when the caller disconnects. A run-now
  of a task with `handler: <name>` answers 409 while a handler run of that task is in flight, whether the schedule or a
  run-now started it.
- Example: `registry.scheduled_handler("publish_sweep", publish_sweep)?;`

### Worktree removal

- Rust: `worktree_removal(remove: WorktreeRemovalFn)` (at most one), where
  `WorktreeRemovalFn = for<'a> fn(WorktreeRemoval<'a>) -> BoxFuture<'a, Option<String>>`. The request names the
  repository, the worktree, its branch, the owning run and the caller's log identity; a `Some` message reports the
  removal's failure in the caller's own words. `runtime.tasks` registers it, and the disk sweep reads it with
  `worktree_remover()`, which fails when no package registered one.
- Example: `registry.worktree_removal(remove_worktree_hook)?;`

### Session news

- Rust: `session_news(read: SessionNewsFn)` (at most one). `read` takes the `FeatureContext`, the reading session's id
  and a time, and answers every open Waiting on you item and the web replies after that time. `features.web_reply`
  registers it, and the voice package reads it with `session_news_reader()`, which fails when no package registered one.
- Example: `registry.session_news(crate::session_news::reader())?;`

### Config sections

- Rust: `config_section(section: ConfigSection)`, where `ConfigSection { key, parse, dump }`,
  `parse: fn(&serde_yaml::Value) -> Result<SectionValue, String>` and
  `dump: fn(&SectionValue) -> Result<serde_json::Value, String>`. The parsed value is read with
  `CharlieBotConfig::section::<T>(key)`, which panics on an unregistered key or a type mismatch. An absent section
  parses from an empty mapping, and a parse failure fails the config load.
- A section whose model serde reads whole declares `impl SectionModel for T { const KEY: &'static str = ...; }` and
  builds with `ConfigSection::of::<T>(&[])`, which parses from the model's YAML and dumps the model as JSON. A
  section that inspects its raw YAML first declares its own `parse`.
- Example: `registry.config_section(ConfigSection::of::<FeishuConfig>(&[]))?;`

### Backend option models

- Rust: the `option_model: OptionModel` field of `BackendTypeRegistration`, where
  `OptionModel = fn(&serde_yaml::Mapping) -> Result<(), String>`. It checks one `backends.options[]` entry's
  type-specific keys. A failure fails the config load.
- Example: see `backend_type` below.

### Metadata slots

- Rust: `metadata_slot(slot: MetadataSlot)`, where `MetadataSlot { owner, on: MetadataFile, after, fields }`. One owner
  registers once per file (`MetadataFile::Session` or `MetadataFile::Thread`). `metadata_slots()` hands the list to
  `Store::new`, which validates it at startup. The store uses each slot’s `after` key to position its fields in session metadata.
- Example: `registry.metadata_slot(MetadataSlot { owner: "cron", on: MetadataFile::Session, after: Some("backend"), fields })?;`

### Memory entries

- Rust: `register_memory_entries(reader: Arc<dyn MemoryEntriesReader>)`, where the trait `MemoryEntriesReader`
  (`charliebot_services::memory_hooks`) has `list_entries(&self, cfg)`. `features/memory` is the one owner, and a second
  registration fails.
- `memory_entries()` returns the registered reader. A registry without one fails at that read, so the on-demand context
  never builds without the memory entries.
- Example: `registry.register_memory_entries(Arc::new(charliebot_memory::MemoryEntries))?;`

### Page packages

- The wiring calls `add_page_package` after registration succeeds, so its `static/` mounts at
  `/static/<kind>/<name>/` and its `templates/` join the search path in list order. `page_parts(repo_root, packages, slot)`
  reads the part templates in that order.
- Example: none; the composition root's list is the registration.

### Template globals

- Rust: `template_global(name: &'static str, global: TemplateGlobalFn)`, where
  `TemplateGlobalFn = fn(&FeatureContext) -> Result<minijinja::Value, String>`. The global reads the live config through the
  context. An `Err` fails the page render. `Templating::render_page` evaluates the global at every render.
- `template_global_stable` takes the same arguments for a global that depends only on the config and the credentials. The
  engine reuses its value until either file changes.
- Example: `registry.template_global_stable("voice_default_backend", voice_default_backend)?;`

### Home cards

- Rust: `home_card(card: HomeCard)` with `HomeCard { name, url, description }`, all `&'static str`. Cards list in
  registration order.
- Example: `registry.home_card(HomeCard { name: "Usage", url: "/usage", description: "Token usage" })?;`

### Turn contributions

- Rust: `turn_contribution(name: &'static str, contribution: Arc<dyn TurnContribution>)`. The contribution may add
  instruction segments, a workflow-rules file, an input preamble, a status goal and its seed, event renderers,
  turn-end ownership, notice delivery, and a failed-turn action. Its other methods default to adding nothing.
  `repo` is the server's `RepoRoot`; a contribution reads its prompt docs through it (`served_path`: the running
  release, else the checkout), and `RuntimeHooks::instruction_segments` passes the same `repo` to each contribution in
  registration order. Two contributions that render the same event type fail.
- Example: `registry.turn_contribution("memory", Arc::new(MemoryTurn))?;`
- Turn-end ownership: `applies_to_turn(meta)` says whether the contribution's checks serve a session's turn. Each check
  runs on each applicable contribution that names it. `master_queue::process_item` runs the names in
  `hooks/turn_end.json` before it writes `master_done`; a worker run runs them at the end of each of its turns, before
  its close (`worker/turns.rs`). The turn owner answers each name it lists in process (`turn_end_check_names`,
  `run_turn_end_check`) from the same `TurnInput`. A name it does not list passes, and so does a name that no applicable
  contribution answers. `show_turn_notice` delivers a passing check's notice. `after_failed_turn` preserves the
  contribution's existing behavior for a failure or quota handoff, after `master_done` is persisted.
- Context: the cron sequence controllers take the task objects through a late cell (`Late<TaskRuntime>`), which the
  wiring fills once it builds the task objects over the feature context, before the lifespan starts.

### Sidebar contributions

- Rust: `sidebar_contribution(name: &'static str, contribution: Arc<dyn SidebarContribution>)`. The trait has
  `watched_files`, `row_flags`, `copy_on_fork`, `view` and `roots_view`, each defaulted.
- Example: `registry.sidebar_contribution("trace", Arc::new(TraceSidebar))?;`

### Backend types

- `backend_type` registers the option validator, factory, lifecycle and capabilities of a backend.
  [BackendTraits](../rust/crates/runtime/services/src/hooks/contracts.rs) describes how the backend handles
  resume, image reads and compaction. At most one type holds the translate fallback.
- Example: `registry.backend_type(BackendTypeRegistration { type_name: "codex", traits, option_model, factory, lifecycle: None, translate_fallback: false })?;`
- `LaunchContext.base_env: Arc<Env>` carries the base agent environment into lifecycle launches and compaction.
- `LaunchContext.run_kind: RunKind` carries `manager_turn` for a manager launch and the persisted run kind for a worker launch.
- Additional backend hooks
  - **One-shot.** [one_shot_text](../rust/crates/runtime/agents/src/one_shot.rs) takes a startup stop signal
    and dispatches the request to the native one-shot implementation when available. Otherwise it calls
    `agent_one_shot_text`.
  - **Uploads.** `RunRequest.uploaded_files: Vec<Value>` carries the message's attachment refs. The runner calls
    `AgentBackend::accept_uploads(&uploaded_files)` before the cwd, the transport and the process. `Err(message)` ends
    the run with exactly one error event and no process; the outcome's exit code is `None`. The default accepts every
    upload.
  - **Final stdout.** A supervisor records the process exit status. [final_stdout::materialize](../rust/crates/runtime/agents/src/transport/final_stdout.rs)
    turns captured output into a durable event log and saves the outcome for recovery.

### Account providers

- `account_provider` registers a provider for a backend type.
  [AccountProvider](../rust/crates/runtime/services/src/account_usage.rs) defines how the runtime finds logins,
  reads and refreshes usage, and decides whether a run can move to another login.
- `quota_buckets` returns `QuotaBucketKey` values (`charliebot_core::slot`): `account:<provider>:<account>:<scope>` for a
  login's window, and `option:<option_id>` for an option that no login holds.
- `read_usage` returns the reading that the backend's usage reader already holds. A provider starts no polling of its
  own.
- Example: `registry.account_provider("codex", Arc::new(CodexAccounts::new(sessions_dir)))?;`

### Running turns

- Rust: `LaunchContext.running_turns: Option<RunningTurnsFn>`, where `RunningTurnsFn` returns metadata for every other running manager turn.
- `LaunchContext.session_meta: Arc<Mutex<SessionMetadata>>` is shared by the master queue's running-turn entry and the turn's lifecycle calls.
- Lifecycle account-label setters and the queue's anchor refresh write the shared metadata object.
- No `std::sync::Mutex` guard crosses `.await`; `clippy::await_holding_lock`, denied by `-D warnings` in the acceptance command, enforces this rule.
- Manager launches supply the callback. Worker launches pass `None`.
- The callback reads the queue when it is called, not when the launch context is built.
- Example: `running_turns: Some(Arc::new(|| queue.running_turns_except(session_id)))`.

### Child environment

- Rust: `child_env(name: &'static str, edit: ChildEnvFn)`, where `ChildEnvFn = fn(&mut Env)` and `Env` is a
  `BTreeMap<String, String>`. The edits apply in registration order to every agent child process.
- Example: `registry.child_env("home", set_home_env)?;`

### Reading limits

- Rust: `reading_limits(kind: &'static str, limits: ReadingLimitsFn)`, where `ReadingLimitsFn = fn(RunKind) -> ContextLimits`.
- Example: `registry.reading_limits("claude", claude_limits)?;`

### Usage resolvers

- Rust: `usage_resolver(backend_type: &'static str, constructor: UsageResolverConstructor)`, where
  `UsageResolverConstructor = Arc<dyn Fn(&UsageResolverHost) -> Arc<dyn UsageResolver> + Send + Sync>`.
  `UsageResolverHost` carries the hot-reloaded config and store; the store owns the events cache and chat-events path.
  The registry stores cloneable constructors only. `charliebot-agents::usage::SessionUsage` builds each resolver once per
  backend type and retains it.
- Example:
  ```rust
  let codex_home_dir = codex_home(host);
  registry.usage_resolver(
    "codex",
    Arc::new(move |usage_host| resolver::usage_resolver(codex_home_dir.clone(), usage_host)),
  )?;
  ```

### Usage sources

- Rust: `usage_source(source: UsageSource)` and `attribute_backend_type(backend_type, source)`. A source declares the
  operations it defines in `UsageOps { logs, read, live_cli_sessions, quota_accounts }`, and the usage code calls
  only those. A call to an undeclared operation panics. An attribution may name a source
  that registers later, and it fails at use if the source never registers.
- `UsageSourceImpl::logs(&self, cfg: &CharlieBotConfig) -> anyhow::Result<Vec<(PathBuf, String)>>` receives the loaded
  config. The source reads config through `cfg`.
- `UsageSourceImpl::quota_accounts(&self, cfg: &CharlieBotConfig) -> anyhow::Result<Vec<Arc<dyn QuotaAccount>>>` derives
  accounts from the loaded config. `RuntimeHooks::quota_accounts` returns the first source error.
- `QuotaAccount::fetch<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<Option<Map<String, Value>>>>` returns `Ok(Some(_))`
  for a reading, `Ok(None)` for no reading, and `Err` for a failed fetch.
- The poll loop logs each fetch error once as `ext_usage_poll_error`, with provider, account, and error, then skips that
  account. A `quota_accounts` error skips the whole round.
- Example: `registry.usage_source(source)?;` registers a configured `UsageSource`.

### Sequence controllers

- `sequence_controller` registers a controller by name. [SequenceController](../rust/crates/runtime/services/src/sequence.rs)
  defines how it launches and recovers runs, binds sessions and supplies listing fields.
- Example: `registry.sequence_controller("scheduled", Arc::new(ScheduledSequences))?;`

`SequenceTree` joins the store's run records, task metadata, control lock and successor delivery with the dispatcher,
completion and session-event services. `StoreSequenceTree::new(store, runtime)` requires those runtime providers; the
executor is optional because startup and recovery can run before the execution adapter is installed. Feature packages supply the controllers.

`SequenceCompletion::restore_chain_locked` returns the `(restored, announcements)` pair:
the restored ids, topmost first, and one `(node, event, epoch)` triple per
`task_reopened` fact the call wrote. The caller sends each announcement with its epoch after it releases the control
lock. `restore_chain` takes the lock itself and returns the restored ids.

### Lifespan steps

- `pre_recovery_step`, `recovery_step`, `trigger_step` and `let_go_step` accept a name and a shared asynchronous
  callback (`StepFn`). Only one trigger step can register.
- [Lifespan::startup](../rust/crates/runtime/services/src/lifespan.rs) runs the pre-recovery steps in order,
  starts recovery tasks before the early services and waits for recovery after those services start.
  It schedules the trigger step before starting ready services. The trigger work waits for the port to open.
  Shutdown stops ready services
  in reverse order, stops early services in reverse order, closes shared clients, releases the fence, and logs
  `charliebot_shutdown`. On SIGINT and failed bind, the server then runs let-go steps in
  registration order and exits 0 or 1. SIGTERM skips let-go and is re-raised under its
  default action. The registered let-go step is `task_execution`.
- Example: `registry.recovery_step("sweep_orphans", Arc::new(sweep_orphans))?;`

## Route helpers

[resolve_caller](../rust/crates/runtime/services/src/caller.rs) distinguishes the operator, a session identified
by a caller header, and an agent identified by a verified run token. `CallerIdentity` exposes `is_operator()`, `session_id()` and `claims()`, and implements
`FromRequestParts<Arc<FeatureContext>>` for route extractors. A handler that checks the caller takes this extractor.

`task_errors::task_http_error(error: StoreError) -> Response` is the shared HTTP mapping for task-domain errors. It
maps refusal variants to their HTTP status and detail, conflicts include their message and blockers, and failures use
the ordinary unhandled-exception response. Every task-error answer from a route uses this function.

[extract::read_json](../rust/crates/infra/compat/src/extract.rs) reads the body before the dependencies in this
example. Empty bodies and JSON `null` yield `None`. A nonempty body needs an `application/json` or
`application/*+json` media type, otherwise the extractor returns 422. After the dependencies succeed, `ValidatedJson::<T>::from_json(json)` checks
the parsed value against the route's request struct `T`. A handler keeps that order:

```rust
async fn update(request: Request<Body>) -> Response {
  let (parts, stream) = request.into_parts();
  let json = match extract::read_json(&parts.headers, stream).await {
    Ok(json) => json,
    Err(response) => return *response,
  };
  let session = match require_session(&parts).await {
    Ok(session) => session,
    Err(response) => return response,
  };
  let ValidatedJson(model) = match ValidatedJson::<SessionBody>::from_json(json) {
    Ok(model) => model,
    Err(response) => return *response,
  };
  update_session(session, model).await
}
```

For validation failures, [extract.rs](../rust/crates/infra/compat/src/extract.rs) defines the 422 response and
how the error location identifies the field. A handler can apply model-level checks after `from_json`.

`extract::read_form(request).await` reads a multipart body. Its file parts stream to temporary files before the
route's dependencies run. `Form::required_file`, `Form::required_text`, `Form::file` and `Form::text` then read the
parsed fields. `QueryParam::optional` returns `None` for a missing query parameter. A missing required
parameter or a value that fails to parse returns 422 at `["query", name]`.

## Runtime services and late cells

`FeatureContext` holds the config and credentials (`Arc<HotReload<_>>`), the store, the hooks and `RuntimeServices`.
`RuntimeServices` is the typed set of runtime-layer services: `repo_root`, `templating`, `agent_base` (the base agent
environment, which one-shot calls and launch contexts carry explicitly), `startup_stop` and `ready_at`. Code reads a
service through its field, for example `features.services.repo_root`. The fields are typed, so no lookup can miss one.

A registration that needs a task object or the handles takes a `Late<T>` cell and reads it when it serves a request or
starts. The wiring fills each cell once, after the feature context is built.

## Rendering pages

Two runtime services serve pages. The server builds both before the lifespan starts, so a lifespan step or a service reads
them at start, and a route handler reads them per request.

- `RepoRoot` (`charliebot_core::repo_root`) is the checkout the server serves. `main.rs` reads the repo root variable
  once and validates it. Read it as `features.services.repo_root` and call `.path()` when a file lives in the checkout.
  A template needs no path: `render_page` searches `web/templates` and each page package's `templates/`.
- `Templating` (`charliebot_services::templating`) is the page engine, built once at startup. Read it as
  `features.services.templating`, then call `render_page(features, name, context, request)`. It evaluates the
  registry's template globals, renders the template with `request` added to the context (the method, the raw path and
  the raw query), and returns the response: status 200 with `text/html; charset=utf-8`. `RenderError::kind()` names the
  failure's exception class for the request log.

Suppose a new feature adds the template `web/features/notes/templates/notes.html`:

```rust
use axum::http::request::Parts;
use axum::response::Response;
use charliebot_services::FeatureContext;
use charliebot_services::templating::Templating;
use serde_json::json;

fn notes_page(features: &FeatureContext, request: &Parts) -> anyhow::Result<Response> {
  let templating = &features.services.templating;
  let context = json!({"title": "Notes"});
  Ok(templating.render_page(features, "notes.html", &context, request)?)
}
```

The package registers `features.notes` and its template name must be unique across the search path, since a name
in two directories fails the first render.

## Store hooks

The store calls the hooks (`AccountLabelKeeper`, `AnchorFieldReconciler`, `SequenceListingFields`,
`SequenceArchiveHook`, `SequenceBindingMover` and `RuntimeEventHooks`) and does not name any package.
`RuntimeHooks::store_hooks()` implements them over the registered lifecycles and sequence controllers, and the server
passes the result to `Store::new` at startup.

## Excluded from the seam

- CLI commands and setup steps. The `charliebot` CLI owns its subcommands outside the registry, so the server
  registers neither.
