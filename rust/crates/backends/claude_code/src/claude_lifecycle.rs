//! Process placement and account relay lifecycle for Claude CLI backends.

use charliebot_core::logging::AGENTS_LOG_TARGET;
use std::any::Any;
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::slot_reservation::ReservationHandle;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::event_types;
use charliebot_registry::StartupState;
use charliebot_registry::backend::{
  BackendLifecycle, CLAUDE_SESSION_ID_FIELD, EXTRA_FLAGS_BACKEND_KWARG, IdleArmContext, Launch, LaunchContext,
  LaunchKind, LaunchRefused, LaunchWatch, MemberFailure, ReattachHold,
};
use charliebot_store::metadata::{SessionMetadata, ThreadMetadata, UtcDateTime};
use charliebot_store::run_records::RunKind;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};

use super::claude_pool::{self, BoundPool, Exhaustion, PlaceRequest, Placement};
use super::{
  EXCLUDE_DYNAMIC_SECTIONS_FLAG, claude_account_session, claude_accounts, claude_idle_compaction, claude_metadata,
  claude_relay, login_dirs, master_cc_relay, midturn_delivery, out_of_family_served_models,
};

pub struct ClaudeCliLifecycle;

impl ClaudeCliLifecycle {
  fn checked_resume_id(&self, ctx: &LaunchContext) -> anyhow::Result<Option<String>> {
    self.checked_resume_id_for(ctx, &login_dirs::claude_config_dir()?)
  }

  fn checked_resume_id_for(&self, ctx: &LaunchContext, config_dir: &Path) -> anyhow::Result<Option<String>> {
    let session_id = ctx.held_native_id.as_deref().filter(|value| !value.is_empty());
    let Some(session_id) = session_id else {
      return Ok(None);
    };
    // A keyed round keeps its conversation on the improve host, so no local login holds its transcript. The held id
    // resumes there, and the host's `claude --resume` fails the round when the transcript is missing.
    if keyed_round(ctx) {
      return Ok(Some(session_id.to_string()));
    }
    if !claude_accounts::transcript_matches(config_dir, session_id)?.is_empty() {
      return Ok(Some(session_id.to_string()));
    }
    tracing::warn!(
      target: AGENTS_LOG_TARGET,
      session = %ctx.session_meta.lock().expect("launch metadata mutex is not poisoned").id,
      cc_session_id = session_id,
      config_dir = %config_dir.display(),
      "master_cc_resume_transcript_missing"
    );
    Ok(None)
  }

  fn launch(&self, ctx: &LaunchContext, resume_id: Option<String>) -> anyhow::Result<Launch> {
    let backend_kwargs = launch_kwargs(ctx, true)?;
    Ok(Launch { backend_kwargs, resume_id, prompt: None, account_label: None, private: None })
  }
}

/// The launch arguments one Claude process receives: its run kind, the manager turn's flags, and the run id. A manager
/// turn's run id names its read-budget hook entries. A task run's run id names its compaction-context hook, so a task
/// launch without one fails. A relayed process continues the same run.
fn launch_kwargs(ctx: &LaunchContext, first_process: bool) -> anyhow::Result<Map<String, Value>> {
  let mut kwargs = Map::new();
  kwargs.insert("run_kind".to_string(), json!(ctx.run_kind));
  if ctx.kind == LaunchKind::Turn {
    kwargs.insert(
      EXTRA_FLAGS_BACKEND_KWARG.to_string(),
      Value::Array(vec![Value::String(EXCLUDE_DYNAMIC_SECTIONS_FLAG.to_string())]),
    );
    midturn_delivery::insert_launch_kwargs(&mut kwargs, ctx)?;
    if ctx.run_kind == RunKind::ManagerTurn {
      let Some(run_id) = ctx.run_id.as_deref().filter(|value| !value.is_empty()) else {
        anyhow::bail!("manager turn Claude launch requires a CharlieBot run id for the read-budget hook");
      };
      kwargs.insert(event_types::RUN_ID.to_string(), Value::String(run_id.to_string()));
      kwargs.insert("can_delegate".to_string(), Value::Bool(ctx.can_delegate));
    }
  } else if ctx.kind == LaunchKind::Task {
    let Some(run_id) = ctx.run_id.as_deref().filter(|value| !value.is_empty()) else {
      anyhow::bail!("task Claude launch requires a CharlieBot run id for the compaction-context hook");
    };
    kwargs.insert(event_types::RUN_ID.to_string(), Value::String(run_id.to_string()));
    if first_process
      && ctx.held_native_id.is_none()
      && let Some(native_id) = ctx.preassigned_native_id.as_deref()
    {
      kwargs.insert(CLAUDE_SESSION_ID_FIELD.to_string(), Value::String(native_id.to_string()));
    }
  } else {
    anyhow::bail!("unknown launch kind {:?}", ctx.kind);
  }
  Ok(kwargs)
}

impl BackendLifecycle for ClaudeCliLifecycle {
  fn place<'a>(&'a self, ctx: &'a LaunchContext) -> BoxFuture<'a, Result<Launch, LaunchRefused>> {
    Box::pin(async move {
      let resume_id = self.checked_resume_id(ctx).map_err(|error| refused(error, MemberFailure::Other, None))?;
      self.launch(ctx, resume_id).map_err(|error| refused(error, MemberFailure::Other, None))
    })
  }

  fn midturn_launch_kwargs(
    &self,
    meta: &SessionMetadata,
    turn: bool,
    run_kind: RunKind,
    run_id: Option<&str>,
  ) -> anyhow::Result<Map<String, Value>> {
    midturn_delivery::launch_kwargs(meta, turn, run_kind, run_id)
  }

  fn round_notices(&self, option: &BackendOption, events: &[Value]) -> Vec<Value> {
    let served_models = out_of_family_served_models(events, &option.model);
    if served_models.is_empty() {
      return Vec::new();
    }
    vec![json!({
      "type": event_types::MODEL_FALLBACK_NOTICE,
      "backend": option.id,
      event_types::CONFIGURED_MODEL: option.model,
      event_types::SERVED_MODELS: served_models,
    })]
  }

  fn has_round_notices(&self) -> bool {
    true
  }

  fn disarm_idle_compaction(&self, session_id: &str) {
    claude_idle_compaction::IdleCompaction::shared().disarm(session_id);
  }

  fn settle_idle_compaction<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move { claude_idle_compaction::IdleCompaction::shared().settle_for_turn(session_id).await })
  }
}

/// The login a run is placed on, with the relays it has made and the logins it has launched on.
struct PooledLaunch {
  account: charliebot_core::accounts::ClaudeAccount,
  relays: usize,
  /// The logins this run has launched on, `account` among them. A relay never picks one of them again.
  used: HashSet<String>,
  decision: Arc<Mutex<Option<String>>>,
  /// The reservation the run's placement took on `account`. Held until the launch drops, so the login counts the
  /// run until the round ends or the relay replaces the launch. Nothing reads it. Holding it is the point.
  #[allow(dead_code)]
  handle: Arc<ReservationHandle>,
}

/// The cc-claude lifecycle. Its runs are placed through the backend pool that the startup step binds, and its one
/// server-owned account observation state is shared by every run.
pub struct ClaudeCodeLifecycle {
  no_pool: ClaudeCliLifecycle,
  state: Arc<claude_accounts::ClaudeAccountState>,
  pool: BoundPool,
}

impl ClaudeCodeLifecycle {
  pub fn new() -> Self {
    Self::with_state(Arc::new(claude_accounts::ClaudeAccountState::new()))
  }

  pub fn with_state(state: Arc<claude_accounts::ClaudeAccountState>) -> Self {
    Self { no_pool: ClaudeCliLifecycle, state, pool: BoundPool::default() }
  }

  fn launch_args(ctx: &LaunchContext, first_process: bool) -> anyhow::Result<Map<String, Value>> {
    launch_kwargs(ctx, first_process)
  }

  /// The pool the startup step bound. A launch that comes before that step is refused.
  fn bound_pool(&self) -> Result<Arc<BackendPool>, LaunchRefused> {
    claude_pool::bound(&self.pool).map_err(|error| refused(error, MemberFailure::Other, None))
  }

  /// The launch on `placement`'s login. `used` holds the logins the run launched on before this one. That login joins them.
  fn pooled_launch(
    &self,
    ctx: &LaunchContext,
    placement: Placement,
    resume_id: Option<String>,
    prompt: Option<String>,
    relays: usize,
    mut used: HashSet<String>,
  ) -> anyhow::Result<Launch> {
    let Placement { account, handle, .. } = placement;
    let mut backend_kwargs = Self::launch_args(ctx, relays == 0)?;
    backend_kwargs
      .insert("claude_account".to_string(), json!({"label": account.label, "config_dir": account.config_dir}));
    let decision = Arc::new(Mutex::new(None));
    let account_label = account.label.clone();
    used.insert(account_label.clone());
    let private = PooledLaunch { account, relays, used, decision, handle };
    Ok(Launch {
      backend_kwargs,
      resume_id,
      prompt,
      account_label: Some(account_label),
      private: Some(Arc::new(private) as Arc<dyn Any + Send + Sync>),
    })
  }

