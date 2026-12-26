//! The backend a manager turn runs on while its session's own backend has no selectable member.
//!
//! A turn tries the session's own backend first. When it has no selectable member, for any reason, the turn runs on a
//! member of the default manager pool (`backends.calls.new_session`). When that is out too, or is the own backend, no
//! input is consumed: the input stays pending (a launched run's inputs stay on a queued retry run), and a timer held in
//! memory dispatches the session at the earliest recovery, or after the default cooldown when no skip states one. A new
//! input, a backend change and a server start decide again from the current state. The session's `backend` value never
//! changes.
//!
//! A policy refusal is also a refusal of those inputs: the backend that refused them does not run them again, also after
//! its cooldown. They move to a member of the own pool, then to the default pool, and wait for one that is only out for
//! now. When every member of both has refused them, they do not run again (`failover`). The refusals are read from the
//! run's chain of failover retries, so a later input starts with none.

use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use charliebot_agents::model_pool;
use charliebot_agents::quota_ledger::DEFAULT_COOLDOWN;
use charliebot_agents::slot_selector::{REASON_CREDENTIALS_ABSENT, SelectionContext, Skip};
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types;
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
use charliebot_store::run_records::{RunKind, RunOutcomeKind, RunRecord};
use serde_json::json;

use super::backend_text::{is_own, label, time_text};
use super::model::TaskExecutionAdapter;
use super::model_alert;
use super::support::previous_launched_manager_run;
use crate::{master_run, spawner_backends};

/// The longest one timer sleep, so a wait of days survives a wall-clock step.
const MAX_WAIT_SLEEP: Duration = Duration::from_secs(60);

/// Where a manager turn runs.
#[derive(Debug)]
pub(super) enum Route {
  /// On the session's own backend: it has a selectable member. After a policy refusal of these inputs, the member is
  /// stated, because the turn start does not know which members refused them.
  Own(Option<OwnMember>),
  /// On `member` of the default manager pool, because the own backend has no selectable member.
  Fallback(Fallback),
  /// On nothing until `Wait::at`.
  Wait(Wait),
}

#[derive(Debug)]
pub(super) struct OwnMember {
  pub(super) member: String,
  pub(super) model: String,
}

#[derive(Debug)]
pub(super) struct Fallback {
  pub(super) member: String,
  pub(super) model: String,
  own: String,
  answering: String,
  outage: Outage,
}

#[derive(Debug)]
pub(super) struct Wait {
  pub(super) at: UtcDateTime,
  own: (String, Outage),
  default: Option<(String, Outage)>,
}

/// Why a backend has no selectable member, from the skip that recovers first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Outage {
  cause: Cause,
  /// The recovery that skip states.
  until: Option<UtcDateTime>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cause {
  Quota,
  /// A lost login or a refused access.
  Access,
  /// Every member refused these inputs on policy.
  Policy,
  Other,
}

impl Cause {
  /// The words after `is` or `are`.
  fn words(self) -> &'static str {
    match self {
      Cause::Quota => "out of quota",
      Cause::Access => "unavailable (login or access refused)",
      Cause::Policy => "unavailable (request refused on policy)",
      Cause::Other => "unavailable",
    }
  }
}

impl Outage {
  /// The words after `is`, with the recovery time of a spent quota.
  fn state(self) -> String {
    match (self.cause, self.until) {
      (Cause::Quota, Some(until)) => format!("out of quota until {}", time_text(until)),
      _ => self.cause.words().to_string(),
    }
  }
}

/// What a manager turn's prompt states and carries about a switch between the own backend and the default pool.
pub(super) struct FallbackPrompt {
  /// The line that says which model is out and which runs, for a turn on the default pool.
  pub(super) model_note: Option<String>,
  /// The previous turn's run, with the reason this turn starts on another backend, when the switch hands off.
  pub(super) switched: Option<(RunRecord, String)>,
}

/// The options a backend id names: a pool's members, or the one option.
fn members(cfg: &CharlieBotConfig, backend_id: &str) -> Vec<String> {
  cfg.backends.pool(backend_id).map_or_else(
    || vec![backend_id.to_string()],
    |pool| pool.all_members().map(|member| member.backend.clone()).collect(),
  )
}

