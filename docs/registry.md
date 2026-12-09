# The plug-in registry

`charliebot-registry` is the plug-in seam. Each package makes its contributions through one
`register(&mut Registry)` function, and the server builds one `Registry` at startup. The registry is read-only after
that, except for one binding: the server binds its feature context right after building it (`bind_feature_context`),
and the store's hooks read that binding through a `Weak`.

Rules that hold for every hook kind:

- A registration names its hook. A name that another registration of the same kind holds fails. The error names the
  package that made the earlier registration, and the server does not start.
- A registration outside a package's `register` fails.
- The registries keep registration order. Routes merge, page parts list, metadata keys serialize, template paths
  search, and lifespan steps and services run in that order.
- A package appears once in the list. A second listing fails.

## Composition root

`rust/crates/app/packages/src/entry.rs` owns the package list, one entry per package. The list order is the server's
registration order:

```rust
const PACKAGES: &[(&str, RegisterFn)] = &[
  ("features.artifacts", charliebot_artifacts::register),
  ("features.backup", charliebot_backup::register),
  // ...
];
```

The list is private to its module; `registry()` and `seed_default_cron_tasks()` are the crate's `pub` items.

Before `PACKAGES`, `RUNTIME` registers hooks owned by the runtime itself. Its first entry is
`("runtime.agents", charliebot_agents::register_runtime)`. It installs `agent_environment` and then
`session_cgroups` as pre-recovery steps: the environment snapshot is available before recovery, and cgroup startup
logging and stale sweeping happen before recovery and early services.
`("runtime.usage", charliebot_usage::register)` follows them and inserts the one `SessionUsage` into startup state
before the session API routes serve requests. The runtime owns these steps, so they do not appear in
`PACKAGES`.

Each entry names its package's `register` function. `packages::registry()` calls `register_package` for each entry;
the first failure stops the server with exit code 1.

## Hook kinds

Each entry gives the Rust registration method and one example registration. The `&mut self`
receiver is `Registry`, and every method returns `Result<(), RegistryError>` unless noted.

### Routers

- Rust: `router_patterns(build: RouterBuilder, patterns: &[&str])`, where `RouterBuilder = fn(&Arc<FeatureContext>) -> axum::Router`
  and the patterns are the route patterns the router mounts, in axum's syntax. matchit matches these patterns and
  rejects empty parameter captures. `router(build, matches: PathMatch)` takes a `PathMatch = fn(&str) -> bool` for a
  router whose claims are not route patterns. The server merges the routers in registration order, after its own route
  families. The redirect for a trailing slash asks each router's claim.
- Example: `registry.router_patterns(notes_routes, &["/api/notes/{note_id}"])?;`

### WebSocket routes

- Rust: `websocket(pattern: &'static str, handler: WebSocketHandler)`. A `*` matches one non-empty decoded path segment.
  `WebSocketRequest` carries the decoded path, captured segments, raw query string, and axum upgrade. The server checks
  WebSocket auth before it calls the handler. A repeated pattern fails and names both packages.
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
  `StartupCheckFn = fn(&Registry, &CharlieBotConfig) -> Result<(), String>`. The check reads the registry, so it can
  resolve the usage sources and backend attributions the packages registered. The server runs each check once, after
  the config loads, and refuses to start on an `Err`.
- Example: `registry.startup_check("backend_ids", check_backend_ids)?;`

### Config checks

- Rust: `config_check(name: &'static str, check: CheckFn)`. The checks run after every config load, including a hot
  reload, which then keeps the previous config.

### Diff roots

- Rust: `diff_root(name: &'static str, root: DiffRootFn)`, where `DiffRootFn = fn(&CharlieBotConfig) -> PathBuf`.
- Example: `registry.diff_root("workspace", workspace_root)?;`

### Scheduled handlers

- Rust: `scheduled_handler(name: &'static str, handler: ScheduledHandlerFn)`, where
  `ScheduledHandlerFn = fn(Arc<FeatureContext>) -> BoxFuture<'static, anyhow::Result<String>>`. A cron task with
  `handler: <name>` awaits it, and the `Ok` string is the fire's summary.
- Example: `registry.scheduled_handler("publish_sweep", publish_sweep)?;`

### Worktree removal