  async fn pooled_resume_id(&self, ctx: &LaunchContext) -> Result<Option<String>, LaunchRefused> {
    let session_id = ctx.held_native_id.as_deref().filter(|value| !value.is_empty());
    let Some(session_id) = session_id else {
      return Ok(None);
    };
    let _pool_choice = self.state.pool_choice.lock().await;
    let meta = ctx.session_meta.lock().expect("launch metadata mutex is not poisoned").clone();
    let previous_label = claude_metadata::account_of(&meta);
    let current = claude_accounts::account_by_label(&ctx.cfg, previous_label.as_deref())
      .map_err(|error| refused(error, MemberFailure::Other, None))?;
    if let Some(account) = current.as_ref()
      && !claude_accounts::transcript_matches(Path::new(&account.config_dir), session_id)
        .map_err(|error| refused(error, MemberFailure::Other, None))?
        .is_empty()
    {
      return Ok(Some(session_id.to_string()));
    }
    let found = claude_accounts::newest_transcript_copy(&ctx.cfg, session_id)
      .map_err(|error| refused(error, MemberFailure::Other, None))?
      .map(|(account, _path)| account);
    if let Some(found) = found {
      tracing::info!(
        target: AGENTS_LOG_TARGET,
        session = %meta.id,
        cc_session_id = session_id,
        account = found.label.as_str(),
        previous_account = previous_label.as_deref(),
        "master_cc_resume_transcript_found_in_pool"
      );
      if previous_label.as_deref() != Some(found.label.as_str()) {
        claude_metadata::set_account(
          &mut ctx.session_meta.lock().expect("launch metadata mutex is not poisoned"),
          Some(&found.label),
        );
      }
      return Ok(Some(session_id.to_string()));
    }
    tracing::warn!(
      target: AGENTS_LOG_TARGET,
      session = %meta.id,
      cc_session_id = session_id,
      config_dir = current.as_ref().map(|account| account.config_dir.as_str()),
      pool = ?claude_accounts::pool(&ctx.cfg)
        .map_err(|error| refused(error, MemberFailure::Other, None))?
        .iter()
        .map(|account| account.label.as_str())
        .collect::<Vec<_>>(),
      "master_cc_resume_transcript_missing"
    );
    Ok(None)
  }

  fn pooled_state(launch: &Launch) -> Option<&PooledLaunch> {
    launch.private.as_ref()?.downcast_ref::<PooledLaunch>()
  }

  async fn place_task(&self, ctx: &LaunchContext) -> Result<Launch, LaunchRefused> {
    let pool = self.bound_pool()?;
    let keyed = keyed_round(ctx);
    let held = ctx.held_native_id.as_deref().filter(|value| !value.is_empty());
    let now = claude_accounts::now_or(None);
    let run_key = claude_accounts::run_key(ctx);
    // A run that stays on this host resumes the login that holds its transcript. A keyed round keeps its transcript
    // on the improve host, so it picks its login by the ordinary pool choice and resumes the held id there.
    if !keyed && let Some(session_id) = held {
      let holder = claude_accounts::newest_transcript_copy(&ctx.cfg, session_id)
        .map_err(|error| refused(error, MemberFailure::Other, None))?
        .map(|(account, _path)| account);
      let Some(holder) = holder else {
        let labels = claude_accounts::pool(&ctx.cfg)
          .map_err(|error| refused(error, MemberFailure::Other, None))?
          .into_iter()
          .map(|account| account.label)
          .collect::<Vec<_>>();
        return Err(LaunchRefused {
          message: format!(
            "the held conversation {session_id} has no transcript on any pool login ({})",
            labels.join(", ")
          ),
          failure: MemberFailure::Other,
          resets_at: None,
        });
      };
      let slot = claude_pool::login_slot(&ctx.option, &holder.label);
      let handle = claude_pool::reserve(&pool, &ctx.cfg, &slot, &run_key, now)
        .map_err(|error| refused(error, MemberFailure::Other, None))?;
      let placement = Placement { account: holder, handle, skipped: Vec::new() };
      claude_account_session::record_selected_account(ctx, &placement.account.label)
        .await
        .map_err(|error| refused(error, MemberFailure::Other, None))?;
      return self
        .pooled_launch(ctx, placement, Some(session_id.to_string()), None, 0, HashSet::new())
        .map_err(|error| refused(error, MemberFailure::Other, None));
    }
    let request = PlaceRequest::new(&run_key, keyed, now);
    let placement = match claude_pool::place(&pool, &ctx.cfg, &ctx.option, &request)
      .map_err(|error| refused(error, MemberFailure::Other, None))?
    {
      Ok(placement) => placement,
      Err(exhaustion) => {
        return Err(
          exhausted_refusal(&ctx.cfg, exhaustion, keyed, now)
            .map_err(|error| refused(error, MemberFailure::Other, None))?,
        );
      }
    };
    claude_account_session::record_selected_account(ctx, &placement.account.label)
      .await
      .map_err(|error| refused(error, MemberFailure::Other, None))?;
    self
      .pooled_launch(ctx, placement, held.map(str::to_string), None, 0, HashSet::new())
      .map_err(|error| refused(error, MemberFailure::Other, None))
  }

  /// The reservation a process of a pool login holds for a recovered run, or `None` when the process's environment
  /// names no login.
  fn reattached_handle(
    &self,
    cfg: &CharlieBotConfig,
    pid: u32,
    run_id: &str,
  ) -> anyhow::Result<Option<Arc<ReservationHandle>>> {
    let Some(account) = claude_accounts::process_login(cfg, pid)? else {
      return Ok(None);
    };
    let pool = claude_pool::bound(&self.pool)?;
    Ok(Some(claude_pool::reattach(&pool, &account.label, run_id, claude_accounts::now_or(None))))
  }
}

impl Default for ClaudeCodeLifecycle {
  fn default() -> Self {
    Self::new()
  }
}

impl BackendLifecycle for ClaudeCodeLifecycle {
  fn bind_startup(&self, startup: &StartupState) -> anyhow::Result<()> {
    let pool = startup.require::<BackendPool>()?;
    self.pool.set(pool).map_err(|_| anyhow::anyhow!("the Claude backend pool is already bound"))
  }

  fn place<'a>(&'a self, ctx: &'a LaunchContext) -> BoxFuture<'a, Result<Launch, LaunchRefused>> {
    Box::pin(async move {
      if ctx.kind == LaunchKind::Turn {
        let session_id = ctx.session_meta.lock().expect("launch metadata mutex is not poisoned").id.clone();
        claude_idle_compaction::IdleCompaction::shared()
          .settle_for_turn(&session_id)
          .await
          .map_err(|error| refused(error, MemberFailure::Other, None))?;
      }
      if !claude_accounts::is_pooled(&ctx.option, &ctx.cfg) {
        return self.no_pool.place(ctx).await;
      }
      match ctx.kind {
        LaunchKind::Turn => {
          let pool = self.bound_pool()?;
          let resume_id = self.pooled_resume_id(ctx).await?;
          let (context_tokens, last_request_at) =
            (ctx.context_state)().await.map_err(|error| refused(error, MemberFailure::Other, None))?;
          let placement = master_cc_relay::place_turn(
            &self.state,
            &pool,
            ctx,
            resume_id.as_deref(),
            context_tokens,
            last_request_at,
            None,
          )
          .await?;
          let resume_id = if ctx.held_native_id.is_some() { self.pooled_resume_id(ctx).await? } else { resume_id };
          self
            .pooled_launch(ctx, placement, resume_id, None, 0, HashSet::new())
            .map_err(|error| refused(error, MemberFailure::Other, None))
        }
        LaunchKind::Task => self.place_task(ctx).await,
      }
    })
  }

  fn midturn_launch_kwargs(
    &self,
    meta: &SessionMetadata,
    turn: bool,
    run_kind: RunKind,
    run_id: Option<&str>,
  ) -> anyhow::Result<Map<String, Value>> {
    midturn_delivery::launch_kwargs(meta, turn, run_kind, run_id)
  }

  fn arm_idle_compaction<'a>(&'a self, ctx: IdleArmContext<'a>) -> BoxFuture<'a, anyhow::Result<()>> {
    claude_idle_compaction::arm_for_round(ctx)
  }

  fn disarm_idle_compaction(&self, session_id: &str) {
    claude_idle_compaction::IdleCompaction::shared().disarm(session_id);
  }