/// The default manager pool, when it is not the session's own backend.
fn default_pool(cfg: &CharlieBotConfig, own: &str) -> Option<String> {
  cfg.backends.new_session_backend().filter(|default| *default != own)
}

/// Whether `refused` holds every member of `backend_id` outside `left_out`.
fn all_refused(
  cfg: &CharlieBotConfig,
  backend_id: &str,
  refused: &[String],
  left_out: &[String],
) -> bool {
  !refused.is_empty()
    && members(cfg, backend_id)
      .iter()
      .all(|member| refused.contains(member) || left_out.contains(member))
}

/// Why a backend has no selectable member, from the skip that recovers first.
fn outage_of(skipped: &[Skip]) -> Outage {
  let first = skipped.iter().min_by_key(|skip| (skip.recovers_at.is_none(), skip.recovers_at));
  let cause = match first.map(|skip| skip.code) {
    Some(event_types::QUOTA_REASON_QUOTA_ERROR) => Cause::Quota,
    Some(event_types::QUOTA_REASON_ACCESS_REFUSED | REASON_CREDENTIALS_ABSENT) => Cause::Access,
    _ => Cause::Other,
  };
  Outage { cause, until: first.and_then(|skip| skip.recovers_at) }
}

#[cfg(feature = "test-hooks")]
impl TaskExecutionAdapter {
  /// Set the clock the quota routing reads, and wake the armed timers.
  pub fn set_quota_clock_for_test(&self, now: UtcDateTime) {
    *self.quota_clock.lock().expect("quota clock is not poisoned") = Some(now);
    self.quota_wake.notify_waiters();
  }
}

impl TaskExecutionAdapter {
  /// The wall clock the quota routing and its timer read.
  pub(super) fn quota_now(&self) -> UtcDateTime {
    #[cfg(feature = "test-hooks")]
    if let Some(now) = *self.quota_clock.lock().expect("quota clock is not poisoned") {
      return now;
    }
    UtcDateTime::now()
  }

  /// The selection of `backend_id` at `ctx`: whether it has a selectable member, and every slot it left out.
  async fn backend_ask(
    &self,
    cfg: &CharlieBotConfig,
    backend_id: &str,
    ctx: &SelectionContext,
  ) -> anyhow::Result<model_alert::BackendAsk> {
    let selection = self.pool.selector(cfg).peek(backend_id, ctx)?;
    Ok(model_alert::BackendAsk {
      backend: backend_id.to_string(),
      selected: selection.choice.map(|choice| choice.slot),
      skipped: selection.skipped,
    })
  }

  /// Why `backend_id` has no selectable member, or `None` when it has one.
  fn outage(
    &self,
    cfg: &CharlieBotConfig,
    backend_id: &str,
    ctx: &SelectionContext,
  ) -> anyhow::Result<Option<Outage>> {
    let selection = self.pool.selector(cfg).peek(backend_id, ctx)?;
    Ok(selection.choice.is_none().then(|| outage_of(&selection.skipped)))
  }

  /// The sessions that wait for a model, this turn's session included.
  fn waiting_sessions(&self, session_id: &str) -> usize {
    let waits = self.quota_waits.lock().expect("quota wait map is not poisoned");
    waits.len() + usize::from(!waits.contains_key(session_id))
  }

  /// The backends that refused on policy the inputs of `run_id`: the refusals of that run and of the failed runs whose
  /// failover retries led to it.
  pub(super) fn policy_refused_backends(
    &self,
    session_id: &str,
    run_id: &str,
  ) -> anyhow::Result<Vec<String>> {
    let mut refused = Vec::new();
    let mut next = self.features.store.read_run_sync(session_id, run_id)?;
    while let Some(run) = next {
      let done = self.features.store.run_turn_facts_sync(
        session_id,
        &run.id,
        &[event_types::MASTER_DONE],
      )?;
      if done.iter().any(|event| {
        event.get(master_run::FINISH_POLICY_REFUSED).and_then(CompactValue::as_bool) == Some(true)
      }) {
        refused.extend(run.backend.clone());
      }
      next = match run.retry_of_run_id.as_deref() {
        Some(previous) if Self::failover_retry_id(session_id, previous) == run.id => {
          self.features.store.read_run_sync(session_id, previous)?
        }
        _ => None,
      };
    }
    Ok(refused)
  }