- Rust: `worktree_removal(remove: WorktreeRemovalFn)` (at most one), where
  `WorktreeRemovalFn = for<'a> fn(WorktreeRemoval<'a>) -> BoxFuture<'a, Option<String>>`. The request names the
  repository, the worktree, its branch, the owning run and the caller's log identity; a `Some` message reports the
  removal's failure in the caller's own words. `runtime.tasks` registers it, and the disk sweep reads it with
  `worktree_remover()`, which fails when no package registered one.
- Example: `registry.worktree_removal(remove_worktree_hook)?;`

### Config sections

- Rust: `config_section(section: ConfigSection)`, where `ConfigSection { key, legacy_keys, parse, dump }`,
  `parse: fn(&serde_yaml::Value) -> Result<SectionValue, String>` and
  `dump: fn(&SectionValue) -> Result<serde_json::Value, String>`. The parsed value is read with
  `CharlieBotConfig::section::<T>(key)`, which panics on an unregistered key or a type mismatch. An absent section
  parses from an empty mapping, and a parse failure fails the config load.
- A section whose model serde reads whole declares `impl SectionModel for T { const KEY: &'static str = ...; }` and
  builds with `ConfigSection::of::<T>(legacy_keys)`, which parses from the model's YAML and dumps the model as JSON. A
  section that inspects its raw YAML first declares its own `parse`.
- Example: `registry.config_section(ConfigSection::of::<FeishuConfig>(&[]))?;`

### Legacy config keys

- Rust: `legacy_keys(&[(&'static str, &'static str)])`. A key that moved reports its new location and fails the load.
  A `credentials: ` prefix names a path in `credentials.yaml`.
- Example: `registry.legacy_keys(&[("credentials: gemini_api_key", "gemini.api_key")])?;`

### Backend option models

- Rust: the `option_model: OptionModel` field of `BackendTypeRegistration`, where
  `OptionModel = fn(&serde_yaml::Mapping) -> Result<(), String>`. It checks one `backends.options[]` entry's
  type-specific keys. A failure fails the config load.
- Example: see `backend_type` below.

### Metadata slots

- Rust: `metadata_slot(slot: MetadataSlot)`, where `MetadataSlot { owner, on: MetadataFile, after, fields }`. One owner
  registers once per file (`MetadataFile::Session` or `MetadataFile::Thread`). `metadata_slots()` hands the list to
  `Store::new`, which validates it at startup. The store serializes the session slots' keys in registration order; no
  Rust code writes a thread metadata file.
- Example: `registry.metadata_slot(MetadataSlot { owner: "cron", on: MetadataFile::Session, after: Some("backend"), fields })?;`

### Page packages

- Rust: no method. `register_package` records the package after its `register` succeeds, so its `static/` mounts at
  `/static/<kind>/<name>/` and its `templates/` join the search path in list order. `page_parts(repo_root, packages, slot)`
  reads the part templates in that order.
- Example: none; the composition root's list is the registration.

### Template globals

- Rust: `template_global(name: &'static str, global: TemplateGlobalFn)`, where
  `TemplateGlobalFn = fn(&FeatureContext) -> Result<minijinja::Value, String>`. The global reads the live config through the
  context. An `Err` fails the page render. `Templating::render_page` calls every global once per render.
- Example: `registry.template_global("voice_default_backend", voice_default_backend)?;`

### Home cards

- Rust: `home_card(card: HomeCard)` with `HomeCard { name, url, description }`, all `&'static str`. Cards list in
  registration order.
- Example: `registry.home_card(HomeCard { name: "Usage", url: "/usage", description: "Token usage" })?;`

### Turn contributions

- Rust: `turn_contribution(name: &'static str, contribution: Arc<dyn TurnContribution>)`. The contribution may add
  instruction segments, a workflow-rules file, an input preamble, a status goal, event renderers, turn-end ownership,
  notice delivery, and a failed-turn action. Its other methods default to adding nothing. `repo` is the checkout the
  server serves (`RepoRoot`); a contribution reads its prompt docs through it, and `Registry::instruction_segments`
  passes the same `repo` to each contribution in registration order. Two contributions that render the same event type
  fail.
