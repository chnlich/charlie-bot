//! Backend runtime contracts and lifecycle registrations.

use std::any::type_name;
use std::sync::Arc;

use serde_json::Value;

pub use crate::member_failure::MemberFailure;
pub use crate::registry::{
  AGENTS_INSTRUCTIONS_FILE_NAME, AgentBackend, BackendFactory, BackendLifecycle, BackendReadingLimitsFn, BackendTraits,
  BackendTypeRegistration, CLAUDE_INSTRUCTIONS_FILE_NAME, ChildEnvFn, CompactionOutcome, CompactionRun,
  CompactionRunFn, ContextLimits, ContextStateFn, EXTRA_FLAGS_BACKEND_KWARG, EmitFn, Env, ExitedProbe,
  FinalStdoutOutcome, IMPROVE_TOKEN_MIN_SECONDS, IMPROVE_TOKEN_SHORT_EXIT, IdleArmContext, IdleStartGate, Launch,
  LaunchArgs, LaunchContext, LaunchKind, LaunchRefused, LaunchWatch, OptionModel, ReadingLimitsFn, ReattachHold,
  RecordAccountFn, Registry, RemoteLaunch, ResumeStyle, RetryAfter, RunningTurnsFn, ServeProcessSpec, ServeTransport,
  ServeTurn, ServeTurnArgs, ServeTurnResult, SessionContextStateFn, Translate, TransportKind, UsageResolver,
  UsageResolverConstructor, UsageResolverHost,
};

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

/// The Claude account of a session. It names the `backend_kwargs` entry that the Claude lifecycle's pooled launch and
/// the idle-compaction build write with the account's label and config directory, and that the Claude factory reads for
/// the config directory. It also names the session-metadata field that keeps the account label, which the Claude
/// lifecycle and the pool selection read.
pub const CLAUDE_ACCOUNT_FIELD: &str = "claude_account";

/// The lifecycle of a backend type that registered none.
pub struct DefaultLifecycle;

impl BackendLifecycle for DefaultLifecycle {}

impl Default for Registry {
  fn default() -> Registry {
    Registry::new()
  }
}

impl Registry {
  /// An empty registry. The composition root registers each package into it.
  pub fn new() -> Registry {
    Registry {
      current: None,
      page_packages: Vec::new(),
      routers: Vec::new(),
      websocket_routes: crate::registry::Ledger::new("websocket route"),
      services: crate::registry::Ledger::new("service"),
      file_views: crate::registry::Ledger::new("file view"),
      startup_checks: crate::registry::Ledger::new("startup check"),
      config_checks: crate::registry::Ledger::new("config check"),
      config_sections: crate::registry::Ledger::new("config section"),
      config_legacy_keys: crate::registry::Ledger::new("legacy config key"),
      diff_roots: crate::registry::Ledger::new("diff root"),
      template_globals: crate::registry::Ledger::new("template global"),
      home_cards: Vec::new(),
      scheduled_handlers: crate::registry::Ledger::new("scheduled handler"),
      must_scheduled_handlers: crate::registry::Ledger::new("must-be-scheduled handler"),
      metadata_slots: Vec::new(),
      metadata_slot_validators: Vec::new(),
      turn_contributions: crate::registry::Ledger::new("turn contribution"),
      sidebar_contributions: crate::registry::Ledger::new("sidebar contribution"),
      usage_sources: crate::registry::Ledger::new("usage source"),
      usage_attributions: crate::registry::Ledger::new("usage attribution"),
      backend_types: crate::registry::Ledger::new("backend type"),
      option_schemas: crate::registry::Ledger::new("option schema"),
      child_envs: crate::registry::Ledger::new("child env function"),
      reading_limits: crate::registry::Ledger::new("reading limits"),
      backend_reading_limits: Vec::new(),
      usage_resolvers: crate::registry::Ledger::new("usage resolver"),
      account_providers: crate::registry::Ledger::new("account provider"),
      sequence_controllers: crate::registry::Ledger::new("sequence controller"),
      draft_platforms: crate::registry::Ledger::new("draft platform"),
      plan_registry: crate::registry::Ledger::new("plan registry"),
      derived_waiting_items: crate::registry::Ledger::new("derived waiting items reader"),
      host_logins: crate::registry::Ledger::new("host login reader"),
      host_probes: crate::registry::Ledger::new("host probe"),
      host_rows: crate::registry::Ledger::new("host row readers"),
      sudo_requests: crate::registry::Ledger::new("sudo request readers"),
      bound_rounds: crate::registry::Ledger::new("bound round readers"),
      lost_triggers: crate::registry::Ledger::new("lost trigger owner"),
      bound_next_fire: crate::registry::Ledger::new("bound next fire reader"),
      fork_assertions: crate::registry::Ledger::new("fork assertions"),
      taste_hooks: crate::registry::Ledger::new("taste hooks"),
      page_forks: crate::registry::Ledger::new("page forks reader"),
      user_dm: crate::registry::Ledger::new("user dm"),
      owner_dm: crate::registry::Ledger::new("owner dm"),
      worktree_removals: crate::registry::Ledger::new("worktree removal"),
      default_lifecycle: Arc::new(DefaultLifecycle),
      default_lifecycle_name: type_name::<DefaultLifecycle>(),
      pre_recovery_steps: crate::registry::Ledger::new("pre-recovery step"),
      recovery_steps: crate::registry::Ledger::new("recovery step"),
      trigger_step: crate::registry::Ledger::new("trigger step"),
      let_go_steps: crate::registry::Ledger::new("let-go step"),
      feature_context: std::sync::OnceLock::new(),
    }
  }
}
