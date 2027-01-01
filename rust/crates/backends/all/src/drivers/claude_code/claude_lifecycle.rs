//! Process placement and login outcome lifecycle for Claude CLI backends.

use charliebot_core::logging::AGENTS_LOG_TARGET;
use std::any::Any;
use std::collections::{BTreeSet, HashSet};
use std::fmt::Display;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::slot_reservation::{ReservationHandle, session_hold_key};
use charliebot_core::accounts::{CONFIG_DIR_FIELD, ClaudeAccount};
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::event_types;
use charliebot_services::backend::{
  BackendLifecycle, CLAUDE_ACCOUNT_FIELD, CLAUDE_ACCOUNT_KWARG, CLAUDE_SESSION_ID_FIELD,
  EXTRA_FLAGS_BACKEND_KWARG, FallbackDetector, IdleArmContext, Launch, LaunchContext, LaunchKind,
  LaunchRefused, LaunchWatch, MemberFailure, ReattachHold, SideFork, WorkerIdleArmContext,
};
use charliebot_store::metadata::{SessionMetadata, ThreadMetadata, UtcDateTime};
use charliebot_store::run_records::RunKind;
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};

use super::claude_accounts::ClaudeAccountState;
use super::claude_idle_compaction::IdleCompaction;
use super::claude_idle_startup;
use super::claude_idle_worker;
use super::claude_pool::{self, BoundPool, Exhaustion, PlaceRequest, Placement};
use super::claude_relay::RelayWatch;
use super::claude_side_fork::ClaudeSideFork;
use super::token_renewal::{self, CliRenewal};
use super::{
  EXCLUDE_DYNAMIC_SECTIONS_FLAG, claude_account_session, claude_accounts, claude_metadata,
  claude_pinned, claude_relay, fallback_notice::ClaudeFallbackDetector, login_dirs,
  master_cc_relay, midturn_delivery, refusal_fork,
};
use crate::shared::options as shared_options;

pub struct ClaudeCliLifecycle;

impl ClaudeCliLifecycle {
  fn checked_resume_id(&self, ctx: &LaunchContext) -> anyhow::Result<Option<String>> {
    self.checked_resume_id_for(ctx, &login_dirs::claude_config_dir()?)
  }

  fn checked_resume_id_for(
    &self,
    ctx: &LaunchContext,
    config_dir: &Path,
  ) -> anyhow::Result<Option<String>> {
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
    Ok(Launch {
      backend_kwargs,
      resume_id,
      prompt: None,
      account_label: None,
      login_record: None,
      private: None,
    })
  }
}