  /// Whether no backend is left for inputs that `refused` backends refused on policy: every member of the own backend
  /// and of the default pool is one of them.
  pub(super) async fn every_backend_refused(
    &self,
    cfg: &CharlieBotConfig,
    meta: &SessionMetadata,
    refused: &[String],
  ) -> anyhow::Result<bool> {
    let own = model_pool::session_backend_id_or_default(cfg, meta)?;
    if !all_refused(cfg, &own, refused, &[]) {
      return Ok(false);
    }
    let Some(default) = default_pool(cfg, &own) else { return Ok(true) };
    let excluded = spawner_backends::switch_exclusions(cfg, &self.features.store, meta).await?;
    Ok(all_refused(cfg, &default, refused, &excluded))
  }

  /// Route one manager turn of `meta`. `failed` names a member that just ended on a member failure, which the default
  /// pool does not take again. `refused` are the backends that refused the turn's inputs on policy.
  ///
  /// Report missing logins even when the default pool can take the turn.
  pub(super) async fn manager_route(
    &self,
    cfg: &CharlieBotConfig,
    meta: &SessionMetadata,
    failed: Option<&str>,
    refused: &[String],
  ) -> anyhow::Result<Route> {
    let own = model_pool::session_backend_id_or_default(cfg, meta)?;
    let now = self.quota_now();
    let mut ctx = model_pool::session_selection(meta, now).excluding(refused);
    let hold_key = charliebot_agents::slot_reservation::session_hold_key(&meta.id);
    let own_ask = if refused.is_empty() {
      self.backend_ask(cfg, &own, &ctx).await?
    } else {
      let mut own_ctx = ctx.clone();
      own_ctx.pending_hold_key = Some(hold_key.clone());
      let selection = self.pool.selector(cfg).select(&own, &own_ctx)?;
      if let Some(choice) = selection.choice {
        let model =
          choice.option.required_model("manager retry").map_err(|error| anyhow!(error))?;
        let own_ask = model_alert::BackendAsk {
          backend: own.clone(),
          selected: Some(choice.slot),
          skipped: selection.skipped,
        };
        self.note(now, own_ask, None, model_alert::TurnState::Runs).await;
        return Ok(Route::Own(Some(OwnMember { member: choice.option.id, model })));
      }
      model_alert::BackendAsk { backend: own.clone(), selected: None, skipped: selection.skipped }
    };
    if own_ask.selected.is_some() {
      self.note(now, own_ask, None, model_alert::TurnState::Runs).await;
      return Ok(Route::Own(None));
    }
    let own_outage = if refused.is_empty() || !all_refused(cfg, &own, refused, &[]) {
      outage_of(&own_ask.skipped)
    } else {
      Outage { cause: Cause::Policy, until: None }
    };
    let own_label = label(cfg, &own);
    // A skip that states no recovery is read again after the default cooldown.
    let unstated = UtcDateTime::from(now.into_inner() + DEFAULT_COOLDOWN);
    // An own backend that refused these inputs has no recovery to wait for.
    let own_at = (own_outage.cause != Cause::Policy).then(|| own_outage.until.unwrap_or(unstated));
    let Some(default) = default_pool(cfg, &own) else {
      let at = own_at.unwrap_or(unstated);
      self.note(now, own_ask, None, self.wait_state(meta, at)).await;
      return Ok(Route::Wait(Wait { at, own: (own_label, own_outage), default: None }));
    };
    let excluded = spawner_backends::switch_exclusions(cfg, &self.features.store, meta).await?;
    ctx = ctx.excluding(&excluded);
    // The default pool's outage is read without the failed member excluded, so it states why that member is out.
    let unexcluded = ctx.clone();
    ctx.excluded_options.extend(failed.map(str::to_string));
    ctx.pending_hold_key = Some(hold_key);
    let selection = self.pool.selector(cfg).select(&default, &ctx)?;
    if let Some(choice) = selection.choice {
      let model =
        choice.option.required_model("manager fallback").map_err(|error| anyhow!(error))?;
      let default_ask = model_alert::BackendAsk {
        backend: default.clone(),
        selected: Some(choice.slot),
        skipped: selection.skipped,
      };
      self.note(now, own_ask, Some(default_ask), model_alert::TurnState::Runs).await;
      return Ok(Route::Fallback(Fallback {
        answering: label(cfg, &choice.option.id),
        member: choice.option.id,
        model,
        own: own_label,
        outage: own_outage,
      }));
    }
    let default_ask = self.backend_ask(cfg, &default, &unexcluded).await?;
    let default_outage = if all_refused(cfg, &default, refused, &excluded) {
      Outage { cause: Cause::Policy, until: None }
    } else {
      outage_of(&default_ask.skipped)
    };
    let at = [default_outage.until, own_at].into_iter().flatten().min().unwrap_or(unstated);
    self.note(now, own_ask, Some(default_ask), self.wait_state(meta, at)).await;
    Ok(Route::Wait(Wait {
      at,
      own: (own_label, own_outage),
      default: Some((label(cfg, &default), default_outage)),
    }))
  }