- Example: `registry.turn_contribution("memory", Arc::new(MemoryTurn))?;`
- Turn-end ownership: `turn_kind(meta)` names the session kind whose checks the contribution serves. The registry
  selects the first contribution that claims the session. `master_queue::process_item` runs the names in
  `hooks/turn_end.json` before it writes `master_done`. The turn owner answers each name it lists in process
  (`turn_end_check_names`, `run_turn_end_check`) from the same `TurnInput`; a name it does not list passes, and a name
  that no contribution answers fails the checkpoint. `show_turn_notice` delivers a passing check's notice.
  `after_failed_turn` preserves the contribution's existing behavior for a failure or quota handoff, after `master_done`
  is persisted.
- Context: the server calls `Registry::bind_feature_context` once after it builds the context and before the lifespan
  starts. Cron sequence controllers read the bound context through the registry's `Weak` link; the link avoids a strong
  cycle with the store.

### Sidebar contributions

- Rust: `sidebar_contribution(name: &'static str, contribution: Arc<dyn SidebarContribution>)`. The trait has
  `watched_files`, `row_flags`, `copy_on_fork` and `view_member`, each defaulted.
- Example: `registry.sidebar_contribution("trace", Arc::new(TraceSidebar))?;`

### Backend types

- Rust: `backend_type(registration: BackendTypeRegistration)`. The registration holds `type_name`, `traits: BackendTraits`
  (`resume`, `restart_reattach`, `preassigned_session_id`, `family_prefix`, `manual_compact`, `compact_hint`,
  `resume_reloads_instructions`), `option_model`, `factory: Arc<dyn BackendFactory>`,
  `lifecycle: Option<Arc<dyn BackendLifecycle>>`, and `translate_fallback`. At most one type holds the translate
  fallback. A type without a lifecycle runs one process per run.
- Example: `registry.backend_type(BackendTypeRegistration { type_name: "codex", traits, option_model, factory, lifecycle: None, translate_fallback: false })?;`
- `LaunchContext.base_env: Arc<Env>` carries the base agent environment into lifecycle launches and compaction.
- `LaunchContext.run_kind: RunKind` carries `manager_turn` for a manager launch and the persisted run kind for a worker launch.
- Three seams that a backend type uses beyond `AgentBackend`'s command, environment and translator:
  - **One-shot.** `AgentBackend::one_shot_text(base_env, prompt, system, timeout)` returns
    `Option<BoxFuture<..>>`: `Some` is the CLI-native, tool-less one-shot, and `None` means the type has none (the
    default). Callers never call the trait method; `charliebot_agents::one_shot_text(built, base_env, prompt, system,
    timeout)` runs the native one-shot when present and `agent_one_shot_text` otherwise.
  - **Uploads.** `RunRequest.uploaded_files: Vec<Value>` carries the message's attachment refs. The runner calls
    `AgentBackend::accept_uploads(&uploaded_files)` before the cwd, the transport and the process. `Err(message)` ends
    the run with exactly one error event and no process; the outcome's exit code is `None`. The default accepts every
    upload.
  - **Final stdout.** `TransportKind::FinalStdout` runs the process with a piped stdout, which the runner tees into
    `stdout.log` (truncated at open), and with stderr streamed to `stderr.log`. After the exit the runner calls
    `AgentBackend::finish_final_stdout(stdout, stderr, exit_code)`, which returns a `FinalStdoutOutcome { events,
    exit_code, guard_error }`. The runner emits the events, records `exit_code` (`AgentRunner::exit_code()`), and then
    fails the run with `guard_error` when it is set.

### Account providers

- Rust: `account_provider(backend_type: &'static str, provider: Arc<dyn AccountProvider>)`. A backend type that runs
  under personal-subscription logins registers one provider. The trait `AccountProvider`
  (`charliebot_registry::account_usage`) has `provider_id`, `accounts_for_option`, `quota_buckets`, `read_usage`,
  `account_env`, and three defaults: `can_hot_relay` and `reserves_five_hour_headroom`, both `false`, and
  `recorded_label`, which returns `None`. A provider whose session metadata records a login label overrides it to
  name that label.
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
- A manager turn receives `Some`; a task receives `None`. A task path that reads this field fails with an error naming `running_turns`.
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
  The registry stores cloneable constructors only. `charliebot-usage::SessionUsage` builds each resolver once per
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
  operations it defines in `UsageOps { logs, read, live_cli_sessions, quota_accounts, sweep }`, and the usage code calls
  only those. A call to an undeclared operation panics. An attribution may name a source
  that registers later, and it fails at use if the source never registers.