/// The launch arguments one Claude process receives: its run kind, the live-input flags of a gated Run, the manager
/// turn's flags, and the run id. A manager turn's run id names its read-budget hook entries. A task run passes its run
/// id through when it has one. A relayed process continues the same run.
fn launch_kwargs(ctx: &LaunchContext, first_process: bool) -> anyhow::Result<Map<String, Value>> {
  let mut kwargs = Map::new();
  kwargs.insert("run_kind".to_string(), json!(ctx.run_kind));
  midturn_delivery::insert_launch_kwargs(&mut kwargs, ctx)?;
  if ctx.kind == LaunchKind::Turn {
    kwargs.insert(
      EXTRA_FLAGS_BACKEND_KWARG.to_string(),
      Value::Array(vec![Value::String(EXCLUDE_DYNAMIC_SECTIONS_FLAG.to_string())]),
    );
    if ctx.run_kind == RunKind::ManagerTurn {
      let Some(run_id) = ctx.run_id.as_deref().filter(|value| !value.is_empty()) else {
        anyhow::bail!(
          "manager turn Claude launch requires a CharlieBot run id for the read-budget hook"
        );
      };
      kwargs.insert(event_types::RUN_ID.to_string(), Value::String(run_id.to_string()));
      kwargs.insert("can_delegate".to_string(), Value::Bool(ctx.can_delegate));
    }
  } else if ctx.kind == LaunchKind::Task {
    if let Some(run_id) = ctx.run_id.as_deref().filter(|value| !value.is_empty()) {
      kwargs.insert(event_types::RUN_ID.to_string(), Value::String(run_id.to_string()));
    }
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
  fn side_fork(&self, option: &BackendOption) -> anyhow::Result<Option<Arc<dyn SideFork>>> {
    let limit = shared_options::side_question_limit(&option.type_fields, &option.backend_type)
      .map_err(anyhow::Error::msg)?;
    Ok(limit.map(|limit| Arc::new(ClaudeSideFork::Endpoint { limit }) as Arc<dyn SideFork>))
  }

  fn place<'a>(&'a self, ctx: &'a LaunchContext) -> BoxFuture<'a, Result<Launch, LaunchRefused>> {
    Box::pin(async move {
      let resume_id =
        self.checked_resume_id(ctx).map_err(|error| refused(error, MemberFailure::Other, None))?;
      self.launch(ctx, resume_id).map_err(|error| refused(error, MemberFailure::Other, None))
    })
  }

  fn midturn_launch_kwargs(
    &self,
    meta: &SessionMetadata,
    run_kind: RunKind,
    run_id: Option<&str>,
  ) -> anyhow::Result<Map<String, Value>> {
    midturn_delivery::launch_kwargs(meta, run_kind, run_id)
  }

  fn fallback_detector(&self, option: &BackendOption) -> Option<Box<dyn FallbackDetector>> {
    ClaudeFallbackDetector::new(option)
      .map(|detector| Box::new(detector) as Box<dyn FallbackDetector>)
  }

  fn supports_refusal_retry(&self, option: &BackendOption) -> bool {
    refusal_fork::supports_model(&option.model)
  }

  fn refusal_retry_env(&self) -> Option<(&'static str, &'static str)> {
    Some((refusal_fork::DISABLE_REFUSAL_FALLBACK_ENV, "1"))
  }

  fn refusal_fallback_model(
    &self,
    _option: &BackendOption,
    event_model: Option<&str>,
    category: Option<&str>,
  ) -> Option<String> {
    event_model.map(str::to_string).or_else(|| refusal_fork::category_fallback_model(category))
  }

  fn refusal_fork<'a>(
    &'a self,
    cfg: &'a CharlieBotConfig,
    option: &'a BackendOption,
    backend_kwargs: &'a Map<String, Value>,
    session_id: &'a str,
    refused_user_uuid: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<Option<String>>> {
    Box::pin(refusal_fork::fork_for_launch(
      cfg,
      option,
      backend_kwargs,
      session_id,
      refused_user_uuid,
    ))
  }

  fn disarm_idle_compaction(&self, session_id: &str) {
    IdleCompaction::shared().disarm(session_id);
  }

  fn settle_idle_compaction<'a>(
    &'a self,
    session_id: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move { IdleCompaction::shared().settle_for_turn(session_id).await })
  }
}

/// The login a run is placed on, with the relays it has made and the logins it has launched on.
struct PooledLaunch {
  account: ClaudeAccount,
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
  state: Arc<ClaudeAccountState>,
  pool: BoundPool,
  /// Renews the short logins before a keyed placement.
  renewal: Arc<CliRenewal>,
}

impl ClaudeCodeLifecycle {
  pub fn new() -> Self {
    Self::with_state(Arc::new(ClaudeAccountState::new()))
  }

  pub fn with_state(state: Arc<ClaudeAccountState>) -> Self {
    Self { no_pool: ClaudeCliLifecycle, state, pool: BoundPool::default(), renewal: Arc::default() }
  }