  fn settle_idle_compaction<'a>(&'a self, session_id: &'a str) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move { claude_idle_compaction::IdleCompaction::shared().settle_for_turn(session_id).await })
  }

  /// The hold the login that a recovered run's process already uses takes for that run, read from the process's
  /// environment. A process whose environment names no pool login is an unknown login: the follow continues without
  /// a hold.
  fn reattach_hold(&self, cfg: &CharlieBotConfig, pid: u32, run_id: &str) -> ReattachHold {
    match self.reattached_handle(cfg, pid, run_id) {
      Ok(Some(handle)) => ReattachHold { private: Some(Arc::new(handle) as Arc<dyn Any + Send + Sync>) },
      Ok(None) => {
        if claude_accounts::pool(cfg).is_ok_and(|pool| !pool.is_empty()) {
          tracing::error!(target: AGENTS_LOG_TARGET, pid, run_id, "claude_reattach_login_unknown");
        }
        ReattachHold::none()
      }
      Err(error) => {
        tracing::error!(target: AGENTS_LOG_TARGET, pid, run_id, error = %error, "claude_reattach_login_unknown");
        ReattachHold::none()
      }
    }
  }

  fn watch(&self, ctx: &LaunchContext, launch: &Launch) -> Option<Box<dyn LaunchWatch>> {
    let pooled = Self::pooled_state(launch)?;
    let pool = claude_pool::bound(&self.pool).expect("a pooled launch exists only after the pool is bound");
    Some(Box::new(claude_relay::RelayWatch::new(
      pooled.account.label.clone(),
      ctx.option.clone(),
      Arc::clone(&ctx.cfg),
      pool,
      Arc::clone(&self.state),
      Arc::clone(&pooled.decision),
      pooled.used.clone(),
      keyed_round(ctx),
    )))
  }

  fn next_launch<'a>(
    &'a self,
    ctx: &'a LaunchContext,
    launch: &'a Launch,
    native_id: Option<&'a str>,
  ) -> BoxFuture<'a, Result<Launch, LaunchRefused>> {
    Box::pin(async move {
      let pooled = Self::pooled_state(launch).ok_or_else(|| LaunchRefused {
        message: "Claude relay launch has no account state".to_string(),
        failure: MemberFailure::Other,
        resets_at: None,
      })?;
      let decision = pooled.decision.lock().expect("Claude relay decision is not poisoned").clone();
      let decision = decision.ok_or_else(|| LaunchRefused {
        message: "Claude relay watch requested a move without a decision".to_string(),
        failure: MemberFailure::Other,
        resets_at: None,
      })?;
      let pool = self.bound_pool()?;
      let now = claude_accounts::now_or(None);
      // A keyed round forwards its login's token once, when it starts, so it cannot relay: its decision ends the round.
      // A lost forwarded token says nothing about the local login it was copied from, so that login is not marked.
      if keyed_round(ctx) {
        let refusal =
          claude_relay::keyed_round_refusal(&pool, &ctx.cfg, &ctx.option, &pooled.account.label, &decision, now)
            .map_err(|error| refused(error, MemberFailure::Other, None))?;
        return Err(claude_relay::lost_login_refusal(&decision, &pooled.account.label, refusal));
      }
      if decision == claude_relay::LOGIN_FAILED {
        master_cc_relay::report_login_failure(&pool, ctx, &ctx.option, &pooled.account)
          .await
          .map_err(|error| refused(error, MemberFailure::Other, None))?;
      }
      if let Some(cap_refusal) =
        claude_relay::relay_cap_refusal(&pool, &ctx.cfg, &ctx.option, pooled.relays, &decision, &pooled.used, now)
          .map_err(|error| refused(error, MemberFailure::Other, None))?
      {
        return Err(claude_relay::lost_login_refusal(&decision, &pooled.account.label, cap_refusal));
      }
      let relays = pooled.relays + 1;
      let placement = master_cc_relay::prepare_relay(
        &pool,
        &self.state,
        ctx,
        &pooled.account,
        native_id,
        &decision,
        &pooled.used,
        relays,
      )
      .await
      .map_err(|refusal| claude_relay::lost_login_refusal(&decision, &pooled.account.label, refusal))?;
      claude_account_session::record_selected_account(ctx, &placement.account.label)
        .await
        .map_err(|error| refused(error, MemberFailure::Other, None))?;
      self
        .pooled_launch(
          ctx,
          placement,
          native_id.map(str::to_string),
          Some(claude_relay::CONTINUATION_PROMPT.to_string()),
          relays,
          pooled.used.clone(),
        )
        .map_err(|error| refused(error, MemberFailure::Other, None))
    })
  }

  fn after_round<'a>(
    &'a self,
    ctx: &'a LaunchContext,
    native_id: Option<&'a str>,
    succeeded: bool,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let has_account =
        claude_metadata::account_of(&ctx.session_meta.lock().expect("launch metadata mutex is not poisoned")).is_some();
      if ctx.kind == LaunchKind::Turn
        && succeeded
        && has_account
        && let Some(session_id) = native_id.filter(|id| !id.is_empty())
      {
        let cfg = Arc::clone(&ctx.cfg);
        let session_id = session_id.to_string();
        tokio::task::spawn_blocking(move || claude_accounts::retire_transcript_copies(&cfg, &session_id, 2)).await??;
      }
      Ok(())
    })
  }

  fn round_notices(&self, option: &BackendOption, events: &[Value]) -> Vec<Value> {
    self.no_pool.round_notices(option, events)
  }

  fn has_round_notices(&self) -> bool {
    true
  }

  fn account_source(&self) -> &'static str {
    "claude_account"
  }

  fn account_label(&self, meta: &SessionMetadata) -> Option<String> {
    claude_metadata::account_of(meta)
  }

  fn record_account_label(&self, meta: &mut SessionMetadata, label: Option<&str>) -> bool {
    if self.account_label(meta).as_deref() == label {
      return false;
    }
    claude_metadata::set_account(meta, label);
    true
  }

  fn thread_native_id(&self, thread: &ThreadMetadata) -> Option<String> {
    claude_metadata::session_id_of(thread)
  }

  fn assign_thread_native_id(&self, thread: &mut ThreadMetadata, native_id: Option<&str>) {
    claude_metadata::set_session_id(thread, native_id);
  }
}

/// Whether the run is a keyed round: its task names an improve host, and the round's login travels to that host.
fn keyed_round(ctx: &LaunchContext) -> bool {
  let meta = ctx.session_meta.lock().expect("launch metadata mutex is not poisoned");
  meta.improve_host().is_some()
}

fn refused(
  error: impl std::fmt::Display,
  failure: MemberFailure,
  resets_at: Option<charliebot_store::metadata::UtcDateTime>,
) -> LaunchRefused {
  LaunchRefused { message: error.to_string(), failure, resets_at }
}

/// The refusal a task's placement ends with when no login of its option is selectable. A keyed round whose logins lack
/// token life states that life: a spent quota keeps its quota failure beside it, and any other refusal becomes a token
/// shortage.
fn exhausted_refusal(
  cfg: &CharlieBotConfig,
  exhaustion: Exhaustion,
  keyed: bool,
  now: UtcDateTime,
) -> anyhow::Result<LaunchRefused> {
  let short = if keyed { claude_accounts::short_token_logins(cfg, Some(now))? } else { Vec::new() };
  if short.is_empty() {
    return Ok(LaunchRefused {
      message: exhaustion.message,
      failure: exhaustion.failure,
      resets_at: exhaustion.recovers_at,
    });
  }
  if exhaustion.failure == MemberFailure::Quota {
    return Ok(LaunchRefused {
      message: claude_relay::keyed_pool_exhausted_message(&exhaustion.message, &short, now),
      failure: MemberFailure::Quota,
      resets_at: exhaustion.recovers_at,
    });
  }
  Ok(LaunchRefused {
    message: claude_relay::token_short_message(&short, now),
    failure: MemberFailure::TokenShort,
    resets_at: None,
  })
}

#[cfg(test)]
mod tests {
  mod account_session_tests {
    include!("claude_lifecycle/account_session_tests.rs");
  }

  mod relay_regressions {
    include!("claude_lifecycle/relay_regressions.rs");
  }

  use std::fs;
  use std::path::PathBuf;
  use std::sync::Arc;

  use charliebot_agents::quota_ledger::DEFAULT_COOLDOWN;
  use charliebot_registry::backend::{ContextStateFn, EmitFn, LaunchArgs, RecordAccountFn, RunningTurnsFn};
  use charliebot_store::metadata::{TaskApprover, TaskProfile, TaskSpec, UtcDateTime};
  use charliebot_store::run_records::RunKind;
  use serde_json::json;

  use super::*;
  use crate::account_provider::account_bucket;
  use crate::claude_pool::{self, Placement};
  use crate::test_support::{PoolFixture, accounts_yaml, pool_fixture};
  use crate::{ClaudeCodeBackend, event_types, turn_contribution};
  use charliebot_agents::slot_selector::SelectionContext;

  fn disabled_cgroup() -> charliebot_agents::transport::cgroup::SessionCgroupConfig {
    charliebot_agents::transport::cgroup::SessionCgroupConfig::disabled()
  }

  /// The owners of a Claude home whose logins are `accounts`, over the `fable` option.
  fn owners(home: &Path, accounts: &[(&str, &Path)]) -> PoolFixture {
    pool_fixture(home, &crate::test_support::claude_config(accounts)).unwrap()
  }

  /// The lifecycle over the fixture's observation state, bound to its pool the way the startup step binds it.
  fn bound(fixture: &PoolFixture) -> ClaudeCodeLifecycle {
    let lifecycle = ClaudeCodeLifecycle::with_state(Arc::clone(&fixture.state));
    lifecycle.bind_startup(&fixture.startup).unwrap();
    lifecycle
  }

  /// The placement of `account` for `ctx`: the login with the reservation a placement takes on it.
  fn placed(
    fixture: &PoolFixture,
    ctx: &LaunchContext,
    account: charliebot_core::accounts::ClaudeAccount,
  ) -> Placement {
    let slot = claude_pool::login_slot(&ctx.option, &account.label);
    let handle = claude_pool::reserve(&fixture.pool, &fixture.cfg, &slot, "placed-run", UtcDateTime::now()).unwrap();
    Placement { account, handle, skipped: Vec::new() }
  }

  /// The option of the fixture's first backend option.
  fn option_of(fixture: &PoolFixture) -> BackendOption {
    fixture.cfg.backends.options[0].clone()
  }

  /// Observes a rate-limit event for `label` and holds the login out as that event's rejection does, in the pool's ledger.
  fn reject(fixture: &PoolFixture, label: &str, info: &Value) {
    let now = UtcDateTime::now();
    claude_accounts::observe_rate_limit(&fixture.state, label, info, Some(now));
    let option = option_of(fixture);
    if let Some(rejection) = claude_accounts::rejection_of(info, Some(&option.model)) {
      claude_pool::record_rejection(&fixture.pool, &fixture.cfg, &option, label, &rejection, "rejected", now).unwrap();
    }
  }

