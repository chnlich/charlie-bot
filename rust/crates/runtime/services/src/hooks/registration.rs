//! Prompt scopes and delivery kinds, the web-socket match type, the router registration, and the `RuntimeHooks`
//! registration methods that the wiring calls.

use super::contracts::{
  AgentBackend, BackendReadingLimitsFn, BackendReadingLimitsRegistration, CheckFn, ChildEnvFn,
  ContextLimits, DiffRootFn, ForkAssertionsFn, HomeCard, HookError, LaunchArgs, PathClaim,
  PathMatch, Phase, PlanAnswer, PlanRegistryFn, ReadingLimitsFn, ResumeStyle, RuleSegment,
  RunFilesRetentionFn, ServeTransport, SessionPathRemovalFn, StatusHoldsFn, TemplateGlobalScope,
  UsageResolverConstructor, WorktreeRemovalFn,
};
use super::runtime_hooks::{
  BackendLifecycle, BackendTypeRegistration, BoundNextFireFn, BoundRoundReaders, ConfigNoticeFn,
  FeatureContext, FileView, HostLoginsFn, HostProbeFn, LostTriggerFn, OpenWaitingItemsFn,
  OwnerDmFn, RouterRegistration, RuntimeHooks, ScheduledHandlerFn, Service, StartupCheckFn, StepFn,
  TemplateGlobalFn, TemplateGlobalRegistration, TurnContribution, UserDmFn, WebSocketAdmission,
  WebSocketHandler,
};
use crate::child_env::Env;
use crate::draft::DraftPlatformFactory;
use crate::output_keys::OutputKeysFn;
use crate::page_gate::PageGateFn;
use crate::route_claims::RouteClaims;
use crate::sequence::{SequenceBinding, SequenceController};
use crate::sidebar::SidebarContribution;
use crate::usage::{QuotaAccount, UsageSource};
use anyhow::bail;
use axum::Router;
use charliebot_core::RepoRoot;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_store::metadata::{SessionMetadata, UtcDateTime};
use charliebot_store::run_records::RunKind;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value};
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

impl RuntimeHooks {
  /// The registration of a child-process environment edit (`backend_lifecycle_registration.register_child_env`). The
  /// edits apply
  /// in registration order to every agent child process.
  pub fn child_env(&mut self, name: &'static str, edit: ChildEnvFn) -> Result<(), HookError> {
    self.child_envs.insert(name, edit)
  }

  /// The registration of the context limits of a reading kind (`register_reading_limits`).
  pub fn reading_limits(
    &mut self,
    kind: &'static str,
    limits: ReadingLimitsFn,
  ) -> Result<(), HookError> {
    self.reading_limits.insert(kind, limits)
  }

  /// The registration of context limits selected by backend type and reading kind.
  pub fn backend_reading_limits(
    &mut self,
    backend_type: &'static str,
    kind: &'static str,
    limits: BackendReadingLimitsFn,
  ) -> Result<(), HookError> {
    if let Some(existing) = self.backend_reading_limits.iter().find(|registration| {
      registration.backend_type == backend_type && registration.reading_kind == kind
    }) {
      let _ = existing;
      return Err(HookError(format!(
        "backend reading limits for ({backend_type:?}, {kind:?}) are already registered"
      )));
    }
    self.backend_reading_limits.push(BackendReadingLimitsRegistration {
      backend_type,
      reading_kind: kind,
      limits,
    });
    Ok(())
  }

  /// The registration of the usage resolver of a backend type (`register_usage_resolver`).
  pub fn usage_resolver(
    &mut self,
    backend_type: &'static str,
    constructor: UsageResolverConstructor,
  ) -> Result<(), HookError> {
    self.usage_resolvers.insert(backend_type, constructor)
  }

  /// The registration of `backend_type`, or `None` when no package registered it.
  pub fn backend_type_of(&self, backend_type: &str) -> Option<&BackendTypeRegistration> {
    self.backend_types.get(backend_type)
  }

  /// The launch parts that resuming `session_id` takes on `backend_type`: the flags that go before the launch's own
  /// flags, and the native id the launch carries. A type whose style has no resume path, or an unregistered type,
  /// fails and names the type.
  pub fn resume_parts(
    &self,
    backend_type: &str,
    session_id: &str,
  ) -> anyhow::Result<(Vec<String>, Option<String>)> {
    let Some(registration) = self.backend_types.get(backend_type) else {
      bail!("Unknown backend type: {backend_type}");
    };
    match registration.traits.resume {
      ResumeStyle::CliFlag => Ok((vec!["--resume".to_string(), session_id.to_string()], None)),
      ResumeStyle::NativeId => Ok((Vec::new(), Some(session_id.to_string()))),
      ResumeStyle::Unsupported => {
        bail!(
          "backend type {backend_type} has no resume path, so it cannot continue session {session_id}"
        )
      }
    }
  }

  /// True when a registered backend type has a native one-shot that runs without tools.
  pub fn backend_type_has_tool_less_one_shot(&self, backend_type: &str) -> bool {
    self
      .backend_types
      .get(backend_type)
      .is_some_and(|registration| registration.factory.one_shot_is_tool_less())
  }

  /// True when a registered backend type has a lookup run.
  pub fn backend_type_has_lookup(&self, backend_type: &str) -> bool {
    self
      .backend_types
      .get(backend_type)
      .is_some_and(|registration| registration.factory.has_lookup())
  }

