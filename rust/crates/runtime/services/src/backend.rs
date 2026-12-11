//! Backend runtime contracts and lifecycle registrations.

use std::sync::Arc;

use serde_json::Value;

pub use crate::hooks::{
  AGENTS_INSTRUCTIONS_FILE_NAME, AgentBackend, BackendFactory, BackendLifecycle, BackendReadingLimitsFn, BackendTraits,
  BackendTypeRegistration, CLAUDE_ACCOUNT_KWARG, CLAUDE_INSTRUCTIONS_FILE_NAME, ChildEnvFn, CompactionOutcome,
  CompactionRun, CompactionRunFn, ContextLimits, ContextStateFn, EXTRA_FLAGS_BACKEND_KWARG, EmitFn, Env, ExitedProbe,
  FinalStdoutOutcome, IMPROVE_TOKEN_MIN_SECONDS, IMPROVE_TOKEN_SHORT_EXIT, IdleArmContext, IdleStartGate, Launch,
  LaunchArgs, LaunchContext, LaunchKind, LaunchRefused, LaunchWatch, LoginRecord, OptionModel, ReadingLimitsFn,
  ReattachHold, RecordAccountFn, RemoteLaunch, ResumeStyle, RetryAfter, RunningTurnsFn, RuntimeHooks, ServeProcessSpec,
  ServeTransport, ServeTurn, ServeTurnArgs, ServeTurnResult, SessionContextStateFn, Translate, TransportKind,
  UsageResolver, UsageResolverConstructor, UsageResolverHost,
};
pub use crate::member_failure::MemberFailure;

/// The translator of a run with live input: each raw event goes through the codec (`DeliveryState::observe`).
pub struct MidturnTranslate(pub Arc<crate::midturn_delivery::DeliveryState>);

impl Translate for MidturnTranslate {
  fn translate(&mut self, raw: Value) -> anyhow::Result<Vec<Value>> {
    self.0.observe(&raw)
  }
}

/// The Claude account config directory: the `backend_kwargs` key the option launch writes and the Claude factory
/// reads, and the field the resolve answer carries the same directory under.
pub const CLAUDE_CONFIG_DIR_FIELD: &str = "claude_config_dir";

/// The process environment variable that carries a Claude account's config directory.
pub const CLAUDE_CONFIG_DIR_ENV: &str = "CLAUDE_CONFIG_DIR";

/// The Claude native session id: the `backend_kwargs` key the option launch and the Claude lifecycle write and the
/// Claude factory reads, and the thread-metadata field the backend keeps it in.
pub const CLAUDE_SESSION_ID_FIELD: &str = "claude_session_id";

/// The session-metadata field that keeps a session's Claude account label, which the Claude lifecycle and the pool
/// selection read. The launch object of the same spelling is `CLAUDE_ACCOUNT_KWARG`.
pub const CLAUDE_ACCOUNT_FIELD: &str = "claude_account";

/// The lifecycle of a backend type that registered none.
pub struct DefaultLifecycle;

impl BackendLifecycle for DefaultLifecycle {}

impl Default for RuntimeHooks {
  fn default() -> RuntimeHooks {
    RuntimeHooks::new()
  }
}

impl RuntimeHooks {
  /// An empty registry. The composition root registers each package into it.
  pub fn new() -> RuntimeHooks {
    RuntimeHooks {
      page_packages: Vec::new(),
      colleague_gate: None,
      wake_gate: None,
      routers: Vec::new(),
      websocket_routes: crate::hooks::HookTable::new("websocket route"),
      services: crate::hooks::HookTable::new("service"),
      file_views: crate::hooks::HookTable::new("file view"),
      startup_checks: crate::hooks::HookTable::new("startup check"),
      config_checks: crate::hooks::HookTable::new("config check"),
      config_sections: crate::hooks::HookTable::new("config section"),
      config_legacy_keys: crate::hooks::HookTable::new("legacy config key"),
      diff_roots: crate::hooks::HookTable::new("diff root"),
      template_globals: crate::hooks::HookTable::new("template global"),
      home_cards: Vec::new(),
      scheduled_handlers: crate::hooks::HookTable::new("scheduled handler"),
      must_scheduled_handlers: crate::hooks::HookTable::new("must-be-scheduled handler"),
      metadata_slots: Vec::new(),
      metadata_slot_validators: Vec::new(),
      turn_contributions: crate::hooks::HookTable::new("turn contribution"),
      sidebar_contributions: crate::hooks::HookTable::new("sidebar contribution"),
      usage_sources: crate::hooks::HookTable::new("usage source"),
      usage_attributions: crate::hooks::HookTable::new("usage attribution"),
      api_base_overrides: crate::hooks::HookTable::new("api base override"),
      listener_platforms: crate::hooks::HookTable::new("listener platform"),
      backend_types: crate::hooks::HookTable::new("backend type"),
      option_schemas: crate::hooks::HookTable::new("option schema"),
      child_envs: crate::hooks::HookTable::new("child env function"),
      reading_limits: crate::hooks::HookTable::new("reading limits"),
      backend_reading_limits: Vec::new(),
      usage_resolvers: crate::hooks::HookTable::new("usage resolver"),
      account_providers: crate::hooks::HookTable::new("account provider"),
      sequence_controllers: crate::hooks::HookTable::new("sequence controller"),
      draft_platforms: crate::hooks::HookTable::new("draft platform"),
      plan_registry: crate::hooks::HookTable::new("plan registry"),
      derived_waiting_items: crate::hooks::HookTable::new("derived waiting items reader"),
      host_logins: crate::hooks::HookTable::new("host login reader"),
      host_probes: crate::hooks::HookTable::new("host probe"),
      host_rows: crate::hooks::HookTable::new("host row readers"),
      sudo_requests: crate::hooks::HookTable::new("sudo request readers"),
      bound_rounds: crate::hooks::HookTable::new("bound round readers"),
      lost_triggers: crate::hooks::HookTable::new("lost trigger owner"),
      bound_next_fire: crate::hooks::HookTable::new("bound next fire reader"),
      fork_assertions: crate::hooks::HookTable::new("fork assertions"),
      taste_hooks: crate::hooks::HookTable::new("taste hooks"),
      page_forks: crate::hooks::HookTable::new("page forks reader"),
      page_genre: crate::hooks::HookTable::new("page genre reader"),
      user_dm: crate::hooks::HookTable::new("user dm"),
      owner_dm: crate::hooks::HookTable::new("owner dm"),
      worktree_removals: crate::hooks::HookTable::new("worktree removal"),
      default_lifecycle: Arc::new(DefaultLifecycle),
      pre_recovery_steps: crate::hooks::HookTable::new("pre-recovery step"),
      recovery_steps: crate::hooks::HookTable::new("recovery step"),
      trigger_step: crate::hooks::HookTable::new("trigger step"),
      let_go_steps: crate::hooks::HookTable::new("let-go step"),
    }
  }
}
