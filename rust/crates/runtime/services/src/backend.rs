//! Backend runtime contracts and lifecycle registrations.

use std::sync::Arc;

use serde_json::Value;

use crate::hooks::HookTable;
pub use crate::hooks::{
  AGENTS_INSTRUCTIONS_FILE_NAME, AgentBackend, BackendFactory, BackendLifecycle,
  BackendReadingLimitsFn, BackendTraits, BackendTypeRegistration, CLAUDE_ACCOUNT_KWARG,
  CLAUDE_INSTRUCTIONS_FILE_NAME, ChildEnvFn, CompactionOutcome, CompactionRun, CompactionRunFn,
  ContextLimits, ContextStateFn, EXTRA_FLAGS_BACKEND_KWARG, EmitFn, Env, ExitedProbe,
  FallbackDetector, FinalStdoutOutcome, IMPROVE_TOKEN_MIN_SECONDS, IMPROVE_TOKEN_SHORT_EXIT,
  IdleArmContext, IdleStartGate, Launch, LaunchArgs, LaunchContext, LaunchKind, LaunchRefused,
  LaunchWatch, LoginRecord, LookupRequest, LookupStep, OptionModel, ReadingLimitsFn, ReattachHold,
  RecordAccountFn, RecordedRequest, RemoteLaunch, ResumeStyle, RetryAfter, ReviewImageReads,
  RunningTurnsFn, RuntimeHooks, ServeProcessSpec, ServeTransport, ServeTurn, ServeTurnArgs,
  ServeTurnResult, SessionContextStateFn, SideAnswer, SideCommand, SideFork, SideForkRequest,
  SideRefusal, SideUsage, Translate, TransportKind, UsageResolver, UsageResolverConstructor,
  UsageResolverHost, ViewImageReader, WorkerIdleArmContext,
};
pub use crate::member_failure::MemberFailure;
use crate::midturn_delivery::DeliveryState;

/// The translator of a run with live input: each raw event goes through the codec (`DeliveryState::observe`).
pub struct MidturnTranslate(pub Arc<DeliveryState>);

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
      stored_input_hooks: Vec::new(),
      routers: Vec::new(),
      websocket_routes: HookTable::new("websocket route"),
      services: HookTable::new("service"),
      file_views: HookTable::new("file view"),
      startup_checks: HookTable::new("startup check"),
      credential_checks: HookTable::new("credential check"),
      config_notices: HookTable::new("config notice"),
      config_checks: HookTable::new("config check"),
      config_sections: HookTable::new("config section"),
      diff_roots: HookTable::new("diff root"),
      template_globals: HookTable::new("template global"),
      home_cards: Vec::new(),
      scheduled_handlers: HookTable::new("scheduled handler"),
      must_scheduled_handlers: HookTable::new("must-be-scheduled handler"),
      metadata_slots: Vec::new(),
      metadata_slot_validators: Vec::new(),
      turn_contributions: HookTable::new("turn contribution"),
      sidebar_contributions: HookTable::new("sidebar contribution"),
      usage_sources: HookTable::new("usage source"),
      usage_attributions: HookTable::new("usage attribution"),
      api_base_overrides: HookTable::new("api base override"),
      listener_platforms: HookTable::new("listener platform"),
      backend_types: HookTable::new("backend type"),
      option_schemas: HookTable::new("option schema"),
      child_envs: HookTable::new("child env function"),
      reading_limits: HookTable::new("reading limits"),
      backend_reading_limits: Vec::new(),
      usage_resolvers: HookTable::new("usage resolver"),
      account_providers: HookTable::new("account provider"),
      sequence_controllers: HookTable::new("sequence controller"),
      draft_platforms: HookTable::new("draft platform"),
      plan_registry: HookTable::new("plan registry"),
      status_holds: HookTable::new("status holds reader"),
      plan_answer: HookTable::new("plan answer"),
      derived_waiting_items: HookTable::new("derived waiting items reader"),
      login_waiting_items: HookTable::new("login waiting items reader"),
      host_logins: HookTable::new("host login reader"),
      host_probes: HookTable::new("host probe"),
      host_rows: HookTable::new("host row readers"),
      login_waits: HookTable::new("login waits reader"),
      sudo_requests: HookTable::new("sudo request readers"),
      bound_rounds: HookTable::new("bound round readers"),
      lost_triggers: HookTable::new("lost trigger owner"),
      arm_idle: HookTable::new("idle check scheduler"),
      idle_due: HookTable::new("idle check predicate"),
      bound_next_fire: HookTable::new("bound next fire reader"),
      handler_sessions: HookTable::new("handler sessions reader"),
      session_news: HookTable::new("session news reader"),
      bound_tasks: HookTable::new("bound tasks reader"),
      draft_ops: HookTable::new("drafts service"),
      auto_reply_status: HookTable::new("auto-reply status reader"),
      fork_assertions: HookTable::new("fork assertions"),
      page_gate: HookTable::new("page gate"),
      memory_entries: HookTable::new("memory entries reader"),
      held_runs: HookTable::new("held run reader"),
      taste_hooks: HookTable::new("taste hooks"),
      page_forks: HookTable::new("page forks reader"),
      page_answer_close: HookTable::new("page answer close"),
      page_genre: HookTable::new("page genre reader"),
      output_keys: HookTable::new("output keys"),
      user_dm: HookTable::new("user dm"),
      owner_dm: HookTable::new("owner dm"),
      worktree_removals: HookTable::new("worktree removal"),
      run_files_retentions: HookTable::new("run files retention"),
      session_path_removals: HookTable::new("session path removal"),
      default_lifecycle: Arc::new(DefaultLifecycle),
      pre_recovery_steps: HookTable::new("pre-recovery step"),
      recovery_steps: HookTable::new("recovery step"),
      trigger_step: HookTable::new("trigger step"),
      let_go_steps: HookTable::new("let-go step"),
    }
  }
}