  /// The lifecycle of `backend_type`: its registered lifecycle, or the default one. An unregistered type fails.
  pub fn lifecycle_for(&self, backend_type: &str) -> anyhow::Result<Arc<dyn BackendLifecycle>> {
    match self.backend_types.get(backend_type) {
      Some(registration) => {
        Ok(registration.lifecycle.clone().unwrap_or_else(|| Arc::clone(&self.default_lifecycle)))
      }
      None => bail!("Unknown backend type: {backend_type}"),
    }
  }

  /// The serve transport of `backend_type`, or `None` when the type registered none.
  pub fn serve_transport(&self, backend_type: &str) -> Option<Arc<dyn ServeTransport>> {
    self.backend_types.get(backend_type)?.lifecycle.as_ref()?.serve_transport()
  }

  /// The name of every registered backend type.
  pub fn backend_type_names(&self) -> impl Iterator<Item = &'static str> + '_ {
    self.backend_types.values().map(|registration| registration.type_name)
  }

  /// Every registered lifecycle, each once, in registration order. Types without one are left out.
  pub fn lifecycles(&self) -> Vec<Arc<dyn BackendLifecycle>> {
    let mut found: Vec<Arc<dyn BackendLifecycle>> = Vec::new();
    for registration in self.backend_types.values() {
      if let Some(lifecycle) = &registration.lifecycle
        && !found.iter().any(|known| Arc::ptr_eq(known, lifecycle))
      {
        found.push(Arc::clone(lifecycle));
      }
    }
    found
  }

  /// Drops the session's pending idle timer on every backend that keeps one: a session that changes backend keeps
  /// none.
  pub fn disarm_idle_compaction(&self, session_id: &str) {
    for lifecycle in self.lifecycles() {
      lifecycle.disarm_idle_compaction(session_id);
    }
  }

  /// The wait for the session's running idle compaction on every backend that keeps one.
  pub async fn settle_idle_compaction(&self, session_id: &str) -> anyhow::Result<()> {
    for lifecycle in self.lifecycles() {
      lifecycle.settle_idle_compaction(session_id).await?;
    }
    Ok(())
  }

  /// The type whose family prefix starts `backend_id`, or `None`. It names the type of a backend id that config no
  /// longer defines.
  pub fn type_for_family_prefix(&self, backend_id: &str) -> Option<&'static str> {
    self.backend_types.values().find_map(|registration| {
      let prefix = registration.traits.family_prefix?;
      backend_id.starts_with(prefix).then_some(registration.type_name)
    })
  }

  /// The one type that serves the translate fallback. None registered is an error.
  pub fn translate_fallback(&self) -> anyhow::Result<&BackendTypeRegistration> {
    match self.backend_types.values().find(|registration| registration.translate_fallback) {
      Some(registration) => Ok(registration),
      None => bail!("no backend type serves the translate fallback"),
    }
  }

  /// The backend of `option`'s type, built with its factory.
  pub fn build_backend(
    &self,
    option: &BackendOption,
    cfg: &CharlieBotConfig,
    launch: LaunchArgs,
  ) -> anyhow::Result<Box<dyn AgentBackend>> {
    let Some(registration) = self.backend_types.get(&option.backend_type) else {
      bail!("Unknown backend type: {}", option.backend_type);
    };
    registration.factory.build(Some(option), cfg, launch)
  }

  /// The application of every child-environment edit to `env`, in registration order.
  pub fn apply_child_env(&self, env: &mut Env) {
    for edit in self.child_envs.values() {
      edit(env);
    }
  }

  /// The context limits of `kind`, or `None` when no package registered the kind.
  /// A matching backend provider takes precedence when `option` names its type.
  pub fn reading_limits_for(
    &self,
    kind: &str,
    run_kind: RunKind,
    option: Option<&BackendOption>,
  ) -> Option<ContextLimits> {
    self
      .backend_reading_limits_for(kind, run_kind, option)
      .or_else(|| self.reading_limits.get(kind).map(|limits| limits(run_kind)))
  }

  /// The context limits that the option's own type registered for `kind`, or `None` when its type registered none.
  /// Only these limits read the option's configured fields; the kind's shared limits are not a fact of the option.
  pub fn backend_reading_limits_for(
    &self,
    kind: &str,
    run_kind: RunKind,
    option: Option<&BackendOption>,
  ) -> Option<ContextLimits> {
    let option = option?;
    self
      .backend_reading_limits
      .iter()
      .find(|registration| {
        registration.backend_type == option.backend_type && registration.reading_kind == kind
      })
      .map(|registration| (registration.limits)(option, run_kind))
  }

  /// The usage-resolver constructor of `backend_type`, or `None` when the type has none.
  pub fn usage_resolver_for(&self, backend_type: &str) -> Option<UsageResolverConstructor> {
    self.usage_resolvers.get(backend_type).cloned()
  }
}

/// A matching WebSocket registration and the path segments captured by its `*` wildcards.
pub struct WebSocketMatch {
  /// The registered handler.
  pub handler: WebSocketHandler,
  /// The decoded segments captured by `*`, in pattern order.
  pub segments: Vec<String>,
  /// What the server checks before the handler runs.
  pub admission: WebSocketAdmission,
}

impl RouterRegistration {
  /// Whether the router claims a decoded request path.
  pub fn claims(&self, path: &str) -> bool {
    match &self.claim {
      PathClaim::Patterns(routes) => routes.claims(path),
      PathClaim::Predicate(matches) => matches(path),
    }
  }
}