  /// What a session that waits at `at` does, with the sessions that wait now.
  fn wait_state(&self, meta: &SessionMetadata, at: UtcDateTime) -> model_alert::TurnState {
    model_alert::TurnState::Waits { resume_at: at, waiting: self.waiting_sessions(&meta.id) }
  }

  /// Note the start of a worker's turn, which takes no manager route: a recorded cause of its backend that recovered
  /// is dropped here, so the next loss sends again. A manager's route already noted its own.
  pub(super) async fn note_worker_start(&self, session_id: &str) {
    let ask = async {
      let meta = self.features.store.load_task_meta(session_id).await?;
      if meta.profile == TaskProfile::Manager {
        return anyhow::Ok(None);
      }
      let cfg = self.features.config.get()?;
      let now = self.quota_now();
      let ctx = model_pool::session_selection(&meta, now);
      Ok(Some((now, self.backend_ask(&cfg, &meta.backend, &ctx).await?)))
    };
    match ask.await {
      Ok(Some((now, own))) => self.note(now, own, None, model_alert::TurnState::Runs).await,
      Ok(None) => {}
      Err(error) => {
        tracing::warn!(target: "charliebot_tasks", session_id, error = %format!("{error:#}"), "model_alert_failed");
      }
    }
  }

  /// Note one route's observation to the owner.
  async fn note(
    &self,
    now: UtcDateTime,
    own: model_alert::BackendAsk,
    default: Option<model_alert::BackendAsk>,
    state: model_alert::TurnState,
  ) {
    model_alert::note(&self.features, now, model_alert::Ask { own, default, state }).await;
  }

  /// The route of the turn a dispatch is about to start, or `None` when the call starts no manager turn.
  pub(super) async fn route_of_dispatch(
    &self,
    session_id: &str,
    has_pending: bool,
    launch_run_id: Option<&str>,
  ) -> anyhow::Result<Option<Route>> {
    let meta = self.features.store.load_task_meta(session_id).await?;
    if meta.profile != TaskProfile::Manager
      || self.features.store.node_state(session_id)?.task_state()? != "open"
      || self.features.store.closed_ancestor_blocker(session_id)?.is_some()
    {
      return Ok(None);
    }
    if let Some(run_id) = launch_run_id {
      let Some(run) = self.features.store.read_run_sync(session_id, run_id)? else {
        return Ok(None);
      };
      let facts = self.features.store.node_state(session_id)?;
      if run.kind != RunKind::ManagerTurn
        || run.pid.is_some()
        || run.sequence_ref.is_some()
        || facts.runs.terminal_outcome(run_id)?.is_some()
        || facts.runs.stop_requested(run_id, None)
        || (run.input_event_ids.is_empty() && !has_pending)
      {
        return Ok(None);
      }
    } else if !has_pending {
      return Ok(None);
    }
    let cfg = self.features.config.get()?;
    let refused = match launch_run_id {
      Some(run_id) => self.policy_refused_backends(session_id, run_id)?,
      None => Vec::new(),
    };
    Ok(Some(self.manager_route(&cfg, &meta, None, &refused).await?))
  }