  /// The five-hour share that the live reservations hold on `label`, as the pool's reservation table reads it now.
  fn reserved_share(fixture: &PoolFixture, label: &str) -> f64 {
    fixture
      .pool
      .reservations()
      .reserved_headroom(&account_bucket(label, claude_accounts::ALL_MODELS), UtcDateTime::now())
  }

  #[test]
  fn a_recovered_claude_run_reattaches_its_reservation_to_its_login() {
    let root = tempfile::tempdir().unwrap();
    let account_dir = root.path().join("account");
    account_credentials(&account_dir);
    let fixture = owners(&root.path().join("home"), &[("current", &account_dir)]);
    let now = UtcDateTime::parse("2026-12-04T03:00:00Z").unwrap();

    let hold = claude_pool::reattach(&fixture.pool, "current", "recovered-run", now);

    assert_eq!(
      fixture.pool.reservations().reserved_headroom(&account_bucket("current", claude_accounts::ALL_MODELS), now),
      charliebot_agents::slot_reservation::RESERVED_HEADROOM_PER_RUN
    );
    drop(hold);
    assert_eq!(reserved_share(&fixture, "current"), 0.0);
  }

  /// Holds `label` out of every model for a refused authentication at `now`, in the pool's ledger.
  fn refuse_auth(fixture: &PoolFixture, label: &str, now: UtcDateTime) {
    claude_pool::record_auth_failure(&fixture.pool, &fixture.cfg, &option_of(fixture), label, now).unwrap();
  }

  fn account_credentials(path: &Path) {
    fs::create_dir_all(path).unwrap();
    fs::write(path.join(login_dirs::CREDENTIALS_FILE), r#"{"claudeAiOauth":{"accessToken":"synthetic"}}"#).unwrap();
  }

  fn context(
    cfg: Arc<CharlieBotConfig>,
    kind: LaunchKind,
    account_label: Option<&str>,
    held_native_id: Option<&str>,
    running_turns: Option<RunningTurnsFn>,
  ) -> LaunchContext {
    let option = cfg.backends.options[0].clone();
    let mut metadata = SessionMetadata::new("session", "Session", TaskProfile::Manager);
    claude_metadata::set_account(&mut metadata, account_label);
    let emit: EmitFn = Arc::new(|_| Box::pin(async { Ok(()) }));
    let session_meta = Arc::new(Mutex::new(metadata));
    let record_account: RecordAccountFn = Arc::new(|_| Box::pin(async { Ok(()) }));
    let context_state: ContextStateFn = Arc::new(|| Box::pin(async { Ok((None, None)) }));
    LaunchContext {
      cfg,
      option,
      session_meta,
      kind,
      run_kind: match kind {
        LaunchKind::Turn => RunKind::ManagerTurn,
        LaunchKind::Task => RunKind::Work,
      },
      cwd: PathBuf::from("/synthetic/cwd"),
      base_env: Arc::new(charliebot_registry::backend::Env::new()),
      held_native_id: held_native_id.map(str::to_string),
      preassigned_native_id: Some("task-session".to_string()),
      emit,
      record_account,
      context_state,
      running_turns,
      run_id: Some("11111111-2222-3333-4444-555555555555".to_string()),
      can_delegate: false,
    }
  }

  #[tokio::test]
  async fn placement_adopts_a_split_newest_transcript_before_account_selection() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let account_a = root.path().join("account-a");
    let account_b = root.path().join("account-b");
    account_credentials(&account_a);
    account_credentials(&account_b);
    let fixture = owners(&home, &[("a", &account_a), ("b", &account_b)]);
    let cfg = Arc::clone(&fixture.cfg);
    let transcript_a = account_a.join("projects/cwd/session-id.jsonl");
    let transcript_b = account_b.join("projects/cwd/session-id.jsonl");
    fs::create_dir_all(transcript_a.parent().unwrap()).unwrap();
    fs::write(&transcript_a, "old lineage row\n").unwrap();
    fs::create_dir_all(transcript_b.parent().unwrap()).unwrap();
    fs::write(&transcript_b, "new fork row\n").unwrap();
    let last_request = charliebot_store::metadata::UtcDateTime::now();
    let running_turns: RunningTurnsFn = Arc::new(Vec::new);
    let mut ctx = context(cfg, LaunchKind::Turn, Some("a"), Some("session-id"), Some(running_turns));
    ctx.context_state = Arc::new(move || Box::pin(async move { Ok((None, Some(last_request))) }));
    let lifecycle = bound(&fixture);
    let launch = lifecycle.place(&ctx).await.unwrap();
    assert_eq!(launch.account_label.as_deref(), Some("b"));
    assert_eq!(claude_metadata::account_of(&ctx.session_meta.lock().unwrap()).as_deref(), Some("b"));
  }