- `UsageSourceImpl::logs(&self, cfg: &CharlieBotConfig) -> anyhow::Result<Vec<(PathBuf, String)>>` receives the loaded
  config. The source reads config through `cfg`.
- `UsageSourceImpl::quota_accounts(&self, cfg: &CharlieBotConfig) -> anyhow::Result<Vec<Arc<dyn QuotaAccount>>>` derives
  accounts from the loaded config. `Registry::quota_accounts` returns the first source error.
- `QuotaAccount::fetch<'a>(&'a self) -> BoxFuture<'a, anyhow::Result<Option<Map<String, Value>>>>` returns `Ok(Some(_))`
  for a reading, `Ok(None)` for no reading, and `Err` for a failed fetch.
- The poll loop logs each fetch error once as `ext_usage_poll_error`, with provider, account, and error, then skips that
  account. A `quota_accounts` error skips the whole round.
- Example: `registry.usage_source(UsageSource { name: "Codex", id_prefixes: &["codex"], run_logs_only: false, implementation: Some(Arc::new(CodexLogs)) })?;`

### Sequence controllers

- Rust: `sequence_controller(name: &'static str, controller: Arc<dyn SequenceController>)`. The trait has
  `sequence_kind`, `redrive`, `launch_context`, `after_run`, `recover_run`, `reconcile_interrupted`, `binding`,
  `owns_session`, `listing_fields` and the defaulted `move_bindings`. Two controllers that bind one session fail at use.
- Example: `registry.sequence_controller("scheduled", Arc::new(ScheduledSequences))?;`

`SequenceTree` joins the store's run records, task metadata, control lock and successor delivery with the dispatcher,
completion and session-event services. `StoreSequenceTree::new(store, runtime)` requires those runtime providers; the
executor is optional because startup and recovery can run before the execution adapter is installed. No controller is
registered by the registry crate. Its controllers receive the combined tree and implement the five run lifecycle
methods above.

`SequenceCompletion::restore_chain_locked` returns the `(restored, announcements)` pair:
the restored ids, topmost first, and one `(node, event, epoch)` triple per
`task_reopened` fact the call wrote. The caller sends each announcement with its epoch after it releases the control
lock. `restore_chain` takes the lock itself and returns the restored ids.

### Lifespan steps

- Rust: `pre_recovery_step(name, StepFn)`, `recovery_step(name, StepFn)` (at most one), `trigger_step(name, StepFn)` (at most
  one) and `let_go_step(name, StepFn)`, where `StepFn = fn(Arc<FeatureContext>) -> BoxFuture<'static, anyhow::Result<()>>`.
- Order: the pre-recovery steps in registration order; the recovery step, started as a task before the early services
  start and awaited after them; the early services; the trigger step; the ready services. Shutdown stops ready services
  in reverse order, stops early services in reverse order, closes shared clients, releases the fence, and logs
  `charliebot_shutdown`. On SIGINT and failed bind, the server then runs let-go steps in
  registration order and exits 0 or 1. SIGTERM skips let-go and is re-raised under its
  default action. The registered let-go step is `task_execution`.
- Example: `registry.recovery_step("sweep_orphans", sweep_orphans)?;`

## Route helpers

`caller::resolve_caller(headers: &HeaderMap, features: &FeatureContext) -> Result<CallerIdentity, Response>` resolves
the operator or active agent identity from request headers, the live `FeatureContext.credentials` and the store's run
identity. `CallerIdentity` exposes `is_operator()`, `session_id()` and `claims()`, and implements
`FromRequestParts<Arc<FeatureContext>>` for route extractors. A handler that checks the caller takes this extractor.

`task_errors::task_http_error(error: StoreError) -> Response` is the shared HTTP mapping for task-domain errors. It
maps refusal variants to their HTTP status and detail, conflicts include their message and blockers, and failures use
the ordinary unhandled-exception response. Every task-error answer from a route uses this function.

`request_body::read(&headers, body).await` reads a route's body before its dependencies. It decodes only
`application/json` and `application/*+json` bodies through `json_loads`; other
content types stay raw bytes. After the dependencies succeed, `RequestBody::validate(&model)` checks the body model
and returns its declared fields. A handler keeps that order:

```rust
async fn update(request: Request<Body>) -> Response {
  let (parts, stream) = request.into_parts();
  let body = match request_body::read(&parts.headers, stream).await {
    Ok(body) => body,
    Err(response) => return *response,
  };
  let session = match require_session(&parts).await {
    Ok(session) => session,
    Err(response) => return response,
  };
  let model = match body.validate(&SESSION_BODY) {
    Ok(model) => model,
    Err(response) => return *response,
  };
  update_session(session, model).await
}
```

`form_body::read(&headers, body).await` streams multipart file parts to temporary files before route dependencies run.
After the dependencies succeed, `FormBody::validate(&model)` checks required and typed `File` and `Form` fields in
declaration order. A handler then reads the parsed values:

```rust
async fn upload(request: Request<Body>) -> Response {
  let (parts, stream) = request.into_parts();
  let form = match form_body::read(&parts.headers, stream).await {
    Ok(form) => form,
    Err(response) => return *response,
  };
  let session = match require_session(&parts).await {
    Ok(session) => session,
    Err(response) => return response,
  };
  if let Err(response) = form.validate(&UPLOAD_FORM) {
    return *response;
  }
  let file = form.file("file").expect("the required file field validated");
  save_upload(session, file).await
}
```

A model forbids extra keys with `BodyModel::required(FIELDS).forbid_extra()`. Each `Field`
declares its bounds as builders: `ge`, `gt` and `le` on an `Integer`, `NullableInteger` or `NullableFloat` field,
with a `Bound::Int` or `Bound::Float` bound, and `min_length` and `max_length` on a `String` or `StringList` field. `validate` reports the
pinned validation errors for the body, in a fixed order: the declared fields in declaration order, then
the forbidden keys in input order. A route takes these errors from `validate` and does not re-derive them. The module
doc of `charliebot_compat::request_body` gives the order in full.

## The typed startup state

`FeatureContext` holds the config and credentials (`Arc<HotReload<_>>`), the store, the registry and the
`StartupState`. The state holds one value per Rust type: a lifespan step or service inserts its value with `insert`, a
second value of one type fails, and a route handler reads it with `get` or `require`. A pre-recovery step that
fills a value makes it visible to a ready service, which reads it at start.
`AgentBaseEnvironment` is the startup state's one owner of the base agent environment. Code with a `FeatureContext`
reads it through `features.startup.require::<AgentBaseEnvironment>()?`; one-shot calls and launch contexts carry the
environment explicitly.

## Rendering pages

Two values in the startup state serve pages. `run()` inserts both before the lifespan starts, so a lifespan step or
a service reads them at start, and a route handler reads them per request.

- `RepoRoot` (`charliebot_core::repo_root`) is the checkout the server serves. `main.rs` reads the repo root variable
  once and validates it. Read it with `startup.require::<RepoRoot>()?` and `.path()` when a file lives in the checkout.
  A template needs no path: `render_page` searches `web/templates` and each page package's `templates/`.
- `Templating` (`charliebot_registry::templating`) is the page engine, built once at startup. Read it with
  `startup.require::<Templating>()?`, then call `render_page(features, name, context, request)`. It evaluates the
  registry's template globals, renders the template with `request` added to the context (the method, the raw path and
  the raw query), and returns the response: status 200 with `text/html; charset=utf-8`. `RenderError::kind()` names the
  failure's exception class for the request log.

A feature page whose template is `web/features/notes/templates/notes.html`:

```rust
use axum::http::request::Parts;
use axum::response::Response;
use charliebot_registry::FeatureContext;
use charliebot_registry::templating::Templating;
use serde_json::json;

fn notes_page(features: &FeatureContext, request: &Parts) -> anyhow::Result<Response> {
  let templating = features.startup.require::<Templating>()?;
  let context = json!({"title": "Notes"});
  Ok(templating.render_page(features, "notes.html", &context, request)?)
}
```

The package registers `features.notes` and its template name must be unique across the search path, since a name
in two directories fails the first render.

## Store hooks

The store calls six traits (`AccountLabelKeeper`, `AnchorFieldReconciler`, `SequenceListingFields`,
`SequenceArchiveHook`, `SequenceBindingMover` and `RuntimeEventHooks`) and does not name any package. `store_hooks::store_hooks(registry)`
implements them over the registered lifecycles and sequence controllers, and the server passes the result to
`Store::new` at startup.

## Excluded from the seam

- CLI commands and setup steps. The `charliebot` CLI owns its subcommands outside the registry, so the server
  registers neither.