  /// The last manager turn before `run_id` that answered. A failed turn on the own backend leaves the answering
  /// backend unchanged.
  fn last_answered_run(&self, session_id: &str, run_id: &str) -> anyhow::Result<Option<RunRecord>> {
    let facts = self.features.store.node_state(session_id)?;
    let mut answered = None;
    for run in self.features.store.list_run_records_sync(session_id)? {
      if run.id != run_id
        && run.kind == RunKind::ManagerTurn
        && run.started_at.is_some()
        && facts.runs.terminal_outcome(&run.id)? == Some(RunOutcomeKind::Success)
        && answered.as_ref().is_none_or(|last: &RunRecord| last.started_at < run.started_at)
      {
        answered = Some(run);
      }
    }
    Ok(answered)
  }

  /// Write the fallback notice for a turn that starts on the default pool, once per change of the answering backend.
  pub(super) async fn announce_fallback(
    &self,
    meta: &SessionMetadata,
    run_id: &str,
    fallback: &Fallback,
  ) -> anyhow::Result<()> {
    let cfg = self.features.config.get()?;
    let own = model_pool::session_backend_id_or_default(&cfg, meta)?;
    let previous = self.last_answered_run(&meta.id, run_id)?;
    let same_answer = previous.and_then(|run| run.backend).is_some_and(|backend| {
      !is_own(&cfg, &own, &backend) && label(&cfg, &backend) == fallback.answering
    });
    if same_answer {
      return Ok(());
    }
    let until = match fallback.outage {
      Outage { cause: Cause::Quota, until: Some(_) } => "until then",
      _ => "until it is back",
    };
    let content = format!(
      "{} is {}. {} answers {until}.",
      fallback.own,
      fallback.outage.state(),
      fallback.answering
    );
    self
      .features
      .store
      .persist_and_broadcast(
        &meta.id,
        json!({
          "type": event_types::MODEL_FALLBACK_NOTICE,
          "content": content,
          event_types::CONFIGURED_MODEL: fallback.own,
          event_types::SERVED_MODELS: [&fallback.answering],
        }),
      )
      .await?;
    Ok(())
  }

  /// Start the wait: write its line and arm the timer that dispatches the session at `wait.at`. A wait for the same
  /// reason as the last waiting line, with no turn answered since, writes no second line.
  pub(super) async fn begin_wait(&self, session_id: &str, wait: &Wait) -> anyhow::Result<()> {
    let (own, own_outage) = &wait.own;
    let reason = match &wait.default {
      Some((default, outage)) if outage.cause == own_outage.cause => {
        format!("{own} and {default} are {}", outage.cause.words())
      }
      Some((default, outage)) => {
        format!("{own} is {} and {default} is {}", own_outage.cause.words(), outage.cause.words())
      }
      None => format!("{own} is {}", own_outage.cause.words()),
    };
    let lead = format!("{reason}. This message waits and runs at ");
    if !self.has_waiting_line(session_id, &lead)? {
      self
        .features
        .store
        .persist_and_broadcast(
          session_id,
          json!({
            "type": event_types::MODEL_FALLBACK_NOTICE,
            "content": format!("{lead}{}.", time_text(wait.at)),
          }),
        )
        .await?;
    }
    tracing::info!(
      target: "charliebot_tasks",
      session_id,
      resume_at = %wait.at.to_isoformat_text(),
      "manager_quota_wait"
    );
    self.arm_quota_wait(session_id, wait.at);
    Ok(())
  }