impl RuntimeHooks {
  /// The registration of a router. Routers merge in registration order.
  pub fn router(
    &mut self,
    build: impl Fn(&Arc<FeatureContext>) -> Router + Send + Sync + 'static,
    matches: PathMatch,
  ) -> Result<(), HookError> {
    self
      .routers
      .push(RouterRegistration { build: Arc::new(build), claim: PathClaim::Predicate(matches) });
    Ok(())
  }

  /// The registration of a router by the route patterns it mounts, in axum's syntax. Routers merge in registration
  /// order.
  pub fn router_patterns(
    &mut self,
    build: impl Fn(&Arc<FeatureContext>) -> Router + Send + Sync + 'static,
    patterns: &[&str],
  ) -> Result<(), HookError> {
    let claims = RouteClaims::new(patterns).map_err(|error| HookError(error.to_string()))?;
    self
      .routers
      .push(RouterRegistration { build: Arc::new(build), claim: PathClaim::Patterns(claims) });
    Ok(())
  }

  /// The registration of an authenticated WebSocket route. Each `*` matches one non-empty path segment.
  pub fn websocket(
    &mut self,
    pattern: &'static str,
    handler: WebSocketHandler,
  ) -> Result<(), HookError> {
    self.websocket_routes.insert(pattern, (handler, WebSocketAdmission::AccessKey))
  }

  /// The registration of a WebSocket route for a browser extension, which holds no access key: see
  /// [`WebSocketAdmission::Extension`].
  pub fn extension_websocket(
    &mut self,
    pattern: &'static str,
    handler: WebSocketHandler,
  ) -> Result<(), HookError> {
    self.websocket_routes.insert(pattern, (handler, WebSocketAdmission::Extension))
  }

  /// The first registered handler whose pattern matches `path`, with captured segments in pattern order.
  pub fn websocket_match(&self, path: &str) -> Option<WebSocketMatch> {
    let path_segments: Vec<&str> = path.split('/').collect();
    self.websocket_routes.pairs().find_map(|(pattern, (handler, admission))| {
      let pattern_segments: Vec<&str> = pattern.split('/').collect();
      if pattern_segments.len() != path_segments.len() {
        return None;
      }
      let mut segments = Vec::new();
      let segment_pairs = pattern_segments.iter().zip(&path_segments);
      for (expected, actual) in segment_pairs {
        if *expected == "*" {
          if actual.is_empty() {
            return None;
          }
          segments.push((*actual).to_string());
        } else if expected != actual {
          return None;
        }
      }
      Some(WebSocketMatch { handler: *handler, segments, admission: *admission })
    })
  }

  /// The registration of a service under its own name (`wiring.register_service`).
  pub fn service(&mut self, service: Arc<dyn Service>) -> Result<(), HookError> {
    let name = service.name();
    self.services.insert(name, service)
  }

  /// The registration of the plan-registry reader. `web_reply` reads a session's plan links through it.
  pub fn plan_registry(&mut self, read: PlanRegistryFn) -> Result<(), HookError> {
    self.plan_registry.insert_single("plan_registry", read)
  }

  /// The registered plan-registry reader; a server with none fails rather than reading plan links without it.
  pub fn plan_registry_reader(&self) -> anyhow::Result<PlanRegistryFn> {
    self
      .plan_registry
      .values()
      .next()
      .copied()
      .ok_or_else(|| anyhow::anyhow!("the static wiring registers no plan registry"))
  }

  /// The registration of the reader of a stored status's open work, which the idle close reads.
  pub fn status_holds(&mut self, read: StatusHoldsFn) -> Result<(), HookError> {
    self.status_holds.insert_single("status_holds", read)
  }

  /// The registered status holds reader; a server with none fails rather than closing a session with open work.
  pub fn status_holds_reader(&self) -> anyhow::Result<StatusHoldsFn> {
    self
      .status_holds
      .values()
      .next()
      .copied()
      .ok_or_else(|| anyhow::anyhow!("the static wiring registers no status holds reader"))
  }

  /// Registers the reader of a session's `/plans` answer, which the bootstrap answer carries.
  pub fn plan_answer(&mut self, answer: PlanAnswer) -> Result<(), HookError> {
    self.plan_answer.insert_single("plan_answer", answer)
  }

  /// The registered `/plans` answer reader. A server with none fails the bootstrap.
  pub fn plan_answer_reader(&self) -> anyhow::Result<PlanAnswer> {
    self
      .plan_answer
      .values()
      .next()
      .copied()
      .ok_or_else(|| anyhow::anyhow!("the static wiring registers no plan answer"))
  }

  /// The registration of one reader of the derived Waiting on you items under `key`. `web_reply` lists the rows of
  /// every reader beside the stored items, joined in registration order.
  pub fn derived_waiting_items(
    &mut self,
    key: &'static str,
    read: OpenWaitingItemsFn,
  ) -> Result<(), HookError> {
    self.derived_waiting_items.insert(key, read)
  }

  /// The registration of a derived reader whose items are login asks: it is one of `derived_waiting_items`, and the
  /// sidebar marks each session that holds one of its items.
  pub fn login_waiting_items(
    &mut self,
    key: &'static str,
    read: OpenWaitingItemsFn,
  ) -> Result<(), HookError> {
    self.derived_waiting_items(key, read)?;
    self.login_waiting_items.insert(key, read)
  }