  /// Bind the process-wide backend pool the lifecycle reads its accounts from. The wiring calls this once, after it
  /// builds the pool from the hooks that already hold this lifecycle.
  pub fn bind_pool(&self, pool: Arc<BackendPool>) -> anyhow::Result<()> {
    let reservations = pool.reservations();
    self.pool.set(pool).map_err(|_| anyhow::anyhow!("the Claude backend pool is already bound"))?;
    self.state.bind_reservations(reservations)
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
    backend_kwargs.insert(
      CLAUDE_ACCOUNT_KWARG.to_string(),
      json!({"label": account.label, (CONFIG_DIR_FIELD): account.config_dir}),
    );
    let decision = Arc::new(Mutex::new(None));
    let account_label = account.label.clone();
    let login_record = if ctx.kind == LaunchKind::Turn {
      Some(master_cc_relay::turn_login_record(
        &self.state,
        ctx,
        &account_label,
        claude_accounts::now_or(None),
      )?)
    } else {
      None
    };
    used.insert(account_label.clone());
    let private = PooledLaunch { account, relays, used, decision, handle };
    Ok(Launch {
      backend_kwargs,
      resume_id,
      prompt,
      account_label: Some(account_label),
      login_record,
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

  /// `launch`, once no renewal of its login runs. A keyed placement may be renewing the login that
  /// this start chose, and the start's process must not come up in that time.
  async fn after_renewal(&self, launch: Launch) -> Launch {
    if let Some(label) = launch.account_label.as_deref() {
      self.state.renewal_locks.wait(label).await;
    }
    launch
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
    // The launch promotes the pending hold that the session's dispatch wrote under its own key.
    let session_key =
      session_hold_key(&ctx.session_meta.lock().expect("launch metadata mutex is not poisoned").id);
    // Keyed placements take turns from the in-use snapshot to the reservation, so each one sees the
    // logins that the ones before it reserved.
    let mut keyed_placement = match keyed {
      true => Some(Arc::clone(&self.state.keyed_placement).lock_owned().await),
      false => None,
    };
    // The logins that live keyed rounds use: a renewal leaves them out, and a refusal names the
    // short ones among them.
    let in_use = claude_pool::keyed_logins_in_use(&pool.reservations())
      .map_err(|error| refused(error, MemberFailure::Other, None))?;
    if let Some(turn) = keyed_placement.take() {
      let renewal = Arc::clone(&self.renewal);
      keyed_placement = Some(
        token_renewal::renew_for_keyed_placement(
          renewal,
          Arc::clone(&self.state.renewal_locks),
          ctx.cfg.clone(),
          in_use.clone(),
          now,
          turn,
        )
        .await
        .map_err(|error| refused(error, MemberFailure::Other, None))?,
      );
    }
    // Taken after the renewals, so no other start waits for them.
    let pool_choice = self.state.pool_choice.lock().await;
    let request = PlaceRequest {
      pending_hold_key: Some(session_key),
      ..PlaceRequest::new(&run_key, keyed, now)
    };
    let placement = match claude_pool::place(&pool, &ctx.cfg, &ctx.option, &request)
      .map_err(|error| refused(error, MemberFailure::Other, None))?
    {
      Ok(placement) => placement,
      Err(exhaustion) => {
        return Err(
          exhausted_refusal(&ctx.cfg, exhaustion, keyed, &in_use, now)
            .map_err(|error| refused(error, MemberFailure::Other, None))?,
        );
      }
    };
    drop(pool_choice);
    drop(keyed_placement);
    // A run that stays on this host continues its conversation on the login it is placed on. The transcript moves
    // there from the login that holds it. A keyed round keeps its transcript on the improve host, so it resumes the
    // held id where it is placed.
    if !keyed && let Some(session_id) = held {
      let holder = claude_pinned::transcript_holder(&ctx.cfg, session_id)?;
      if holder.label != placement.account.label {
        master_cc_relay::move_transcript_to_login(ctx, session_id, &holder, &placement.account)
          .await?;
      }
    }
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
    keyed: bool,
  ) -> anyhow::Result<Option<Arc<ReservationHandle>>> {
    let Some(account) = claude_accounts::process_login(cfg, pid)? else {
      return Ok(None);
    };
    let pool = claude_pool::bound(&self.pool)?;
    Ok(Some(claude_pool::reattach(
      &pool,
      &account.label,
      run_id,
      keyed,
      claude_accounts::now_or(None),
    )))
  }
}

impl Default for ClaudeCodeLifecycle {
  fn default() -> Self {
    Self::new()
  }
}

impl BackendLifecycle for ClaudeCodeLifecycle {
  fn side_fork(&self, _option: &BackendOption) -> anyhow::Result<Option<Arc<dyn SideFork>>> {
    Ok(Some(Arc::new(ClaudeSideFork::Login)))
  }

  fn holds_native_conversation(
    &self,
    cfg: &CharlieBotConfig,
    _option: &BackendOption,
    native_id: &str,
  ) -> anyhow::Result<bool> {
    // A pooled login holds the transcript a resumed session moves onto its option's login, so any login's copy keeps
    // the conversation. Without a pool, the default login's directory holds it.
    let accounts = claude_accounts::pool(cfg)?;
    let dirs: Vec<PathBuf> = if accounts.is_empty() {
      vec![login_dirs::claude_config_dir()?]
    } else {
      accounts.iter().map(|account| PathBuf::from(&account.config_dir)).collect()
    };
    for dir in dirs {
      if !claude_accounts::transcript_matches(&dir, native_id)?.is_empty() {
        return Ok(true);
      }
    }
    Ok(false)
  }

  fn place<'a>(&'a self, ctx: &'a LaunchContext) -> BoxFuture<'a, Result<Launch, LaunchRefused>> {
    Box::pin(async move {
      let session_id =
        ctx.session_meta.lock().expect("launch metadata mutex is not poisoned").id.clone();
      IdleCompaction::shared()
        .settle_for_turn(&session_id)
        .await
        .map_err(|error| refused(error, MemberFailure::Other, None))?;
      if !claude_accounts::is_pooled(&ctx.option, &ctx.cfg) {
        return self.no_pool.place(ctx).await;
      }
      let launch = match ctx.kind {
        // A resumed survivor continues on the login its option names; placement moves its transcript there if needed.
        LaunchKind::Turn if ctx.resumed => {
          let pool = self.bound_pool()?;
          let placement = claude_pinned::resumed_turn_placement(&pool, ctx).await?;
          self
            .pooled_launch(ctx, placement, ctx.held_native_id.clone(), None, 0, HashSet::new())
            .map_err(|error| refused(error, MemberFailure::Other, None))
        }
        LaunchKind::Turn => {
          let pool = self.bound_pool()?;
          let resume_id = self.pooled_resume_id(ctx).await?;
          let (context_tokens, last_request_at) = (ctx.context_state)()
            .await
            .map_err(|error| refused(error, MemberFailure::Other, None))?;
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
          let resume_id = if ctx.held_native_id.is_some() {
            self.pooled_resume_id(ctx).await?
          } else {
            resume_id
          };
          self
            .pooled_launch(ctx, placement, resume_id, None, 0, HashSet::new())
            .map_err(|error| refused(error, MemberFailure::Other, None))
        }
        LaunchKind::Task => self.place_task(ctx).await,
      };
      Ok(self.after_renewal(launch?).await)
    })
  }

  fn midturn_launch_kwargs(
    &self,
    meta: &SessionMetadata,
    run_kind: RunKind,
    run_id: Option<&str>,
  ) -> anyhow::Result<Map<String, Value>> {
    midturn_delivery::launch_kwargs(meta, run_kind, run_id)
  }

  fn supports_idle_compaction(&self) -> bool {
    true
  }

  fn arm_idle_compaction<'a>(
    &'a self,
    ctx: IdleArmContext<'a>,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    claude_idle_startup::arm_within_cache_window(ctx)
  }

  fn arm_worker_idle_compaction<'a>(
    &'a self,
    ctx: WorkerIdleArmContext<'a>,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    claude_idle_worker::arm(ctx)
  }

  fn disarm_idle_compaction(&self, session_id: &str) {
    IdleCompaction::shared().disarm(session_id);
  }

  fn settle_idle_compaction<'a>(
    &'a self,
    session_id: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move { IdleCompaction::shared().settle_for_turn(session_id).await })
  }

  /// The hold the login that a recovered run's process already uses takes for that run, read from the process's
  /// environment. A process whose environment names no pool login is an unknown login: the follow continues without
  /// a hold.
  fn reattach_hold(
    &self,
    cfg: &CharlieBotConfig,
    pid: u32,
    run_id: &str,
    keyed: bool,
  ) -> ReattachHold {
    match self.reattached_handle(cfg, pid, run_id, keyed) {
      Ok(Some(handle)) => {
        ReattachHold { private: Some(Arc::new(handle) as Arc<dyn Any + Send + Sync>) }
      }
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
    let pool =
      claude_pool::bound(&self.pool).expect("a pooled launch exists only after the pool is bound");
    Some(Box::new(RelayWatch::new(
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
        let refusal = claude_relay::keyed_round_refusal(
          &pool,
          &ctx.cfg,
          &ctx.option,
          &pooled.account.label,
          &decision,
          now,
        )
        .map_err(|error| refused(error, MemberFailure::Other, None))?;
        return Err(claude_relay::lost_login_refusal(&decision, &pooled.account.label, refusal));
      }
      if decision == claude_relay::LOGIN_FAILED {
        master_cc_relay::report_login_failure(&pool, ctx, &ctx.option, &pooled.account)
          .await
          .map_err(|error| refused(error, MemberFailure::Other, None))?;
        self.state.changed.notify_one();
      }
      if let Some(cap_refusal) = claude_relay::relay_cap_refusal(
        &pool,
        &ctx.cfg,
        &ctx.option,
        pooled.relays,
        &decision,
        &pooled.used,
        now,
      )
      .map_err(|error| refused(error, MemberFailure::Other, None))?
      {
        return Err(claude_relay::lost_login_refusal(
          &decision,
          &pooled.account.label,
          cap_refusal,
        ));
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
      .map_err(|refusal| {
        claude_relay::lost_login_refusal(&decision, &pooled.account.label, refusal)
      })?;
      claude_account_session::record_selected_account(ctx, &placement.account.label)
        .await
        .map_err(|error| refused(error, MemberFailure::Other, None))?;
      let launch = self
        .pooled_launch(
          ctx,
          placement,
          native_id.map(str::to_string),
          Some(claude_relay::CONTINUATION_PROMPT.to_string()),
          relays,
          pooled.used.clone(),
        )
        .map_err(|error| refused(error, MemberFailure::Other, None))?;
      Ok(self.after_renewal(launch).await)
    })
  }

  fn after_round<'a>(
    &'a self,
    ctx: &'a LaunchContext,
    native_id: Option<&'a str>,
    succeeded: bool,
  ) -> BoxFuture<'a, anyhow::Result<()>> {
    Box::pin(async move {
      let has_account = claude_metadata::account_of(
        &ctx.session_meta.lock().expect("launch metadata mutex is not poisoned"),
      )
      .is_some();
      if ctx.kind == LaunchKind::Turn
        && succeeded
        && has_account
        && let Some(session_id) = native_id.filter(|id| !id.is_empty())
      {
        let cfg = Arc::clone(&ctx.cfg);
        let session_id = session_id.to_string();
        tokio::task::spawn_blocking(move || {
          claude_accounts::retire_transcript_copies(&cfg, &session_id, 2)
        })
        .await??;
      }
      Ok(())
    })
  }

  fn fallback_detector(&self, option: &BackendOption) -> Option<Box<dyn FallbackDetector>> {
    self.no_pool.fallback_detector(option)
  }

  fn supports_refusal_retry(&self, option: &BackendOption) -> bool {
    self.no_pool.supports_refusal_retry(option)
  }

  fn refusal_retry_env(&self) -> Option<(&'static str, &'static str)> {
    self.no_pool.refusal_retry_env()
  }

  fn refusal_fallback_model(
    &self,
    option: &BackendOption,
    event_model: Option<&str>,
    category: Option<&str>,
  ) -> Option<String> {
    self.no_pool.refusal_fallback_model(option, event_model, category)
  }

  fn refusal_fork<'a>(
    &'a self,
    cfg: &'a CharlieBotConfig,
    option: &'a BackendOption,
    backend_kwargs: &'a Map<String, Value>,
    session_id: &'a str,
    refused_user_uuid: &'a str,
  ) -> BoxFuture<'a, anyhow::Result<Option<String>>> {
    self.no_pool.refusal_fork(cfg, option, backend_kwargs, session_id, refused_user_uuid)
  }

  fn account_source(&self) -> &'static str {
    CLAUDE_ACCOUNT_FIELD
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
  error: impl Display,
  failure: MemberFailure,
  resets_at: Option<UtcDateTime>,
) -> LaunchRefused {
  LaunchRefused { message: error.to_string(), failure, resets_at }
}