  fn has_waiting_line(&self, session_id: &str, lead: &str) -> anyhow::Result<bool> {
    let events = self.features.store.load_chat_events_sync(session_id)?;
    let Some(line) = events.iter().rev().find(|event| {
      event.get("type").and_then(CompactValue::as_str) == Some(event_types::MODEL_FALLBACK_NOTICE)
    }) else {
      return Ok(false);
    };
    if !line
      .get("content")
      .and_then(CompactValue::as_str)
      .is_some_and(|text| text.starts_with(lead))
    {
      return Ok(false);
    }
    let written = line.get("timestamp").and_then(CompactValue::as_str).unwrap_or_default();
    let written = UtcDateTime::parse(written)?;
    Ok(
      self
        .last_answered_run(session_id, "")?
        .is_none_or(|run| run.started_at.is_none_or(|started| started < written)),
    )
  }

  fn arm_quota_wait(&self, session_id: &str, at: UtcDateTime) {
    let mut waits = self.quota_waits.lock().expect("quota wait map is not poisoned");
    if let Some(previous) = waits.remove(session_id) {
      previous.abort();
    }
    if self.features.services.startup_stop.is_cancelled() {
      return;
    }
    let adapter = self.clone();
    let session = session_id.to_string();
    let woken = Arc::clone(&self.quota_wake);
    waits.insert(
      session_id.to_string(),
      tokio::spawn(async move {
        loop {
          let notified = woken.notified();
          let now = adapter.quota_now();
          if now >= at {
            break;
          }
          let left = (at.into_inner() - now.into_inner()).unsigned_abs();
          tokio::select! {
            () = tokio::time::sleep(left.min(MAX_WAIT_SLEEP)) => {}
            () = notified => {}
          }
        }
        // The entry leaves the map first, so a dispatch that waits again does not abort this task.
        adapter.quota_waits.lock().expect("quota wait map is not poisoned").remove(&session);
        if let Err(error) = adapter.dispatch.dispatch_pending(&session).await {
          tracing::error!(target: "charliebot_tasks", session_id = %session, error = %error, "manager_quota_wait_dispatch_failed");
        }
      }),
    );
  }

  /// Drop the wait of a session whose turn can start.
  pub(super) fn end_wait(&self, session_id: &str) {
    if let Some(wait) =
      self.quota_waits.lock().expect("quota wait map is not poisoned").remove(session_id)
    {
      wait.abort();
    }
  }

  /// Abort every armed timer at the server's let-go.
  pub(super) fn end_all_waits(&self) {
    for (_, wait) in self.quota_waits.lock().expect("quota wait map is not poisoned").drain() {
      wait.abort();
    }
  }

  /// The prompt additions of a turn on `option_id`.
  pub(super) fn fallback_prompt(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    option_id: &str,
  ) -> anyhow::Result<FallbackPrompt> {
    let cfg = self.features.config.get()?;
    let own = model_pool::session_backend_id_or_default(&cfg, meta)?;
    let on_default = !is_own(&cfg, &own, option_id);
    let note = if on_default {
      let ctx = model_pool::session_selection(meta, self.quota_now());
      let refused = self.policy_refused_backends(&meta.id, &run.id)?;
      let state = if all_refused(&cfg, &own, &refused, &[]) {
        Cause::Policy.words().to_string()
      } else {
        self.outage(&cfg, &own, &ctx)?.map_or_else(|| "not answering".to_string(), Outage::state)
      };
      Some(format!(
        "[{} is {state}. This turn runs on {}, not on {}.]",
        label(&cfg, &own),
        label(&cfg, option_id),
        label(&cfg, &own)
      ))
    } else {
      None
    };
    let previous = previous_launched_manager_run(&self.features, &meta.id, &run.id)?;
    let switched = previous.and_then(|previous| {
      let from = previous.backend.clone().filter(|from| !from.is_empty())?;
      let from_default = !is_own(&cfg, &own, &from);
      (from != option_id && (on_default || from_default)).then(|| {
        let reason =
          format!("this turn switched from {} to {}", label(&cfg, &from), label(&cfg, option_id));
        (previous, reason)
      })
    });
    Ok(FallbackPrompt { model_note: note, switched })
  }
}