  fn write_copy(path: &Path, text: &str, modified: std::time::SystemTime) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
    fs::File::options().write(true).open(path).unwrap().set_modified(modified).unwrap();
  }

  /// Pool order names login "a" first, and its copy is the older one. Login "b" holds the newer copy.
  fn split_copies(root: &Path) -> (PoolFixture, PathBuf, PathBuf) {
    let account_a = root.join("account-a");
    let account_b = root.join("account-b");
    account_credentials(&account_a);
    account_credentials(&account_b);
    let fixture = owners(&root.join("home"), &[("a", &account_a), ("b", &account_b)]);
    let older = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
    let newer = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    write_copy(&account_a.join("projects/cwd/session-id.jsonl"), "old lineage row\n", older);
    write_copy(&account_b.join("projects/cwd/session-id.jsonl"), "new fork row\n", newer);
    (fixture, account_a, account_b)
  }

  /// A held task resumes on the login whose copy is newest, not on the first login in pool order that holds a copy.
  #[tokio::test]
  async fn a_held_task_resumes_on_the_login_with_the_newest_copy() {
    let root = tempfile::tempdir().unwrap();
    let (fixture, _account_a, _account_b) = split_copies(root.path());
    let cfg = Arc::clone(&fixture.cfg);
    let ctx = context(cfg, LaunchKind::Task, None, Some("session-id"), None);
    let launch = bound(&fixture).place(&ctx).await.unwrap();
    assert_eq!(launch.account_label.as_deref(), Some("b"));
  }

  /// The turn resume's holder lookup takes the newest copy too, and records that login on the session.
  #[tokio::test]
  async fn the_resume_fallback_takes_the_login_with_the_newest_copy() {
    let root = tempfile::tempdir().unwrap();
    let (fixture, _account_a, _account_b) = split_copies(root.path());
    let cfg = Arc::clone(&fixture.cfg);
    let ctx = context(cfg, LaunchKind::Turn, None, Some("session-id"), None);
    let resume = bound(&fixture).pooled_resume_id(&ctx).await.unwrap();
    assert_eq!(resume.as_deref(), Some("session-id"));
    assert_eq!(claude_metadata::account_of(&ctx.session_meta.lock().unwrap()).as_deref(), Some("b"));
  }

  /// A relay copies the transcript and keeps its modification time. When the destination login then appends to its
  /// copy, that copy is the newest, and the next resume reads it.
  #[tokio::test]
  async fn a_relayed_copy_that_the_destination_appends_to_is_the_one_resumed() {
    use std::io::Write;
    let root = tempfile::tempdir().unwrap();
    let account_a = root.path().join("account-a");
    let account_b = root.path().join("account-b");
    account_credentials(&account_a);
    account_credentials(&account_b);
    let fixture = owners(&root.path().join("home"), &[("a", &account_a), ("b", &account_b)]);
    let cfg = Arc::clone(&fixture.cfg);
    let older = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
    write_copy(&account_a.join("projects/cwd/session-id.jsonl"), "first row\n", older);
    claude_accounts::move_transcript("session-id", &account_a, &account_b).unwrap();
    fs::OpenOptions::new()
      .append(true)
      .open(account_b.join("projects/cwd/session-id.jsonl"))
      .unwrap()
      .write_all(b"second row\n")
      .unwrap();
    let ctx = context(cfg, LaunchKind::Task, None, Some("session-id"), None);
    let launch = bound(&fixture).place(&ctx).await.unwrap();
    assert_eq!(launch.account_label.as_deref(), Some("b"));
  }

  #[test]
  fn cli_variants_and_unpooled_cc_claude_reuse_transcript_checked_flag_launches() {
    // The cc-anthropic-compatible and cc-openai-compatible registrations share ClaudeCliLifecycle.
    let root = tempfile::tempdir().unwrap();
    let fixture = owners(&root.path().join("home"), &[]);
    let cfg = Arc::clone(&fixture.cfg);
    let cc_session_id = "synthetic-cc-session";
    let ctx = context(cfg.clone(), LaunchKind::Turn, None, Some(cc_session_id), Some(Arc::new(Vec::new)));
    let config_dir = root.path().join("claude-default");
    let cli = ClaudeCliLifecycle;
    let claude = bound(&fixture);
    let missing = cli.checked_resume_id_for(&ctx, &config_dir).unwrap();
    let missing_launch = cli.launch(&ctx, missing).unwrap();
    assert_eq!(missing_launch.resume_id, None);
    let cc_missing = claude.no_pool.checked_resume_id_for(&ctx, &config_dir).unwrap();
    let cc_missing_launch = claude.no_pool.launch(&ctx, cc_missing).unwrap();
    assert_eq!(cc_missing_launch.resume_id, None);

    let transcript = config_dir.join("projects/synthetic-project").join(format!("{cc_session_id}.jsonl"));
    fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    fs::write(&transcript, "synthetic transcript\n").unwrap();
    let present = cli.checked_resume_id_for(&ctx, &config_dir).unwrap();
    assert_eq!(present.as_deref(), Some(cc_session_id));
    let cli_launch = cli.launch(&ctx, present.clone()).unwrap();

    let cc_resume = claude.no_pool.checked_resume_id_for(&ctx, &config_dir).unwrap();
    assert_eq!(cc_resume.as_deref(), Some(cc_session_id));
    let claude_launch = claude.no_pool.launch(&ctx, cc_resume).unwrap();
    let expected = json!({
      "extra_flags": [EXCLUDE_DYNAMIC_SECTIONS_FLAG],
      "run_kind": "manager_turn",
      "midturn_delivery": true,
      "midturn_run_id": "11111111-2222-3333-4444-555555555555",
      "run_id": "11111111-2222-3333-4444-555555555555",
      "can_delegate": false,
    });

    let fresh_ctx = context(cfg, LaunchKind::Turn, None, None, Some(Arc::new(Vec::new)));
    let fresh = cli.checked_resume_id_for(&fresh_ctx, &config_dir).unwrap();
    let fresh_launch = cli.launch(&fresh_ctx, fresh).unwrap();
    for launch in [&missing_launch, &cc_missing_launch, &cli_launch, &fresh_launch, &claude_launch] {
      assert_eq!(json!(launch.backend_kwargs), expected);
      assert_eq!(launch.account_label, None);
    }
    assert_eq!(cli_launch.resume_id.as_deref(), Some(cc_session_id));
    assert_eq!(claude_launch.resume_id.as_deref(), Some(cc_session_id));
    assert!(claude.watch(&ctx, &claude_launch).is_none());
  }

  #[tokio::test]
  async fn pooled_tasks_carry_no_running_turn_callback() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let account_dir = root.path().join("account");
    account_credentials(&account_dir);
    let fixture = owners(&home, &[("a", &account_dir)]);
    let cfg = Arc::clone(&fixture.cfg);
    let ctx = context(cfg, LaunchKind::Task, None, None, None);
    let launch = bound(&fixture).place(&ctx).await.unwrap();
    assert!(ctx.running_turns.is_none());
    assert_eq!(launch.backend_kwargs["claude_session_id"], "task-session");
    assert_eq!(launch.account_label.as_deref(), Some("a"));
  }

  /// A task context keyed to an improve host, so its launch picks a login with enough access-token life.
  fn keyed_task_context(cfg: Arc<CharlieBotConfig>) -> LaunchContext {
    let ctx = context(cfg, LaunchKind::Task, None, None, None);
    ctx.session_meta.lock().unwrap().task = Some(TaskSpec {
      goal: String::new(),
      repo_path: None,
      base_branch: None,
      task_type: None,
      keep_worktree: false,
      cold_read: None,
      approver: TaskApprover::User,
      improve_host: Some("remote-test-host".to_string()),
    });
    ctx
  }

  /// Credentials whose access token expires at `expires_at_ms`, in the milliseconds the Claude CLI writes.
  fn token_credentials(path: &Path, expires_at_ms: i64) {
    fs::create_dir_all(path).unwrap();
    fs::write(
      path.join(login_dirs::CREDENTIALS_FILE),
      json!({"claudeAiOauth": {"accessToken": "synthetic", "expiresAt": expires_at_ms}}).to_string(),
    )
    .unwrap();
  }

  /// A rate-limit event that rejects a login's whole window until `resets_at`, in unix seconds.
  fn rejection(resets_at: i64) -> Value {
    json!({
      "unifiedWindows": {"five_hour": {"utilization": 1.0}},
      "status": "rejected",
      "resetsAt": resets_at as f64
    })
  }

  /// The `HH:MM` UTC clock of a unix time, as a refusal states a time.
  fn clock_of(unix_seconds: i64) -> String {
    let at = time::OffsetDateTime::from_unix_timestamp(unix_seconds).unwrap();
    format!("{:02}:{:02}", at.hour(), at.minute())
  }

  #[tokio::test]
  async fn a_keyed_task_with_only_short_logins_is_refused_as_token_short() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let short_a = root.path().join("short-a");
    let short_b = root.path().join("short-b");
    let expires_at = UtcDateTime::now().into_inner().unix_timestamp();
    token_credentials(&short_a, expires_at * 1000);
    token_credentials(&short_b, expires_at * 1000);
    let fixture = owners(&home, &[("short-a", &short_a), ("short-b", &short_b)]);
    let cfg = Arc::clone(&fixture.cfg);

    let refusal = match bound(&fixture).place(&keyed_task_context(cfg)).await {
      Err(refusal) => refusal,
      Ok(_) => panic!("the task started without a login that has enough token life"),
    };

    assert_eq!(refusal.failure, MemberFailure::TokenShort);
    assert!(refusal.failure.availability_reason().is_none(), "a token shortage records no member out");
    assert!(refusal.message.contains("no login of the pool has"), "the refusal does not name the token-life condition");
    assert!(
      fixture
        .pool
        .ledger()
        .active(
          &charliebot_core::slot::QuotaBucketKey::Option { option_id: option_of(&fixture).id },
          UtcDateTime::now()
        )
        .unwrap()
        .is_none(),
      "short token life leaves the option out of the ledger"
    );
    for label in ["short-a", "short-b"] {
      assert!(refusal.message.contains(label), "the refusal does not name the excluded login {label}");
      assert!(
        fixture
          .pool
          .ledger()
          .active(&account_bucket(label, claude_accounts::ALL_MODELS), UtcDateTime::now())
          .unwrap()
          .is_none(),
        "short token life leaves {label} out of the ledger"
      );
    }
    assert!(refusal.message.contains(&clock_of(expires_at)), "the refusal does not state the token's expiry");
    assert!(!refusal.message.contains("quota"), "a refusal without a spent quota names no quota reset");
  }

  #[tokio::test]
  async fn a_keyed_task_held_out_by_short_logins_and_a_spent_quota_names_both_causes() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let short_a = root.path().join("short-a");
    let short_b = root.path().join("short-b");
    let quota = root.path().join("quota");
    let now = UtcDateTime::now().into_inner().unix_timestamp();
    // Each short login's token lives one hour, short of the round's four.
    let short_expiry = now + 3600;
    token_credentials(&short_a, short_expiry * 1000);
    token_credentials(&short_b, short_expiry * 1000);
    long_lived_credentials(&quota);
    let fixture = owners(&home, &[("short-a", &short_a), ("short-b", &short_b), ("quota", &quota)]);
    let cfg = Arc::clone(&fixture.cfg);
    // The quota login is out until two hours from now. Short-b is also out until three hours from now, but token life
    // excludes it, so its quota reset must not reach the refusal.
    let quota_reset = now + 7200;
    let short_b_reset = now + 10800;
    reject(&fixture, "quota", &rejection(quota_reset));
    reject(&fixture, "short-b", &rejection(short_b_reset));
    let lifecycle = bound(&fixture);

    let refusal = match lifecycle.place(&keyed_task_context(cfg)).await {
      Err(refusal) => refusal,
      Ok(_) => panic!("the task started without a login that has enough token life"),
    };

    assert_eq!(refusal.failure, MemberFailure::Quota);
    assert_eq!(refusal.resets_at.map(|at| at.into_inner().unix_timestamp()), Some(quota_reset));
    assert!(refusal.failure.fails_over(), "the pool moves the round to its next member");
    assert!(refusal.message.contains("short-a") && refusal.message.contains("short-b"), "{}", refusal.message);
    assert!(refusal.message.contains("access-token life"), "the refusal does not name token life: {}", refusal.message);
    assert!(refusal.message.contains(&clock_of(short_expiry)), "the refusal does not state the token's expiry");
    assert!(refusal.message.contains(&clock_of(quota_reset)), "the refusal does not state the quota reset");
    assert!(
      !refusal.message.contains(&clock_of(short_b_reset)),
      "a login excluded for token life states a quota reset: {}",
      refusal.message
    );
  }

  #[tokio::test]
  async fn a_keyed_task_with_only_short_logins_stays_token_short_when_a_short_login_also_hit_quota() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let short_a = root.path().join("short-a");
    let short_b = root.path().join("short-b");
    let now = UtcDateTime::now().into_inner().unix_timestamp();
    let short_expiry = now + 3600;
    token_credentials(&short_a, short_expiry * 1000);
    token_credentials(&short_b, short_expiry * 1000);
    let fixture = owners(&home, &[("short-a", &short_a), ("short-b", &short_b)]);
    let cfg = Arc::clone(&fixture.cfg);
    let short_a_reset = now + 7200;
    reject(&fixture, "short-a", &rejection(short_a_reset));
    let lifecycle = bound(&fixture);

    let refusal = match lifecycle.place(&keyed_task_context(cfg)).await {
      Err(refusal) => refusal,
      Ok(_) => panic!("the task started without a login that has enough token life"),
    };

    assert_eq!(refusal.failure, MemberFailure::TokenShort);
    assert_eq!(refusal.resets_at, None);
    assert!(!refusal.message.contains("quota"), "token life alone excluded every login: {}", refusal.message);
    assert!(!refusal.message.contains(&clock_of(short_a_reset)), "{}", refusal.message);
  }

  #[tokio::test]
  async fn a_keyed_task_held_out_by_a_spent_quota_alone_names_no_token_life() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let account = root.path().join("account");
    long_lived_credentials(&account);
    let fixture = owners(&home, &[("only", &account)]);
    let cfg = Arc::clone(&fixture.cfg);
    let now = UtcDateTime::now().into_inner().unix_timestamp();
    reject(&fixture, "only", &rejection(now + 7200));
    let lifecycle = bound(&fixture);

    let refusal = match lifecycle.place(&keyed_task_context(cfg)).await {
      Err(refusal) => refusal,
      Ok(_) => panic!("the task started on a login that a quota rejection holds out"),
    };

    assert_eq!(refusal.failure, MemberFailure::Quota);
    assert_eq!(refusal.resets_at.map(|at| at.into_inner().unix_timestamp()), Some(now + 7200));
    assert!(refusal.message.contains(&clock_of(now + 7200)), "the refusal does not state the quota reset");
    assert!(!refusal.message.contains("access-token life"), "no login is short, so token life is not named");
  }

  /// Credentials whose access token lives longer than a keyed round needs.
  fn long_lived_credentials(path: &Path) {
    fs::create_dir_all(path).unwrap();
    let expires_at_ms = (UtcDateTime::now().into_inner().unix_timestamp() + 86_400) * 1000;
    fs::write(
      path.join(login_dirs::CREDENTIALS_FILE),
      json!({"claudeAiOauth": {"accessToken": "synthetic", "expiresAt": expires_at_ms}}).to_string(),
    )
    .unwrap();
  }

  #[tokio::test]
  async fn a_keyed_task_keeps_its_held_conversation_on_the_pooled_path() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let account_a = root.path().join("account-a");
    let account_b = root.path().join("account-b");
    long_lived_credentials(&account_a);
    long_lived_credentials(&account_b);
    let fixture = owners(&home, &[("a", &account_a), ("b", &account_b)]);
    let cfg = Arc::clone(&fixture.cfg);
    let held = "held-conversation";

    // An unkeyed run searches the local logins for the transcript, finds none, and refuses the task.
    let unkeyed = context(cfg.clone(), LaunchKind::Task, None, Some(held), None);
    let refusal = match bound(&fixture).place(&unkeyed).await {
      Err(refusal) => refusal,
      Ok(_) => panic!("the unkeyed task resumed a conversation that no local login holds"),
    };
    assert!(refusal.message.contains("has no transcript on any pool login"), "{}", refusal.message);

    // A keyed run keeps the id: its transcript is on the improve host, and the run forwards a chosen login's token.
    let keyed = context(cfg, LaunchKind::Task, None, Some(held), None);
    keyed.session_meta.lock().unwrap().task = Some(TaskSpec {
      goal: String::new(),
      repo_path: None,
      base_branch: None,
      task_type: None,
      keep_worktree: false,
      cold_read: None,
      approver: TaskApprover::User,
      improve_host: Some("remote-test-host".to_string()),
    });
    let launch = bound(&fixture).place(&keyed).await.unwrap();
    assert_eq!(launch.resume_id.as_deref(), Some(held));
    assert!(launch.account_label.is_some(), "the keyed task picks its login by the ordinary pool choice");
  }

  /// A keyed round's login counts the round's handle, a concurrent pick sees it, and the handle ends with the round.
  #[tokio::test]
  async fn a_keyed_rounds_login_counts_a_handle_that_concurrent_picks_see() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let account_a = root.path().join("account-a");
    let account_b = root.path().join("account-b");
    long_lived_credentials(&account_a);
    long_lived_credentials(&account_b);
    let fixture = owners(&home, &[("a", &account_a), ("b", &account_b)]);
    let now = UtcDateTime::now();
    for label in ["a", "b"] {
      claude_accounts::observe_rate_limit(
        &fixture.state,
        label,
        &json!({"unifiedWindows": {"five_hour": {"utilization": 0.20}}}),
        Some(now),
      );
    }
    let cfg = Arc::clone(&fixture.cfg);
    let lifecycle = bound(&fixture);
    let mut keyed = context(cfg.clone(), LaunchKind::Task, None, None, None);
    keyed.session_meta.lock().unwrap().task = Some(TaskSpec {
      goal: String::new(),
      repo_path: None,
      base_branch: None,
      task_type: None,
      keep_worktree: false,
      cold_read: None,
      approver: TaskApprover::User,
      improve_host: Some("remote-test-host".to_string()),
    });
    keyed.run_id = Some("keyed-run".to_string());

    let launch = lifecycle.place(&keyed).await.unwrap();
    assert_eq!(launch.account_label.as_deref(), Some("a"));
    assert!(reserved_share(&fixture, "a") > 0.0, "the keyed round's login holds its handle");

    // A concurrent pick sees the handle: "b"'s unreserved headroom outranks "a"'s, where the tie band would have
    // kept the pool order on "a".
    let mut plain = context(cfg, LaunchKind::Task, None, None, None);
    plain.run_id = Some("plain-run".to_string());
    let plain_launch = lifecycle.place(&plain).await.unwrap();
    assert_eq!(plain_launch.account_label.as_deref(), Some("b"));

    drop((launch, plain_launch));
    assert_eq!(reserved_share(&fixture, "a"), 0.0, "the handle ends with the round");
  }

  /// A task that returns to the login holding its transcript registers a handle there.
  #[tokio::test]
  async fn a_task_returning_to_its_transcript_holder_holds_a_handle() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let account_a = root.path().join("account-a");
    let account_b = root.path().join("account-b");
    account_credentials(&account_a);
    account_credentials(&account_b);
    let fixture = owners(&home, &[("a", &account_a), ("b", &account_b)]);
    let cfg = Arc::clone(&fixture.cfg);
    let lifecycle = bound(&fixture);
    let transcript = account_a.join("projects/cwd/held-session.jsonl");
    fs::create_dir_all(transcript.parent().unwrap()).unwrap();
    fs::write(&transcript, "held transcript\n").unwrap();

    let ctx = context(cfg, LaunchKind::Task, None, Some("held-session"), None);
    let launch = lifecycle.place(&ctx).await.unwrap();
    assert_eq!(launch.account_label.as_deref(), Some("a"));
    assert!(reserved_share(&fixture, "a") > 0.0, "the task holds a handle on the transcript holder");
  }

  #[test]
  fn a_keyed_run_keeps_its_held_conversation_on_the_plain_path() {
    let root = tempfile::tempdir().unwrap();
    let fixture = owners(&root.path().join("home"), &[]);
    let cfg = Arc::clone(&fixture.cfg);
    let config_dir = root.path().join("claude-default");
    let held = "held-conversation";
    let ctx = context(cfg, LaunchKind::Task, None, Some(held), None);

    // An unkeyed run drops the id that no local login holds, and logs `master_cc_resume_transcript_missing`.
    assert_eq!(ClaudeCliLifecycle.checked_resume_id_for(&ctx, &config_dir).unwrap(), None);

    // A keyed run keeps the id: its transcript is on the improve host, so no local search decides.
    ctx.session_meta.lock().unwrap().task = Some(TaskSpec {
      goal: String::new(),
      repo_path: None,
      base_branch: None,
      task_type: None,
      keep_worktree: false,
      cold_read: None,
      approver: TaskApprover::User,
      improve_host: Some("remote-test-host".to_string()),
    });
    assert_eq!(ClaudeCliLifecycle.checked_resume_id_for(&ctx, &config_dir).unwrap().as_deref(), Some(held));
  }

  /// A pool of the login a round starts on, `current`, and a login `fresh` with no reading yet.
  fn current_and_fresh(root: &Path) -> (PoolFixture, PathBuf) {
    let current = root.join("current");
    let fresh = root.join("fresh");
    account_credentials(&current);
    account_credentials(&fresh);
    (owners(&root.join("home"), &[("current", &current), ("fresh", &fresh)]), current)
  }

  /// A fixture whose priority pool `cheap` holds two Claude members, `claude-haiku` then `claude-sonnet`, over `accounts`.
  fn cheap_owners(home: &Path, accounts: &[(&str, &Path)]) -> PoolFixture {
    let options = "backends:\n  options:\n    - id: claude-haiku\n      label: Haiku\n      type: cc-claude\n      model: claude-haiku-5-5\n      billing: subscription\n    - id: claude-sonnet\n      label: Sonnet\n      type: cc-claude\n      model: claude-sonnet-5-5\n      billing: subscription\n  pools:\n    - {id: cheap, label: Cheap, rule: priority, members: [claude-haiku, claude-sonnet]}\n";
    pool_fixture(home, &format!("{options}{}", accounts_yaml(accounts))).unwrap()
  }

  /// The launch of the pool's `current` login from a task context, keyed to an improve host when `keyed` is set.
  fn current_launch(
    lifecycle: &ClaudeCodeLifecycle,
    fixture: &PoolFixture,
    current: &Path,
    keyed: bool,
  ) -> (LaunchContext, Launch) {
    let ctx = context(Arc::clone(&fixture.cfg), LaunchKind::Task, None, None, None);
    if keyed {
      ctx.session_meta.lock().unwrap().task = Some(TaskSpec {
        goal: String::new(),
        repo_path: None,
        base_branch: None,
        task_type: None,
        keep_worktree: false,
        cold_read: None,
        approver: TaskApprover::User,
        improve_host: Some("remote-test-host".to_string()),
      });
    }
    let account = charliebot_core::accounts::ClaudeAccount {
      label: "current".to_string(),
      config_dir: current.display().to_string(),
    };
    let launch = lifecycle.pooled_launch(&ctx, placed(fixture, &ctx, account), None, None, 0, HashSet::new()).unwrap();
    (ctx, launch)
  }

  /// A rate-limit event for the round's login: a window at `utilization`, resetting in 2030.
  fn rate_limit(status: &str, utilization: f64) -> Value {
    let reset = UtcDateTime::parse("2030-01-01T00:00:00Z").unwrap().into_inner().unix_timestamp() as f64;
    json!({
      "type": "rate_limit_event",
      "rate_limit_info": {
        "status": status,
        "resetsAt": reset,
        "unifiedWindows": {"five_hour": {"utilization": utilization}}
      }
    })
  }

  fn tool_result() -> Value {
    json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t", "content": "ok"}]}})
  }

  fn lost_login() -> Value {
    json!({
      "type": "assistant",
      "message": {"model": "<synthetic>", "content": [{"type": "text", "text": "Failed to authenticate"}]},
      "error": "authentication_failed",
      "is_api_error_message": true,
      "api_error_status": 401
    })
  }

  fn clean_result() -> Value {
    json!({"type": "result", "subtype": "success", "is_error": false, "result": "done"})
  }

  /// After a run ends cleanly on a login that rejected a request, the pool's next real pick skips that login: its
  /// headroom is zero until the reset. The run ends with no refusal, so no member is recorded out.
  #[tokio::test]
  async fn a_new_pick_after_a_clean_end_skips_the_login_that_rejected() {
    let root = tempfile::tempdir().unwrap();
    let (fixture, _current) = current_and_fresh(root.path());
    let lifecycle = bound(&fixture);
    let cfg = Arc::clone(&fixture.cfg);
    let first = context(cfg.clone(), LaunchKind::Task, None, None, None);
    let launch = lifecycle.place(&first).await.unwrap();
    assert_eq!(launch.account_label.as_deref(), Some("current"));
    assert_eq!(claude_metadata::account_of(&first.session_meta.lock().unwrap()).as_deref(), Some("current"));

    let mut watch = lifecycle.watch(&first, &launch).expect("a pooled launch carries a watch");
    assert!(!watch.observe(&rate_limit("rejected", 1.0)));
    assert!(!watch.observe(&clean_result()));
    assert!(!watch.wants_next(0, ""), "the clean end is not relayed");

    let mut next = context(cfg, LaunchKind::Task, None, None, None);
    next.run_id = Some("next-run".to_string());
    let next_launch = lifecycle.place(&next).await.expect("the pool still has a login with headroom");
    assert_eq!(next_launch.account_label.as_deref(), Some("fresh"));
    assert_eq!(claude_metadata::account_of(&next.session_meta.lock().unwrap()).as_deref(), Some("fresh"));
  }

  #[tokio::test]
  async fn a_keyed_round_at_the_warning_line_is_not_relayed() {
    let root = tempfile::tempdir().unwrap();
    let (fixture, current) = current_and_fresh(root.path());
    let state = Arc::clone(&fixture.state);
    claude_accounts::observe_rate_limit(
      &state,
      "fresh",
      &json!({"unifiedWindows": {"five_hour": {"utilization": 0.20}}}),
      None,
    );
    let lifecycle = bound(&fixture);
    let (ctx, launch) = current_launch(&lifecycle, &fixture, &current, true);
    let mut watch = lifecycle.watch(&ctx, &launch).expect("a pooled launch has a watch");

    assert!(!watch.observe(&rate_limit("allowed_warning", 0.97)), "the keyed watch arms no warning relay");
    assert!(!watch.observe(&tool_result()), "the keyed round is not stopped at its next tool result");
    assert!(!watch.wants_next(0, ""), "the keyed round starts no relay after it exits");
    let reading =
      claude_accounts::latest_reading(&state, "current", None, None).expect("the watch records the reading");
    assert_eq!(reading.utilization, 0.97);
  }

  #[tokio::test]
  async fn an_unkeyed_round_at_the_warning_line_still_relays() {
    let root = tempfile::tempdir().unwrap();
    let (fixture, current) = current_and_fresh(root.path());
    let state = Arc::clone(&fixture.state);
    claude_accounts::observe_rate_limit(
      &state,
      "fresh",
      &json!({"unifiedWindows": {"five_hour": {"utilization": 0.20}}}),
      None,
    );
    let lifecycle = bound(&fixture);
    let (ctx, launch) = current_launch(&lifecycle, &fixture, &current, false);
    let mut watch = lifecycle.watch(&ctx, &launch).expect("a pooled launch has a watch");

    assert!(!watch.observe(&rate_limit("allowed_warning", 0.97)));
    assert!(watch.observe(&tool_result()), "the unkeyed round stops at its next tool result to relay");
  }

  #[tokio::test]
  async fn a_warning_relay_stays_on_its_login_when_no_other_login_is_selectable() {
    let root = tempfile::tempdir().unwrap();
    let (fixture, current) = current_and_fresh(root.path());
    refuse_auth(&fixture, "fresh", UtcDateTime::now());
    let lifecycle = bound(&fixture);
    let (ctx, launch) = current_launch(&lifecycle, &fixture, &current, false);
    let mut watch = lifecycle.watch(&ctx, &launch).expect("a pooled launch has a watch");

    assert!(!watch.observe(&rate_limit("allowed_warning", 0.97)));
    assert!(!watch.observe(&tool_result()), "the only other login is held out by the ledger");
    assert!(!watch.wants_next(1, ""));
  }

  #[tokio::test]
  async fn a_keyed_round_rejected_on_quota_ends_with_the_pool_reset() {
    let root = tempfile::tempdir().unwrap();
    let (fixture, current) = current_and_fresh(root.path());
    let lifecycle = bound(&fixture);
    let (ctx, launch) = current_launch(&lifecycle, &fixture, &current, true);
    let mut watch = lifecycle.watch(&ctx, &launch).expect("a pooled launch has a watch");

    assert!(!watch.observe(&rate_limit("rejected", 1.0)));
    assert!(watch.wants_next(1, ""));
    let refusal = match lifecycle.next_launch(&ctx, &launch, None).await {
      Err(refusal) => refusal,
      Ok(_) => panic!("the keyed round relayed after its login was rejected on quota"),
    };

    assert_eq!(refusal.failure, MemberFailure::Quota);
    assert_eq!(refusal.resets_at.map(|value| value.to_str()).as_deref(), Some("2030-01-01T00:00:00Z"));
    assert!(refusal.failure.fails_over(), "the pool moves the round to its next member");
  }

  #[tokio::test]
  async fn a_keyed_round_whose_login_is_lost_ends_as_a_token_shortage() {
    let root = tempfile::tempdir().unwrap();
    let (fixture, _current) = current_and_fresh(root.path());
    let lifecycle = bound(&fixture);
    let (ctx, launch) = current_launch(&lifecycle, &fixture, &_current, true);
    let mut watch = lifecycle.watch(&ctx, &launch).expect("a pooled launch has a watch");

    assert!(!watch.observe(&lost_login()));
    assert!(watch.wants_next(1, ""));
    let refusal = match lifecycle.next_launch(&ctx, &launch, None).await {
      Err(refusal) => refusal,
      Ok(_) => panic!("the keyed round relayed after its login was lost"),
    };

    assert_eq!(refusal.failure, MemberFailure::TokenShort);
    assert_eq!(refusal.resets_at, None);
    assert!(refusal.failure.fails_over(), "the pool moves the round to its next member");
    assert!(!refusal.failure.records_out(), "a token shortage records no member out");
    assert!(
      fixture
        .pool
        .ledger()
        .active(&account_bucket("current", claude_accounts::ALL_MODELS), UtcDateTime::now())
        .unwrap()
        .is_none(),
      "the forwarded copy failed, not the local login, so the login holds no cooldown"
    );
  }

  #[tokio::test]
  async fn a_keyed_round_rejected_on_quota_moves_to_the_next_cheap_member() {
    let root = tempfile::tempdir().unwrap();
    let current = root.path().join("current");
    let fresh = root.path().join("fresh");
    account_credentials(&current);
    account_credentials(&fresh);
    let fixture = cheap_owners(&root.path().join("home"), &[("current", &current), ("fresh", &fresh)]);
    let lifecycle = bound(&fixture);
    let (ctx, launch) = current_launch(&lifecycle, &fixture, &current, true);
    let mut watch = lifecycle.watch(&ctx, &launch).expect("a pooled launch has a watch");

    assert!(!watch.observe(&rate_limit("rejected", 1.0)));
    assert!(watch.wants_next(1, ""));
    let refusal = match lifecycle.next_launch(&ctx, &launch, None).await {
      Err(refusal) => refusal,
      Ok(_) => panic!("the keyed round relayed after its login was rejected on quota"),
    };
    assert!(refusal.failure.fails_over(), "the failed round moves to the pool's next member");

    // The failover chain of a failed run holds its member out for the failure's reason, and the pool's next pick
    // takes the cheap pool's second member.
    let now = UtcDateTime::now();
    fixture
      .pool
      .record_member_failure(
        &fixture.cfg,
        "claude-haiku",
        charliebot_core::event_types::QUOTA_REASON_QUOTA_ERROR,
        &refusal.message,
        refusal.resets_at,
      )
      .unwrap();
    let next = fixture.pool.selector(&fixture.cfg).select("cheap", &SelectionContext::new(now)).unwrap();
    assert_eq!(next.choice.expect("the cheap pool holds a second member").option.id, "claude-sonnet");
  }

  #[tokio::test]
  async fn only_a_successful_labeled_turn_retires_old_transcript_copies() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let dirs = [root.path().join("a"), root.path().join("b"), root.path().join("c")];
    let labels = [("a", dirs[0].as_path()), ("b", dirs[1].as_path()), ("c", dirs[2].as_path())];
    let fixture = owners(&home, &labels);
    let cfg = Arc::clone(&fixture.cfg);
    for dir in &dirs {
      let path = dir.join("projects/cwd/session-id.jsonl");
      fs::create_dir_all(path.parent().unwrap()).unwrap();
      fs::write(path, "synthetic transcript").unwrap();
    }
    let lifecycle = bound(&fixture);
    let successful_turn = context(cfg.clone(), LaunchKind::Turn, Some("a"), None, Some(Arc::new(Vec::new)));
    lifecycle.after_round(&successful_turn, Some("session-id"), true).await.unwrap();
    assert_eq!(dirs.iter().filter(|dir| dir.join("projects/cwd/session-id.jsonl").exists()).count(), 2);

    for dir in &dirs {
      fs::write(dir.join("projects/cwd/session-id.jsonl"), "restored transcript").unwrap();
    }
    let failed_turn = context(cfg.clone(), LaunchKind::Turn, Some("a"), None, Some(Arc::new(Vec::new)));
    lifecycle.after_round(&failed_turn, Some("session-id"), false).await.unwrap();
    let task = context(cfg, LaunchKind::Task, Some("a"), None, None);
    lifecycle.after_round(&task, Some("session-id"), true).await.unwrap();
    assert_eq!(dirs.iter().filter(|dir| dir.join("projects/cwd/session-id.jsonl").exists()).count(), 3);
  }

  #[test]
  fn login_required_renderer_keeps_account_details_out_of_chat() {
    let event = json!({"type":"claude_account_login_required","account":"synthetic","config_dir":"/synthetic/login"});
    let rendered = turn_contribution::render_login_required(&event);
    assert_eq!(rendered["kind"], event_types::CLAUDE_ACCOUNT_LOGIN_REQUIRED);
    assert!(rendered["content"].as_str().is_some_and(|content| !content.is_empty()));
  }

  #[tokio::test]
  async fn a_turn_start_cancels_the_pending_idle_timer() {
    let root = tempfile::tempdir().unwrap();
    let account_dir = root.path().join("account-a");
    account_credentials(&account_dir);
    let fixture = owners(&root.path().join("home"), &[("a", &account_dir)]);
    let cfg = Arc::clone(&fixture.cfg);
    let ctx = context(cfg, LaunchKind::Turn, None, None, Some(Arc::new(Vec::new)));
    let session_id = "idle-turn-start";
    ctx.session_meta.lock().unwrap().id = session_id.to_string();
    let idle = claude_idle_compaction::IdleCompaction::shared();
    idle.arm(claude_idle_compaction::test_support::timer_input(
      session_id,
      UtcDateTime::now(),
      claude_idle_compaction::test_support::no_candidate(),
    ));
    let timer = idle.timer_abort_handle(session_id).expect("the round armed a timer");

    bound(&fixture).place(&ctx).await.unwrap();

    assert!(!idle.has_timer(session_id));
    tokio::task::yield_now().await;
    assert!(timer.is_finished(), "the pending timer is cancelled");
  }

  #[tokio::test]
  async fn place_waits_for_a_running_idle_compaction_before_it_starts_the_turn() {
    let root = tempfile::tempdir().unwrap();
    let account_dir = root.path().join("account-a");
    account_credentials(&account_dir);
    let fixture = owners(&root.path().join("home"), &[("a", &account_dir)]);
    let cfg = Arc::clone(&fixture.cfg);
    let ctx = context(cfg, LaunchKind::Turn, None, None, Some(Arc::new(Vec::new)));
    let session_id = "idle-turn-wait";
    ctx.session_meta.lock().unwrap().id = session_id.to_string();
    let idle = claude_idle_compaction::IdleCompaction::shared();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let run: claude_idle_compaction::RunFn = {
      let started = Arc::clone(&started);
      let release = Arc::clone(&release);
      Arc::new(move || {
        let started = Arc::clone(&started);
        let release = Arc::clone(&release);
        Box::pin(async move {
          started.notify_one();
          release.notified().await;
          Ok(())
        }) as futures_util::future::BoxFuture<'static, anyhow::Result<()>>
      })
    };
    let request = UtcDateTime::now();
    idle.arm(claude_idle_compaction::test_support::candidate_input(
      session_id,
      claude_idle_compaction::test_support::armed_facts(request, "synthetic-claude-session"),
      false,
      run,
    ));
    let compaction = idle.fire_at(session_id, UtcDateTime::now()).unwrap().expect("every idle condition holds");
    started.notified().await;

    let placed = tokio::spawn(async move { bound(&fixture).place(&ctx).await });
    for _ in 0..3 {
      tokio::task::yield_now().await;
    }
    assert!(!placed.is_finished(), "the turn waits for the running compaction");

    release.notify_one();
    placed.await.unwrap().unwrap();
    assert!(compaction.is_finished(), "the turn starts after the compaction ends");
    compaction.await.unwrap();
  }

  #[test]
  fn pooled_relay_turn_uses_the_same_midturn_launch_arguments() {
    let root = tempfile::tempdir().unwrap();
    let account_dir = root.path().join("account");
    account_credentials(&account_dir);
    let fixture = owners(&root.path().join("home"), &[("a", &account_dir)]);
    let cfg = Arc::clone(&fixture.cfg);
    let ctx = context(cfg.clone(), LaunchKind::Turn, None, None, Some(Arc::new(Vec::new)));
    let account = charliebot_core::accounts::ClaudeAccount {
      label: "a".to_string(),
      config_dir: account_dir.display().to_string(),
    };
    let lifecycle = bound(&fixture);

    let first =
      lifecycle.pooled_launch(&ctx, placed(&fixture, &ctx, account.clone()), None, None, 0, HashSet::new()).unwrap();
    let relay = lifecycle
      .pooled_launch(&ctx, placed(&fixture, &ctx, account), None, Some("continue".to_string()), 1, HashSet::new())
      .unwrap();

    assert_eq!(first.backend_kwargs["midturn_delivery"], json!(true));
    assert_eq!(relay.backend_kwargs["midturn_delivery"], json!(true));
    let run_id = ctx.run_id.clone().unwrap();
    assert_eq!(first.backend_kwargs["midturn_run_id"], json!(run_id));
    assert_eq!(relay.backend_kwargs["midturn_run_id"], json!(run_id));
  }

  /// A thread turn takes the stream-json input path a web turn takes, so a message sent during the turn reaches it.
  #[tokio::test]
  async fn thread_turn_takes_the_stream_json_input_path_like_a_web_turn() {
    charliebot_registry::thread_origin::register_origin_field("slack", "slack_origin");
    charliebot_registry::thread_origin::register_origin_field("discord", "discord_origin");
    charliebot_registry::thread_origin::register_origin_field("feishu", "feishu_origin");
    for (field, origin) in [
      ("slack_origin", json!({"team_id": "T", "channel_id": "C", "thread_ts": "1.0"})),
      ("discord_origin", json!({"guild_id": "G", "parent_channel_id": "C", "thread_id": "1"})),
      ("feishu_origin", json!({"tenant_key": "T", "chat_id": "oc_1", "root_id": "om_1"})),
    ] {
      let root = tempfile::tempdir().unwrap();
      let fixture = owners(&root.path().join("home"), &[]);
      let cfg = Arc::clone(&fixture.cfg);
      let ctx = context(cfg.clone(), LaunchKind::Turn, None, None, Some(Arc::new(Vec::new)));
      let mut meta = charliebot_store::metadata::SessionMetadata::new("s1", "thread", TaskProfile::Manager);
      meta.extra.insert(field.to_string(), origin);
      *ctx.session_meta.lock().expect("launch metadata mutex is not poisoned") = meta.clone();
      let lifecycle = bound(&fixture);

      let launch = lifecycle.place(&ctx).await.unwrap();
      assert_eq!(launch.backend_kwargs["midturn_delivery"], json!(true), "{field}: the thread turn is gated");
      assert_eq!(launch.backend_kwargs["midturn_run_id"], json!(ctx.run_id.clone().unwrap()), "{field}");
      let backend = ClaudeCodeBackend::from_launch(
        None,
        None,
        false,
        false,
        None,
        LaunchArgs {
          extra_flags: Vec::new(),
          buffer_limit: None,
          instructions_content: None,
          instructions_file: None,
          resume_session_id: None,
          log_dir: None,
          cgroup_session_id: Some(meta.id.clone()),
          remote_launch: None,
          backend_kwargs: launch.backend_kwargs.clone(),
          manager_turn: false,
        },
        disabled_cgroup(),
      )
      .unwrap();
      let command = backend.build_command("prompt").unwrap();
      assert!(command.iter().any(|value| value == "--input-format"), "{field}: {command:?}");
      assert!(command.iter().any(|value| value == "--replay-user-messages"), "{field}: {command:?}");
    }
  }

  /// A worker whose pool has no usable login refuses the launch as an access refusal, and names the earliest
  /// authentication-failure disable end rather than a quota reset.
  #[tokio::test]
  async fn a_task_with_no_usable_login_carries_the_refusal_and_the_earliest_recovery() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let a = root.path().join("a");
    let b = root.path().join("b");
    account_credentials(&a);
    account_credentials(&b);
    let fixture = owners(&home, &[("a", &a), ("b", &b)]);
    let cfg = Arc::clone(&fixture.cfg);
    let failed = UtcDateTime::now();
    refuse_auth(&fixture, "a", failed);
    refuse_auth(&fixture, "b", failed);
    let lifecycle = bound(&fixture);
    let ctx = context(cfg, LaunchKind::Task, None, None, None);

    let refused = match lifecycle.place(&ctx).await {
      Err(refused) => refused,
      Ok(_) => panic!("no login can take the run"),
    };

    assert_eq!(refused.failure, MemberFailure::AccessRefused);
    assert_eq!(refused.resets_at, Some(UtcDateTime::from(failed.into_inner() + DEFAULT_COOLDOWN)));
  }
}