/// The refusal a task's placement ends with when no login of its option is selectable. A keyed
/// round whose logins lack token life states that life: a spent quota keeps its quota failure
/// beside it, and any other refusal becomes a token shortage. `in_use` names the logins that live
/// keyed rounds use, so the refusal names the short ones among them.
fn exhausted_refusal(
  cfg: &CharlieBotConfig,
  exhaustion: Exhaustion,
  keyed: bool,
  in_use: &BTreeSet<String>,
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
  // A renewal leaves out only a login with the round-minimum reason, so only such a login is
  // named as held by a round.
  let held: Vec<String> = short
    .iter()
    .filter(|login| {
      login.reason == claude_accounts::LESS_THAN_ROUND_MINIMUM && in_use.contains(&login.label)
    })
    .map(|login| login.label.clone())
    .collect();
  if exhaustion.failure == MemberFailure::Quota {
    return Ok(LaunchRefused {
      message: claude_relay::keyed_pool_exhausted_message(&exhaustion.message, &short, &held, now),
      failure: MemberFailure::Quota,
      resets_at: exhaustion.recovers_at,
    });
  }
  Ok(LaunchRefused {
    message: claude_relay::token_short_message(&short, &held, now),
    failure: MemberFailure::TokenShort,
    resets_at: None,
  })
}

#[cfg(test)]
#[path = "claude_lifecycle/lifecycle_tests.rs"]
mod tests;