  /// The registered login readers with their keys, in registration order.
  pub fn login_waiting_readers(
    &self,
  ) -> impl Iterator<Item = (&'static str, OpenWaitingItemsFn)> + '_ {
    self.login_waiting_items.pairs().map(|(key, read)| (key, *read))
  }

  /// The registered derived Waiting on you readers with their keys, in registration order. A server with none fails
  /// rather than hiding the host waits.
  pub fn derived_waiting_items_readers(
    &self,
  ) -> anyhow::Result<Vec<(&'static str, OpenWaitingItemsFn)>> {
    let readers: Vec<(&'static str, OpenWaitingItemsFn)> =
      self.derived_waiting_items.pairs().map(|(key, read)| (key, *read)).collect();
    if readers.is_empty() {
      anyhow::bail!("the static wiring registers no derived Waiting on you reader");
    }
    Ok(readers)
  }

  /// The registration of the reader of the host login records.
  pub fn host_logins(&mut self, read: HostLoginsFn) -> Result<(), HookError> {
    self.host_logins.insert_single("host_logins", read)
  }

  /// The registered host login reader; a server with none fails rather than gating a fire without host state.
  pub fn host_logins_reader(&self) -> anyhow::Result<HostLoginsFn> {
    self
      .host_logins
      .values()
      .next()
      .copied()
      .ok_or_else(|| anyhow::anyhow!("the static wiring registers no host login reader"))
  }

  /// The registration of the bound-round readers of scheduled tasks.
  pub fn bound_round(&mut self, readers: BoundRoundReaders) -> Result<(), HookError> {
    self.bound_rounds.insert_single("bound_round", readers)
  }

  /// The registered bound-round readers; a server with none fails rather than starting a bound round it cannot check.
  pub fn bound_round_readers(&self) -> anyhow::Result<BoundRoundReaders> {
    self
      .bound_rounds
      .values()
      .next()
      .cloned()
      .ok_or_else(|| anyhow::anyhow!("the static wiring registers no bound round readers"))
  }

  /// The registration of the owner of lost turns' scheduled-trigger inputs.
  pub fn lost_trigger(&mut self, on_lost: LostTriggerFn) -> Result<(), HookError> {
    self.lost_triggers.insert_single("lost_trigger", on_lost)
  }

  /// The registered owner of lost turns' trigger inputs, or `None` when no package registers one.
  pub fn lost_trigger_observer(&self) -> Option<LostTriggerFn> {
    self.lost_triggers.values().next().copied()
  }

  /// The registration of the reader of the sessions that an enabled scheduled task binds with a next fire.
  pub fn bound_next_fire(&mut self, read: BoundNextFireFn) -> Result<(), HookError> {
    self.bound_next_fire.insert_single("bound_next_fire", read)
  }

  /// The registered bound-next-fire reader; a server with none fails rather than answering a turn's wake check without
  /// the scheduled tasks.
  pub fn bound_next_fire_reader(&self) -> anyhow::Result<BoundNextFireFn> {
    self
      .bound_next_fire
      .values()
      .next()
      .copied()
      .ok_or_else(|| anyhow::anyhow!("the static wiring registers no bound next fire reader"))
  }

  /// The registration of the probe of one host.
  pub fn host_probe(&mut self, probe: HostProbeFn) -> Result<(), HookError> {
    self.host_probes.insert_single("host_probe", probe)
  }

  /// The registered host probe; a server with none fails rather than starting a fire that it cannot check.
  pub fn host_probe_reader(&self) -> anyhow::Result<HostProbeFn> {
    self
      .host_probes
      .values()
      .next()
      .copied()
      .ok_or_else(|| anyhow::anyhow!("the static wiring registers no host probe"))
  }

  /// The registration of the fork-assertion runner. `web_reply`'s status gate runs a linked page through it.
  pub fn fork_assertions(&mut self, run: ForkAssertionsFn) -> Result<(), HookError> {
    self.fork_assertions.insert_single("fork_assertions", run)
  }

  /// The registered fork-assertion runner; a host with none fails rather than gating a page without it.
  pub fn fork_assertions_runner(&self) -> anyhow::Result<ForkAssertionsFn> {
    self
      .fork_assertions
      .values()
      .next()
      .copied()
      .ok_or_else(|| anyhow::anyhow!("the static wiring registers no fork assertions"))
  }

  /// The registration of the page delivery gate.
  pub fn page_gate(&mut self, gate: PageGateFn) -> Result<(), HookError> {
    self.page_gate.insert_single("page_gate", gate)
  }

  /// The registered page gate; a host with none fails rather than delivering a page unchecked.
  pub fn page_gate_runner(&self) -> anyhow::Result<PageGateFn> {
    self
      .page_gate
      .values()
      .next()
      .copied()
      .ok_or_else(|| anyhow::anyhow!("the static wiring registers no page gate"))
  }

  /// The registration of the one reader of the keys that a run's output names.
  pub fn output_keys(&mut self, read: OutputKeysFn) -> Result<(), HookError> {
    self.output_keys.insert_single("output_keys", read)
  }

  /// The registered reader of run output keys, or `None` when no package registers one.
  pub fn output_keys_reader(&self) -> Option<OutputKeysFn> {
    self.output_keys.values().next().copied()
  }

  /// The registration of the user DM hook.
  pub fn user_dm(&mut self, dm: UserDmFn) -> Result<(), HookError> {
    self.user_dm.insert_single("user_dm", dm)
  }

  /// The registered user DM sender; fails when no package registers one.
  pub fn user_dm_sender(&self) -> anyhow::Result<UserDmFn> {
    self
      .user_dm
      .values()
      .next()
      .copied()
      .ok_or_else(|| anyhow::anyhow!("the static wiring registers no user DM sender"))
  }

  /// The registration of the host-owner DM hook.
  pub fn owner_dm(&mut self, dm: OwnerDmFn) -> Result<(), HookError> {
    self.owner_dm.insert_single("owner_dm", dm)
  }

  /// The registered host-owner DM sender; fails when no package registers one.
  pub fn owner_dm_sender(&self) -> anyhow::Result<OwnerDmFn> {
    self
      .owner_dm
      .values()
      .next()
      .copied()
      .ok_or_else(|| anyhow::anyhow!("the static wiring registers no owner DM sender"))
  }

  /// The registration of the worktree remover (`runtime.tasks`).
  pub fn worktree_removal(&mut self, remove: WorktreeRemovalFn) -> Result<(), HookError> {
    self.worktree_removals.insert_single("worktree_removal", remove)
  }

  /// The registered worktree remover; a server with none fails rather than sweeping a worktree it cannot remove.
  pub fn worktree_remover(&self) -> anyhow::Result<WorktreeRemovalFn> {
    self
      .worktree_removals
      .values()
      .next()
      .copied()
      .ok_or_else(|| anyhow::anyhow!("the static wiring registers no worktree remover"))
  }

  /// The registration of the run files' retention reader (`features/disk_sweep`).
  pub fn run_files_retention(&mut self, days: RunFilesRetentionFn) -> Result<(), HookError> {
    self.run_files_retentions.insert_single("run_files_retention", days)
  }

  /// The days a closed session's run files last under `config`, or `None` while nothing removes them.
  pub fn run_files_retention_days(&self, config: &CharlieBotConfig) -> Option<u64> {
    self.run_files_retentions.values().next().and_then(|days| days(config))
  }

  /// The registration of the session-path remover (the usage package, through the server's registration list).
  pub fn session_path_removal(&mut self, remove: SessionPathRemovalFn) -> Result<(), HookError> {
    self.session_path_removals.insert_single("session_path_removal", remove)
  }

  /// The registered session-path remover, or `None` while no package registers one. The disk sweep refuses its session
  /// classes in that case, so the absence is read there rather than failed here.
  pub fn session_path_remover(&self) -> Option<SessionPathRemovalFn> {
    self.session_path_removals.values().next().copied()
  }

  /// The registration of a file view (`wiring.register_file_view`).
  pub fn file_view(
    &mut self,
    name: &'static str,
    view: Arc<dyn FileView>,
  ) -> Result<(), HookError> {
    self.file_views.insert(name, view)
  }

  /// The registration of a startup check (`wiring.register_startup_check`).
  pub fn startup_check(
    &mut self,
    name: &'static str,
    check: StartupCheckFn,
  ) -> Result<(), HookError> {
    self.startup_checks.insert(name, check)
  }

  /// The registration of a startup check that only tests credentials. A `config.yaml` home runs it at start; on a
  /// `config.star` home the server's credential check reads the same fields.
  pub fn credential_check(
    &mut self,
    name: &'static str,
    check: StartupCheckFn,
  ) -> Result<(), HookError> {
    self.credential_checks.insert(name, check)
  }

  /// The registration of a config notice.
  pub fn config_notice(
    &mut self,
    name: &'static str,
    notice: ConfigNoticeFn,
  ) -> Result<(), HookError> {
    self.config_notices.insert(name, notice)
  }

  /// The registration of a config check (`config_registry.register_config_check`).
  pub fn config_check(&mut self, name: &'static str, check: CheckFn) -> Result<(), HookError> {
    self.config_checks.insert(name, check)
  }

  /// The registration of a diff root (`wiring.register_diff_root`).
  pub fn diff_root(&mut self, name: &'static str, root: DiffRootFn) -> Result<(), HookError> {
    self.diff_roots.insert(name, root)
  }

  /// The registration of a scheduled handler under its task name (`scheduled_handlers.register_handler`).
  pub fn scheduled_handler(
    &mut self,
    name: &'static str,
    handler: impl Fn(
      Arc<FeatureContext>,
      Map<String, Value>,
    ) -> BoxFuture<'static, anyhow::Result<String>>
    + Send
    + Sync
    + 'static,
  ) -> Result<(), HookError> {
    self.scheduled_handlers.insert(name, Arc::new(handler))
  }

  /// The routers in registration order.
  pub fn routers(&self) -> &[RouterRegistration] {
    &self.routers
  }

  /// The services that start in `phase`, in registration order.
  pub fn services_in(&self, phase: Phase) -> Vec<Arc<dyn Service>> {
    self.services.values().filter(|service| service.phase() == phase).cloned().collect()
  }

  /// The file views in registration order.
  pub fn file_views(&self) -> impl Iterator<Item = (&'static str, &Arc<dyn FileView>)> {
    self.file_views.pairs()
  }

  /// The startup checks in registration order.
  pub fn startup_checks(&self) -> impl Iterator<Item = (&'static str, StartupCheckFn)> + '_ {
    self.startup_checks.pairs().map(|(name, check)| (name, *check))
  }

  /// The credential checks in registration order.
  pub fn credential_checks(&self) -> impl Iterator<Item = (&'static str, StartupCheckFn)> + '_ {
    self.credential_checks.pairs().map(|(name, check)| (name, *check))
  }

  /// The lines of the config notices for `cfg`, in registration order.
  pub fn config_notice_lines<'a>(
    &'a self,
    cfg: &'a CharlieBotConfig,
  ) -> impl Iterator<Item = String> + 'a {
    self.config_notices.pairs().filter_map(|(_, notice)| notice(cfg))
  }

  /// The diff roots in registration order.
  pub fn diff_roots(&self) -> impl Iterator<Item = (&'static str, DiffRootFn)> + '_ {
    self.diff_roots.pairs().map(|(name, root)| (name, *root))
  }

  /// The scheduled handler registered under `name`, or `None` when no package registered it.
  pub fn scheduled_handler_named(&self, name: &str) -> Option<ScheduledHandlerFn> {
    self.scheduled_handlers.get(name).cloned()
  }
}

impl RuntimeHooks {
  /// The registration of a template global whose value depends only on the config and the credentials
  /// (`page_render.register_template_global` with `stable=True`). The engine evaluates it at the next render and
  /// reuses that value until either file moves.
  pub fn template_global_stable(
    &mut self,
    name: &'static str,
    global: TemplateGlobalFn,
  ) -> Result<(), HookError> {
    self.register_global(name, global, TemplateGlobalScope::Stable)
  }

  /// The registration of a template global (`page_render.register_template_global`). The engine evaluates it at
  /// every render, so its value may follow any live state the feature context reaches.
  pub fn template_global(
    &mut self,
    name: &'static str,
    global: TemplateGlobalFn,
  ) -> Result<(), HookError> {
    self.register_global(name, global, TemplateGlobalScope::Live)
  }

  pub(crate) fn register_global(
    &mut self,
    name: &'static str,
    global: TemplateGlobalFn,
    scope: TemplateGlobalScope,
  ) -> Result<(), HookError> {
    self.template_globals.insert(name, TemplateGlobalRegistration { function: global, scope })
  }

  /// The registration of a home-page card (`page_render.register_home_card`).
  pub fn home_card(&mut self, card: HomeCard) -> Result<(), HookError> {
    self.home_cards.push(card);
    Ok(())
  }

  /// The registered packages in registration order: the template search path and the static mounts follow it.
  pub fn page_packages(&self) -> &[&'static str] {
    &self.page_packages
  }

  /// The template globals with their names, in registration order.
  pub fn template_globals(
    &self,
  ) -> impl Iterator<Item = (&'static str, TemplateGlobalRegistration)> + '_ {
    self.template_globals.pairs().map(|(name, global)| (name, *global))
  }

  /// The home-page cards in registration order.
  pub fn home_cards(&self) -> &[HomeCard] {
    &self.home_cards
  }
}

/// A [`PromptSource::scope`] value: the shared base rules.
pub const SCOPE_BASE: &str = "base";

/// A [`PromptSource::scope`] value: a memory selection.
pub const SCOPE_MEMORY: &str = "memory";

/// A [`PromptSource::scope`] value: a subtree rule.
pub const SCOPE_SUBTREE: &str = "subtree";

/// A [`PromptSource::scope`] value: a node rule.
pub const SCOPE_NODE: &str = "node";

/// A [`PromptSource::scope`] value: a taste index segment.
pub const SCOPE_TASTE: &str = "taste";

/// A [`PromptSource::scope`] value: a session's status Goal, read into the goal block of a manager or worker prompt.
pub const SCOPE_GOAL: &str = "goal";

/// A [`RuleSegment::delivery`] value: the block's full text.
pub const DELIVERY_FULL: &str = "full";

/// A [`RuleSegment::delivery`] value: an index listing of the material.
pub const DELIVERY_INDEX: &str = "index";

impl RuntimeHooks {
  /// The contributions whose turn-end checks apply to a turn of `meta`'s session, in registration order.
  pub fn turn_contributions_for(
    &self,
    features: &FeatureContext,
    meta: &SessionMetadata,
  ) -> anyhow::Result<Vec<Arc<dyn TurnContribution>>> {
    let mut applying = Vec::new();
    let cfg = features.config.get()?;
    for contribution in self.serving_contributions(meta, &cfg) {
      if contribution.applies_to_turn(features, meta)? {
        applying.push(Arc::clone(contribution));
      }
    }
    Ok(applying)
  }

  /// The contributions that serve `meta`'s session, in registration order: all but those that another one `replaces`.
  fn serving_contributions<'a>(
    &'a self,
    meta: &SessionMetadata,
    cfg: &CharlieBotConfig,
  ) -> impl Iterator<Item = &'a Arc<dyn TurnContribution>> {
    let replaced: Vec<&'static str> = self
      .turn_contributions
      .values()
      .flat_map(|contribution| contribution.replaces(cfg, meta).iter().copied())
      .collect();
    self
      .turn_contributions
      .pairs()
      .filter(move |(name, _)| !replaced.contains(name))
      .map(|(_, contribution)| contribution)
  }

  /// Whether some registered contribution answers the turn-end check `name`.
  pub fn answers_turn_end_check(&self, name: &str) -> bool {
    self
      .turn_contributions
      .values()
      .any(|contribution| contribution.turn_end_check_names().contains(&name))
  }

  /// The registration of a turn contribution. A chat renderer type that an
  /// earlier contribution, or this one, already renders fails here, at the aggregator's build.
  pub fn turn_contribution(
    &mut self,
    name: &'static str,
    contribution: Arc<dyn TurnContribution>,
  ) -> Result<(), HookError> {
    let mut rendered: Vec<&'static str> = self
      .turn_contributions
      .values()
      .flat_map(|known| known.event_renderers().into_iter().map(|(event_type, _)| event_type))
      .collect();
    for (event_type, _) in contribution.event_renderers() {
      if rendered.contains(&event_type) {
        return Err(HookError(format!(
          "event type {event_type:?} is rendered by more than one turn contribution"
        )));
      }
      rendered.push(event_type);
    }
    self.turn_contributions.insert(name, contribution)
  }

  /// The instruction segments of every contribution, in registration order.
  pub fn instruction_segments(
    &self,
    meta: &SessionMetadata,
    kind: &str,
    cfg: &CharlieBotConfig,
    repo: &RepoRoot,
  ) -> anyhow::Result<Vec<RuleSegment>> {
    let mut segments = Vec::new();
    for contribution in self.serving_contributions(meta, cfg) {
      segments.extend(contribution.instruction_segments(meta, kind, cfg, repo)?);
    }
    Ok(segments)
  }

  /// The input preamble of `input_event`: the preambles that the contributions give, one line each, in registration
  /// order; `None` when no contribution gives one.
  pub fn input_preamble(&self, meta: &SessionMetadata, input_event: &Value) -> Option<String> {
    let preambles: Vec<String> = self
      .turn_contributions
      .values()
      .filter_map(|contribution| contribution.input_preamble(meta, input_event))
      .collect();
    (!preambles.is_empty()).then(|| preambles.join("\n"))
  }

  /// The writer's opener of an agent message input, or `None` when no contribution names one. Two contributions that
  /// name the writer of one input fail the call.
  pub fn agent_message_source(
    &self,
    meta: &SessionMetadata,
    input_event: &Value,
  ) -> anyhow::Result<Option<String>> {
    let mut sources = self
      .turn_contributions
      .values()
      .filter_map(|contribution| contribution.agent_message_source(meta, input_event));
    let source = sources.next();
    anyhow::ensure!(
      sources.next().is_none(),
      "two turn contributions name the writer of one agent message"
    );
    Ok(source)
  }

  /// The status Goal text of `meta`, or `None` when it stores none. One contribution owns the status, so two that
  /// answer fail the call. A contribution that cannot read the status fails the call too.
  pub fn status_goal(&self, meta: &SessionMetadata) -> anyhow::Result<Option<String>> {
    let mut answers = Vec::new();
    for contribution in self.turn_contributions.values() {
      if let Some(goal) = contribution.status_goal(meta)? {
        answers.push(goal);
      }
    }
    match answers.len() {
      0 => Ok(None),
      1 => Ok(answers.pop()),
      _ => bail!("status Goal: more than one turn contribution answers for session {}", meta.id),
    }
  }

  /// The run of every contribution's `seed_session_goal` in registration order.
  pub async fn seed_session_goal(
    &self,
    meta: &SessionMetadata,
    features: &Arc<FeatureContext>,
  ) -> anyhow::Result<()> {
    for contribution in self.turn_contributions.values() {
      contribution.seed_session_goal(meta, features).await?;
    }
    Ok(())
  }

  /// True when a registered contribution marks the turn-end unread flag for `meta` itself.
  pub fn turn_end_unread_claimed(&self, meta: &SessionMetadata) -> bool {
    self.turn_contributions.values().any(|contribution| contribution.claims_turn_end_unread(meta))
  }

  /// The run of every contribution's `before_turn` in registration order.
  pub async fn before_turn(
    &self,
    meta: &SessionMetadata,
    cfg: &CharlieBotConfig,
    features: &Arc<FeatureContext>,
  ) -> anyhow::Result<()> {
    for contribution in self.turn_contributions.values() {
      contribution.before_turn(meta, cfg, features).await?;
    }
    Ok(())
  }
}

impl RuntimeHooks {
  /// The registration of a sequence controller (`sequence_controllers.register_sequence_controller`). A repeated
  /// name fails.
  pub fn sequence_controller(
    &mut self,
    name: &'static str,
    controller: Arc<dyn SequenceController>,
  ) -> Result<(), HookError> {
    self.sequence_controllers.insert(name, controller)
  }

  /// The registered controllers in registration order.
  pub fn sequence_controllers(&self) -> impl Iterator<Item = &Arc<dyn SequenceController>> {
    self.sequence_controllers.values()
  }

  /// The registration of one platform's draft support. A repeated platform name fails.
  pub fn draft_platform(
    &mut self,
    name: &'static str,
    factory: DraftPlatformFactory,
  ) -> Result<(), HookError> {
    self.draft_platforms.insert(name, factory)
  }

  /// The constructor of the platform registered under `name`, or `None` when no package registered it.
  pub fn draft_platform_factory(&self, name: &str) -> Option<DraftPlatformFactory> {
    self.draft_platforms.get(name).cloned()
  }

  /// Whether a registered controller owns `meta`.
  pub fn sequence_owns_session(&self, meta: &SessionMetadata) -> bool {
    self.sequence_controllers().any(|controller| controller.owns_session(meta))
  }

  /// The binding of `session_id`. Two controllers that both bind one session fail.
  pub fn binding_for(&self, session_id: &str) -> anyhow::Result<Option<Arc<dyn SequenceBinding>>> {
    let mut found: Option<Arc<dyn SequenceBinding>> = None;
    for controller in self.sequence_controllers() {
      let Some(binding) = controller.binding(session_id) else {
        continue;
      };
      if found.is_some() {
        anyhow::bail!("multiple sequence controllers bind session {session_id:?}");
      }
      found = Some(binding);
    }
    Ok(found)
  }

  /// Merges every controller's listing fields into one row map. Every requested id has an entry, possibly empty.
  pub fn sequence_listing_fields(
    &self,
    session_ids: &[String],
    now: UtcDateTime,
  ) -> HashMap<String, Map<String, Value>> {
    let mut ids = session_ids.to_vec();
    ids.sort();
    ids.dedup();
    let mut fields: HashMap<String, Map<String, Value>> =
      ids.iter().map(|id| (id.clone(), Map::new())).collect();
    for controller in self.sequence_controllers() {
      for (session_id, controller_fields) in controller.listing_fields(&ids, now) {
        fields.entry(session_id).or_default().extend(controller_fields);
      }
    }
    fields
  }
}

impl RuntimeHooks {
  /// The registration of a sidebar contribution (`sidebar_contributions.register_sidebar_contribution`).
  pub fn sidebar_contribution(
    &mut self,
    name: &'static str,
    contribution: Arc<dyn SidebarContribution>,
  ) -> Result<(), HookError> {
    self.sidebar_contributions.insert(name, contribution)
  }

  /// The sidebar contributions in registration order.
  pub fn sidebar_contributions(&self) -> impl Iterator<Item = &Arc<dyn SidebarContribution>> {
    self.sidebar_contributions.values()
  }
}

impl RuntimeHooks {
  /// The registration of a usage source (`usage_source_registration.register_source`). A repeated name, or an id prefix
  /// that an
  /// earlier source holds, fails.
  pub fn usage_source(&mut self, source: UsageSource) -> Result<(), HookError> {
    for prefix in source.id_prefixes {
      if let Some(owner) =
        self.usage_sources.values().find(|known| known.id_prefixes.contains(prefix))
      {
        return Err(HookError(format!(
          "usage source {:?}: id prefix {prefix:?} already belongs to {:?}",
          source.name, owner.name
        )));
      }
    }
    self.usage_sources.insert(source.name, source)
  }

  /// Attribute the usage of backends of `backend_type` to the source named `source`
  /// (`usage_source_registration.attribute_backend_type`). The source may register after the attribution.
  pub fn attribute_backend_type(
    &mut self,
    backend_type: &'static str,
    source: &'static str,
  ) -> Result<(), HookError> {
    self.usage_attributions.insert(backend_type, source)
  }

  /// The usage sources in registration order.
  pub fn usage_sources(&self) -> impl Iterator<Item = &UsageSource> {
    self.usage_sources.values()
  }

  /// The source `backend_type` is attributed to, or `None` for a type with no usage source. An attribution to an
  /// unregistered source fails.
  pub fn usage_source_for(&self, backend_type: &str) -> anyhow::Result<Option<&UsageSource>> {
    let Some(name) = self.usage_attributions.get(backend_type) else {
      return Ok(None);
    };
    match self.usage_sources.get(name) {
      Some(source) => Ok(Some(source)),
      None => bail!(
        "backend type {backend_type:?} is attributed to usage source {name:?}, which is not registered"
      ),
    }
  }

  /// The quota accounts of every source that declares `quota_accounts` and that a configured backend option draws on,
  /// in source registration order. Every option counts, hidden or not, since a hidden option still runs through its
  /// pool. The first source error stops the call.
  pub fn quota_accounts(
    &self,
    cfg: &CharlieBotConfig,
  ) -> anyhow::Result<Vec<Arc<dyn QuotaAccount>>> {
    let mut drawn = BTreeSet::new();
    for option in &cfg.backends.options {
      if let Some(source) = self.usage_source_for(&option.backend_type)? {
        drawn.insert(source.name);
      }
    }
    let mut accounts = Vec::new();
    for source in self.usage_sources.values() {
      if !drawn.contains(source.name) {
        continue;
      }
      let Some(implementation) = source.implementation.as_ref() else {
        continue;
      };
      if implementation.ops().quota_accounts {
        accounts.extend(implementation.quota_accounts(cfg)?);
      }
    }
    Ok(accounts)
  }
}

/// A registration step that builds a process host. A failure fails the server's startup with the error's full chain.
pub fn registration_step<T>(step: anyhow::Result<T>) -> Result<T, HookError> {
  step.map_err(|error| HookError(format!("{error:#}")))
}

impl RuntimeHooks {
  /// The registration of a pre-recovery step (for example the session cgroup sweep). Steps run in registration order.
  pub fn pre_recovery_step(&mut self, name: &'static str, step: StepFn) -> Result<(), HookError> {
    self.pre_recovery_steps.insert(name, step)
  }

  /// The names of the registered pre-recovery steps, in registration order.
  pub fn pre_recovery_step_names(&self) -> Vec<&'static str> {
    self.pre_recovery_steps.pairs().map(|(name, _)| name).collect()
  }

  /// The registration of a recovery step. Steps run in registration order, each in its own task.
  pub fn recovery_step(&mut self, name: &'static str, step: StepFn) -> Result<(), HookError> {
    self.recovery_steps.insert(name, step)
  }

  /// The registration of the trigger step, which runs after recovery and before the ready services. At most one
  /// registers it.
  pub fn trigger_step(&mut self, name: &'static str, step: StepFn) -> Result<(), HookError> {
    self.trigger_step.insert_single(name, step)
  }

  /// The registration of a let-go step. Normal stops run it after the shutdown log; failed startup runs it
  /// during cleanup.
  pub fn let_go_step(&mut self, name: &'static str, step: StepFn) -> Result<(), HookError> {
    self.let_go_steps.insert(name, step)
  }
}
