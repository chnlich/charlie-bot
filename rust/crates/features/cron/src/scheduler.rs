//! The scheduled-task service and its croniter-compatible five-field scan.

use std::collections::{BTreeSet, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use charliebot_backend_check::{Hit, Roots, Vocabulary, gate};
use charliebot_core::config::CharlieBotConfig;
use charliebot_core::event_types;
use charliebot_core::log_events;
use charliebot_services::hooks::FeatureContext;
use charliebot_services::sequence::SequenceExecutor;
use charliebot_store::metadata::{
  LAST_RUN_STATUS, LAST_SCHEDULED_CRON, LAST_SCHEDULED_RUN, SessionMetadata, TASK_SCHEDULE_SLOTS,
  TaskApprover, TaskProfile, TaskSpec, UtcDateTime,
};
use charliebot_store::run_records::{RunKind, RunRecord, SequenceRef};
use charliebot_store::{CreateTask, TaskCaller};
use charliebot_tasks::expected_outputs;
use charliebot_tasks::task_runtime::TaskRuntime;
use chrono::{DateTime, Duration, Utc};
use chrono_tz::Tz;
use serde_json::{Map, Value, json};
use tokio::sync::watch::Receiver;

use crate::boundary::BoundaryNotice;
use crate::checkout_freshness;
use crate::config::ScheduledTaskConfig;
use crate::earlier_work;
use crate::error_chain::chain_text;
use crate::fire_log::{self, HANDLER_BUSY_REASON};
use crate::fire_runs::{FireRunKind, FireRuns, Refused, WaitedRun};
use crate::fire_timing::{
  FireDelay, TICK_SECONDS, TickTiming, next_wake, parse_instant, sleep_until, with_sentence,
};
use crate::occurrence;
use crate::schedule::{CronExpression, isoformat_text, next_fire_iso};
use crate::scheduler::broken_files::BrokenFiles;
use crate::steps::{SEQUENCE_KIND, StepMember};
use crate::task_slots::update_task_slot;
use crate::{auto_bind, default_manager, loader, pacing, rounds, steps, trigger_retry};
use charliebot_store::cron_ids::{firing_ref, round_request_id};

mod admission;
mod broken_files;
mod cut_runs;
mod failure_wake;
mod handler_run;
mod session_notice;
mod wake_input;

pub use session_notice::post_to_default_manager;

/// The scheduler: each tick reads the cron tree and starts each task's tick work as a run of its own. It tracks those
/// runs and the scheduled handler fires they start; whether a prompt round is in flight is read from persisted runs
/// (`round_in_flight`).
#[derive(Clone)]
pub struct CronScheduler {
  pub(crate) features: Arc<FeatureContext>,
  pub(crate) tasks: Arc<TaskRuntime>,
  fire_runs: FireRuns,
  broken_files: BrokenFiles,
}

impl CronScheduler {
  pub(super) fn new(tasks: Arc<TaskRuntime>, fire_runs: FireRuns) -> Self {
    Self {
      features: Arc::clone(&tasks.features),
      tasks,
      fire_runs,
      broken_files: BrokenFiles::default(),
    }
  }

  pub(super) fn fire_runs(&self) -> &FireRuns {
    &self.fire_runs
  }

  #[cfg(test)]
  pub(super) fn handler_is_running(&self, name: &str) -> bool {
    self.fire_runs.is_running(FireRunKind::Handler, name)
  }

  /// Waits until no scheduled handler fire runs, so a test reads the effects of a fire it just ticked.
  #[cfg(test)]
  pub(super) async fn wait_for_handlers(&self) {
    self.fire_runs.wait_for_idle(FireRunKind::Handler).await;
  }

  /// Waits until no task's tick work runs. The test ticks wait for it, so a test reads the fires the tick decided.
  #[cfg(test)]
  pub(super) async fn wait_for_ticks(&self) {
    self.fire_runs.wait_for_idle(FireRunKind::Tick).await;
  }

  /// Runs the ticks on the minute grid from the scheduler's start. Each tick's timing names its wake target and its wake.
  pub(super) async fn loop_forever(&self) {
    let started_at = Utc::now();
    let mut wake_target = next_wake(None, started_at);
    loop {
      sleep_until(wake_target).await;
      if let Err(error) = self.tick_woken(TickTiming::woken(wake_target, started_at)).await {
        tracing::error!(error = %chain_text(&self.features, &error), "scheduler_tick_error");
      }
      wake_target = next_wake(Some(wake_target), Utc::now());
    }
  }

  /// A tick at its wake. A tick after the stop began fires nothing; the next start's tick sees what is due.
  pub(crate) async fn tick_woken(&self, timing: TickTiming) -> anyhow::Result<()> {
    if self.features.services.startup_stop.is_cancelled() {
      return Ok(());
    }
    self.tick_timed(timing).await
  }

  /// A tick at the current clock, with the stop check the loop's tick has. It returns once the task work it started ends.
  #[cfg(test)]
  async fn tick(&self) -> anyhow::Result<()> {
    self.tick_woken(TickTiming::at(Utc::now())).await?;
    self.wait_for_ticks().await;
    Ok(())
  }

  /// A tick at `now`, for tests that place a tick on a fixed clock. It returns once the task work it started ends; a
  /// scheduled handler fire may still run.
  #[cfg(test)]
  pub(crate) async fn tick_at(&self, now: DateTime<Utc>) -> anyhow::Result<()> {
    self.tick_timed(TickTiming::at(now)).await?;
    self.wait_for_ticks().await;
    Ok(())
  }

  /// One tick: it starts each enabled bound task's tick work as a run of its own, then binds the tasks and starts the
  /// tasks it bound. A task's due fire is decided at the tick's clock inside that run, so no task waits for the
  /// binding pass, which lists every session, or for another task's work.
  async fn tick_timed(&self, timing: TickTiming) -> anyhow::Result<()> {
    self.fire_runs.reap_finished().await;
    let cfg = self.features.config.get()?;
    let snapshot = loader::load_snapshot(&self.features, &cfg)?;
    for error in &snapshot.errors {
      tracing::warn!(task = %error.name, error = %error.error, "scheduler_invalid_task_skipped");
    }
    self.broken_files.tell(&self.tasks, &snapshot.errors).await;
    if snapshot.tasks.is_empty() {
      if default_manager::tick_needs_reconcile(&self.features, &cfg, &snapshot.tasks).await? {
        self.reconcile_default_manager().await?;
      }
      return Ok(());
    }
    let mut tasks = snapshot.tasks;
    let unbound: Vec<bool> = tasks.iter().map(|task| task.session_id.is_none()).collect();
    for task in tasks.iter().filter(|task| task.enabled && task.session_id.is_some()) {
      self.start_task_tick(task.clone(), cfg.clone(), timing);
    }
    let old_by_task = auto_bind::old_sessions_by_task(&self.features)?;
    for task in &mut tasks {
      if task.session_id.is_none() {
        if let Err(error) = default_manager::bind_task(&self.tasks, task, &cfg, &old_by_task).await
        {
          tracing::error!(task = %task.name, error = %chain_text(&self.features, &error), "scheduler_bind_error");
        }
      } else if let Err(error) =
        auto_bind::archive_legacy(&self.features, &task.name, &old_by_task).await
      {
        tracing::error!(task = %task.name, error = %chain_text(&self.features, &error), "scheduler_bind_error");
      }
    }
    for (task, was_unbound) in tasks.iter().zip(unbound) {
      if was_unbound && task.enabled && task.session_id.is_some() {
        self.start_task_tick(task.clone(), cfg.clone(), timing);
      }
    }
    if default_manager::tick_needs_reconcile(&self.features, &cfg, &tasks).await? {
      self.reconcile_default_manager().await?;
    }
    Ok(())
  }

  /// Reconciles the host's default manager and built-in tasks (see `default_manager`).
  pub(super) async fn reconcile_default_manager(&self) -> anyhow::Result<()> {
    default_manager::reconcile(&self.tasks).await
  }

  /// Starts a task's tick work as a run of its own: its retry admission, then its due fire. A task whose previous tick
  /// work still runs is not started. Its due fire stays due, and the first tick that finds the task idle decides it, so
  /// no occurrence is decided twice and none is dropped.
  fn start_task_tick(
    &self,
    task: ScheduledTaskConfig,
    cfg: Arc<CharlieBotConfig>,
    mut timing: TickTiming,
  ) {
    let name = task.name.clone();
    let scheduler = self.clone();
    let wake = timing.woke_at().to_rfc3339();
    let started = self.fire_runs.start_tick(name.clone(), wake, async move {
      if let Err(error) = trigger_retry::admit_due(&scheduler.features, &scheduler.tasks.dispatch, &task, &timing).await
      {
        tracing::error!(task = %task.name, error = %format!("{error:#}"), "scheduler_retry_error");
      }
      if let Err(error) = scheduler.maybe_run(&task, &cfg, &mut timing).await {
        tracing::error!(task = %task.name, error = %chain_text(&scheduler.features, &error), "scheduler_task_error");
      }
    });
    if !started {
      tracing::warn!(task = %name, "scheduler_task_tick_not_started");
    }
  }

  /// The reason the bound session's backend cannot take a fire of `task`, or `None`. A task that takes no session backend
  /// (a handler) is never refused here.
  fn fire_backend_refusal(
    task: &ScheduledTaskConfig,
    cfg: &CharlieBotConfig,
    session: &SessionMetadata,
  ) -> anyhow::Result<Option<String>> {
    if !task.uses_session_backend() {
      return Ok(None);
    }
    rounds::session_backend_refusal(cfg, &session.backend, task.improve_host.is_some())
  }

  /// The reason a fire of `task` is refused when its own prompt files hold a hardcoded backend choice; `None` when
  /// the fire may run. Only the files `loader::task_prompt_paths` gives are checked, so a task that names none, such
  /// as a handler's, runs without the check: neither a match nor a check that cannot run refuses it.
  fn literal_refusal(
    &self,
    task: &ScheduledTaskConfig,
    cfg: &CharlieBotConfig,
  ) -> anyhow::Result<Option<String>> {
    let prompts = loader::task_prompt_paths(task, &self.features.services.repo_root)?;
    if prompts.is_empty() {
      return Ok(None);
    }
    let (hits, roots) = self.literal_sites(cfg, &prompts)?;
    Ok((!hits.is_empty()).then(|| {
      format!(
        "a hardcoded backend choice, so the fire does not run:\n{}",
        gate::report(&hits, roots.repo.as_deref())
      )
    }))
  }

  /// The open sites in `paths`, read under the server's own configuration, and the roots that the sites are reported
  /// under.
  fn literal_sites(
    &self,
    cfg: &CharlieBotConfig,
    paths: &[PathBuf],
  ) -> anyhow::Result<(Vec<Hit>, Roots)> {
    let repo = Arc::clone(&self.features.services.repo_root);
    let roots = gate::roots(Some(repo.path()), &cfg.charliebot_home)?;
    let vocab = Vocabulary::of_config(&self.features.hooks, cfg)?;
    let hits = gate::open_hits(&vocab, &roots, paths)?;
    Ok((hits, roots))
  }

  /// The server-start check: the profile's machinery and memory entries are read once at server start. Each site is
  /// logged, and the report goes to the bound session of each enabled task as a choice to correct; no fire is
  /// refused for it. A check that cannot run is logged and reported the same way; the start goes on.
  pub(super) async fn report_machinery_literals(&self) {
    let message = match self.machinery_report() {
      Ok(Some(message)) => message,
      Ok(None) => return,
      Err(error) => {
        tracing::error!(error = %format!("{error:#}"), "scheduler_machinery_check_error");
        format!(
          "the backend check of the machinery and memory entries could not run at server start: {error:#}"
        )
      }
    };
    self.post_to_bound_sessions(&message).await;
  }

  /// The startup report of the machinery and memory-entry sites, one log line per site, or `None` when there are none.
  fn machinery_report(&self) -> anyhow::Result<Option<String>> {
    let cfg = self.features.config.get()?;
    let paths = charliebot_backend_check::default_paths(
      None,
      &cfg.charliebot_home,
      charliebot_tasks::prompts::PROMPTS_DIR_NAME,
    );
    let (hits, roots) = self.literal_sites(&cfg, &paths)?;
    if hits.is_empty() {
      return Ok(None);
    }
    for hit in &hits {
      tracing::warn!(
        path = %hit.path.display(),
        line = hit.line,
        class = hit.class.label(),
        value = %hit.value,
        "scheduler_machinery_literal"
      );
    }
    Ok(Some(format!(
      "the server start found hardcoded backend choices in the profile's machinery or memory entries to correct; \
       scheduled runs continue:\n{}",
      gate::report(&hits, roots.repo.as_deref())
    )))
  }

  /// Posts `message` to the bound session of each enabled task. A session that cannot be read or written is logged, and
  /// the other sessions still get the message.
  pub(crate) async fn post_to_bound_sessions(&self, message: &str) {
    let sessions = match self.enabled_bound_sessions() {
      Ok(sessions) => sessions,
      Err(error) => {
        tracing::error!(error = %format!("{error:#}"), "scheduler_startup_report_error");
        return;
      }
    };
    for session_id in sessions {
      let posted = match self.features.store.get_session(&session_id).await {
        Ok(Some(session)) => self.post_fire_error(&session, message, false).await,
        Ok(None) => Err(anyhow::anyhow!("bound session {session_id} does not exist")),
        Err(error) => Err(error.into()),
      };
      if let Err(error) = posted {
        tracing::error!(session = %session_id, error = %format!("{error:#}"), "scheduler_startup_report_error");
      }
    }
  }

  /// The distinct session ids that the enabled cron tasks are bound to.
  fn enabled_bound_sessions(&self) -> anyhow::Result<BTreeSet<String>> {
    let cfg = self.features.config.get()?;
    let snapshot = loader::load_snapshot(&self.features, &cfg)?;
    Ok(
      snapshot
        .tasks
        .into_iter()
        .filter(|task| task.enabled)
        .filter_map(|task| task.session_id)
        .collect(),
    )
  }

  /// Refuse one fire of `task` whose bound session's backend cannot take it. The reason is posted to the session, the
  /// fire counts as used so the next tick does not retry it, and the task's last run records as failed. No trigger
  /// input is queued and no worker starts.
  async fn refuse_fire(
    &self,
    session: &SessionMetadata,
    task: &ScheduledTaskConfig,
    now: DateTime<Utc>,
    reason: &str,
  ) -> anyhow::Result<()> {
    self
      .post_fire_error(
        session,
        &format!("scheduled task '{}' did not run: {reason}", task.name),
        false,
      )
      .await?;
    self.record_bound_fire(session, task, now, "failed").await
  }

  /// Starts a due handler fire as its own task, so the tick loop does not wait for the handler. Returns `false` when
  /// the task's handler run still runs, whether a scheduled fire or a run-now started it. The fire's slot is written when
  /// it starts; when the stop aborts the fire, `before_fire` is written back to the slot (the time the fire was due from
  /// and the status of the run before), so the next start runs the fire once.
  fn start_scheduled_handler(
    &self,
    task: ScheduledTaskConfig,
    firing: String,
    cfg: CharlieBotConfig,
    session_id: &str,
    before_fire: Value,
    timing: TickTiming,
  ) -> bool {
    let name = task.name.clone();
    let scheduler = self.clone();
    let undo = {
      let features = Arc::clone(&self.features);
      let session_id = session_id.to_string();
      let task_name = task.name.clone();
      async move { update_task_slot(&features, &session_id, &task_name, before_fire).await }
    };
    self
      .fire_runs
      .start(
        FireRunKind::Handler,
        task.name.clone(),
        firing.clone(),
        async move {
          if let Err(error) = scheduler.execute_task(task, Some(firing), true, cfg, timing).await {
            tracing::error!(task = %name, error = %chain_text(&scheduler.features, &error), "scheduler_task_error");
          }
        },
        undo,
      )
      .is_ok()
  }

  async fn maybe_run(
    &self,
    task: &ScheduledTaskConfig,
    cfg: &CharlieBotConfig,
    timing: &mut TickTiming,
  ) -> anyhow::Result<()> {
    let session = self.bound_session(task).await?;
    let timezone = task.timezone.parse::<Tz>()?;
    let now = timing.woke_at().with_timezone(&timezone);
    let last_cron = task_slot_string(&session, &task.name, LAST_SCHEDULED_CRON);
    if last_cron.as_deref().is_some_and(|previous| previous != task.cron) {
      update_task_slot(
        &self.features,
        &session.id,
        &task.name,
        json!({LAST_SCHEDULED_RUN: isoformat_text(&now)?, LAST_SCHEDULED_CRON: task.cron}),
      )
      .await?;
      tracing::info!(task = %task.name, old = ?last_cron, new = %task.cron, "scheduler_cron_changed");
      return Ok(());
    }
    let last_run = task_slot_string(&session, &task.name, LAST_SCHEDULED_RUN);
    let first_sight = last_run.is_none();
    let base = match last_run {
      Some(value) => match DateTime::parse_from_rfc3339(&value) {
        Ok(value) => value.with_timezone(&timezone),
        Err(error) => {
          tracing::warn!(task = %task.name, value, error = %error, "scheduler_bad_last_run");
          now - Duration::seconds(TICK_SECONDS)
        }
      },
      None => now - Duration::seconds(TICK_SECONDS),
    };
    let mut due = CronExpression::parse(&task.cron)?.next_after(base)?;
    if first_sight {
      // The catch-up starting point. A run due now keeps the time it is due from, so it stays due.
      let start = if due > now { now } else { base };
      update_task_slot(
        &self.features,
        &session.id,
        &task.name,
        json!({LAST_SCHEDULED_RUN: isoformat_text(&start)?, LAST_SCHEDULED_CRON: task.cron}),
      )
      .await?;
    }
    let extra = due > now;
    if extra {
      let point = pacing::extra_fire(&self.features, cfg, task, &session.id, timezone, timing)?;
      let Some(point) = point.filter(|_| !first_sight) else { return Ok(()) };
      // An extra time is no occurrence of its own: while the earlier round runs, it passes with no record.
      if earlier_work::hold_reason(
        &self.features,
        &self.tasks,
        &self.fire_runs,
        task,
        cfg,
        &session.id,
      )?
      .is_some()
      {
        return Ok(());
      }
      due = point;
    }
    if let Some(reason) = Self::fire_backend_refusal(task, cfg, &session)? {
      fire_log::refused(&task.name, &isoformat_text(&due)?, &isoformat_text(&now)?, &reason);
      self.refuse_fire(&session, task, now.with_timezone(&Utc), &reason).await?;
      return Ok(());
    }
    let due_text = isoformat_text(&due)?;
    // An archived binding skips the occurrence in `skip_reason`, so the store's work is resolved only for an open one.
    if self.features.store.task_state(&session.id)? == "open"
      && let Some(admitted) = occurrence::admitted_occurrence(
        &self.features,
        &self.tasks.dispatch,
        task,
        &session.id,
        &due_text,
      )?
    {
      self.resolve_admitted_occurrence(&session, task, &due_text, admitted, *timing).await?;
      return Ok(());
    }
    if let Some(reason) = self.skip_reason(task, cfg, &session, due, extra, timing).await? {
      self.record_skip(&session.id, &task.name, &due_text, isoformat_text(&now)?, reason).await?;
      return Ok(());
    }
    if let Some(reason) =
      checkout_freshness::stale_refusal(task, &self.features.services.repo_root).await?
    {
      fire_log::refused(&task.name, &due_text, &isoformat_text(&now)?, &reason);
      self.refuse_fire(&session, task, now.with_timezone(&Utc), &reason).await?;
      return Ok(());
    }
    if task.handler.is_some() {
      // A tick that reaches the stop starts no handler. Nothing is recorded, so the occurrence stays due for the next
      // start; a skip here would consume it. The server log names the deferral.
      if self.features.services.startup_stop.is_cancelled() {
        fire_log::stopping(
          &task.name,
          &due_text,
          &isoformat_text(&now)?,
          &FireDelay::decided(due.with_timezone(&Utc), None, timing),
        );
        return Ok(());
      }
      // The handler's delivered line is written by `execute_task`, once its refusal check has passed.
      if !self.start_scheduled_handler(
        task.clone(),
        isoformat_text(&due)?,
        cfg.clone(),
        &session.id,
        json!({
          LAST_SCHEDULED_RUN: isoformat_text(&base)?,
          LAST_RUN_STATUS: task_slot_string(&session, &task.name, LAST_RUN_STATUS),
        }),
        *timing,
      ) {
        self
          .record_skip(
            &session.id,
            &task.name,
            &due_text,
            isoformat_text(&now)?,
            HANDLER_BUSY_REASON.to_string(),
          )
          .await?;
      }
      return Ok(());
    }
    self
      .execute_task(task.clone(), Some(isoformat_text(&due)?), true, cfg.clone(), *timing)
      .await?;
    Ok(())
  }

  /// The reason a due fire of `task` does not run, or `None` when it runs. Before this check, `maybe_run` checks the
  /// backend of the bound session for a task that takes one (a handler does not), and fails such a fire rather than
  /// skipping it. An archived bound session skips it next, since its inputs are no longer read. Then the task's own
  /// work holds it (`earlier_work`). A task whose `requires` list is empty holds next, then the quota step leaves out a
  /// covered prompt task's cron time (an `extra` time was decided by the step already), and a host that awaits login
  /// approval holds it last.
  async fn skip_reason(
    &self,
    task: &ScheduledTaskConfig,
    cfg: &CharlieBotConfig,
    session: &SessionMetadata,
    due: DateTime<Tz>,
    extra: bool,
    timing: &mut TickTiming,
  ) -> anyhow::Result<Option<String>> {
    if self.features.store.task_state(&session.id)? != "open" {
      return Ok(Some(rounds::ARCHIVED_BINDING_SKIP.to_string()));
    }
    if let Some(reason) = earlier_work::hold_reason(
      &self.features,
      &self.tasks,
      &self.fire_runs,
      task,
      cfg,
      &session.id,
    )? {
      return Ok(Some(reason));
    }
    if let Some(required) = task.requires
      && !required.is_configured(cfg)
    {
      return Ok(Some(format!(
        "requires {}, which this instance does not set",
        required.config_key()
      )));
    }
    if !extra
      && let Some(reason) =
        pacing::left_out(&self.features, cfg, task, &session.id, due, timing.woke_at())?
    {
      return Ok(Some(reason));
    }
    fire_log::host_check_hold(&self.features, task, &isoformat_text(&due)?, timing).await
  }

  /// One due fire of `task_name` used up on its bound session, with the reason it did not run recorded.
  /// The slots take the fire as used, so the next due fire is the next occurrence. No worker starts and no session
  /// is woken. The server log names the skipped fire too, with its task, due time and reason.
  async fn record_skip(
    &self,
    session_id: &str,
    task_name: &str,
    due: &str,
    skipped_at: String,
    reason: String,
  ) -> anyhow::Result<()> {
    fire_log::skipped(task_name, due, &skipped_at, false, &reason);
    let mut slot = json!({LAST_SCHEDULED_RUN: skipped_at});
    // A handler run in flight keeps its `running`, which the next server start reads if the run is cut off.
    if !self.fire_runs.is_running(FireRunKind::Handler, task_name) {
      slot[LAST_RUN_STATUS] = json!("skipped");
    }
    update_task_slot(&self.features, session_id, task_name, slot).await?;
    self
      .features
      .store
      .persist_and_broadcast(
        session_id,
        json!({
          "type": event_types::SCHEDULED_RUN_SKIPPED,
          "task": task_name,
          "skipped_at": skipped_at,
          "reason": reason,
        }),
      )
      .await?;
    Ok(())
  }

  pub(super) async fn execute_task(
    &self,
    mut task: ScheduledTaskConfig,
    firing: Option<String>,
    scheduled: bool,
    cfg: CharlieBotConfig,
    timing: TickTiming,
  ) -> anyhow::Result<TaskRunResult> {
    let now = timing.woke_at();
    if task.session_id.is_none() {
      let old_by_task = auto_bind::old_sessions_by_task(&self.features)?;
      default_manager::bind_task(&self.tasks, &mut task, &cfg, &old_by_task).await?;
    }
    let session = self.fireable_binding(&task).await?;
    let firing = match firing {
      Some(value) => value,
      None => UtcDateTime::now().to_isoformat_text(),
    };
    // A due fire was checked in `maybe_run`; a run started now is checked here.
    if !scheduled && let Some(reason) = Self::fire_backend_refusal(&task, &cfg, &session)? {
      self.refuse_fire(&session, &task, now, &reason).await?;
      return Ok(TaskRunResult { session_id: session.id, thread_id: None });
    }
    let refusal = match self.literal_refusal(&task, &cfg) {
      Ok(refusal) => refusal,
      Err(error) => {
        tracing::error!(task = %task.name, error = %format!("{error:#}"), "scheduler_backend_check_error");
        Some(format!("the backend check could not run: {error:#}"))
      }
    };
    if let Some(reason) = refusal.or_else(|| rounds::undeclared_step_refusal(&task)) {
      fire_log::refused_if(scheduled, &task.name, &firing, &isoformat_text(&now)?, &reason);
      self.refuse_fire(&session, &task, now, &reason).await?;
      return Ok(TaskRunResult { session_id: session.id, thread_id: None });
    }
    if task.is_prompt() {
      return self.admit_prompt_fire(&session, &task, &firing, scheduled, timing).await;
    }
    if let Some(handler) = task.handler.as_deref() {
      let delay = if scheduled {
        Some(FireDelay::decided(parse_instant(&firing)?, None, &timing))
      } else {
        None
      };
      if let Some(delay) = &delay {
        fire_log::delivered(&task.name, &firing, &isoformat_text(&now)?, false, delay);
      }
      let late = delay.as_ref().and_then(FireDelay::late_sentence);
      let Some(run_handler) = self.features.hooks.scheduled_handler_named(handler) else {
        self.record_bound_fire(&session, &task, now, "failed").await?;
        anyhow::bail!("Unknown handler: {handler:?}");
      };
      self.record_bound_fire(&session, &task, now, "running").await?;
      let args = task.handler_args.clone().unwrap_or_default();
      let (status, event, failure) = match run_handler(Arc::clone(&self.features), args).await {
        // An empty summary is a fire with nothing to report, so it posts no row to the bound session.
        Ok(message) if message.is_empty() && late.is_none() => ("success", None, None),
        Ok(message) => (
          "success",
          Some(
            json!({"type": event_types::HANDLER_RESULT, "task": task.name, "status": event_types::HANDLER_STATUS_OK, "message": with_sentence(message, late.as_deref())}),
          ),
          None,
        ),
        Err(error) => {
          let text = chain_text(&self.features, &error);
          tracing::error!(task = %task.name, error = %text, "{}", log_events::HANDLER_TASK_ERROR);
          (
            "failed",
            Some(
              json!({"type": event_types::HANDLER_RESULT, "task": task.name, "status": event_types::HANDLER_STATUS_ERROR, "message": with_sentence(text.clone(), late.as_deref())}),
            ),
            Some(text),
          )
        }
      };
      self.update_status(&session.id, &task.name, status).await?;
      if let Some(event) = event {
        self.features.store.persist_and_broadcast(&session.id, event).await?;
      }
      match failure {
        Some(error) => {
          let content = format!("scheduled task '{}' failed at {firing}: {error}", task.name);
          let input_id = format!("handler-failure:{}:{firing}", task.name);
          self.wake_once(&session.id, &task.name, &error, &input_id, &content).await?;
        }
        None => self.clear_handler_failures(&session.id, &task.name).await?,
      }
      return Ok(TaskRunResult { session_id: session.id, thread_id: None });
    }
    let executor: Arc<dyn SequenceExecutor> = self.tasks.adapter.clone();
    let first_step = task
      .steps
      .as_ref()
      .and_then(|steps| steps.first())
      .expect("a scheduled-step run has a first step");
    let configured_backend =
      steps::step_backend_id(first_step.backend.as_deref(), &session.backend);
    // A pool fire selects its member now, and the fire's child keeps the pool id as its backend while its run runs on
    // that member. A pool with no selectable member ends the fire here, with the error posted to the bound session.
    let session_backend =
      cfg.backends.pool(&configured_backend).is_some().then_some(configured_backend.as_str());
    let option =
      match steps::select_step_member(&self.tasks.pool, &cfg, &configured_backend, &[], false)? {
        StepMember::Selected(option) => option,
        StepMember::Exhausted(message) => {
          fire_log::refused_if(scheduled, &task.name, &firing, &isoformat_text(&now)?, &message);
          self.post_fire_error(&session, &message, true).await?;
          self.record_bound_fire(&session, &task, now, "failed").await?;
          return Ok(TaskRunResult { session_id: session.id, thread_id: None });
        }
      };
    let backend = option.id.clone();
    let model = steps::option_model(&option);
    let (leaf, run, first_prompt) = self
      .register_steps_work(&task, &session, &firing, session_backend, &backend, model.as_deref())
      .await?;
    self.record_bound_fire(&session, &task, now, "delivered").await?;
    if scheduled {
      let delay = FireDelay::decided(parse_instant(&firing)?, None, &timing);
      fire_log::delivered(&task.name, &firing, &isoformat_text(&now)?, false, &delay);
      let first_prompt = with_sentence(first_prompt, delay.late_sentence().as_deref());
      let executor = Arc::clone(&executor);
      let leaf_id = leaf.id.clone();
      let run_id = run.id.clone();
      let task_name = task.name.clone();
      let owner_ref = firing_ref(&task.name, &firing);
      let boundary = crate::boundary::subscribe_boundary(&leaf_id, &owner_ref);
      let features = Arc::clone(&self.features);
      tokio::spawn(async move {
        match executor.launch_and_settle(&leaf_id, &run_id, Some(first_prompt.as_str())).await {
          Ok(settlement) if settlement.withheld.is_none() => {
            // A steps fire keeps its task alive until the step boundary reports the chain settled.
            wait_for_steps_boundary(boundary).await;
            crate::boundary::remove_boundary(&leaf_id, &owner_ref);
          }
          Ok(_) => crate::boundary::remove_boundary(&leaf_id, &owner_ref),
          Err(error) => {
            crate::boundary::remove_boundary(&leaf_id, &owner_ref);
            let error = anyhow::Error::from(error);
            tracing::error!(task = %task_name, error = %chain_text(&features, &error), "scheduled_round_failed");
          }
        }
      });
    } else {
      executor.launch(&leaf.id, &run.id, Some(first_prompt.as_str())).await?;
    }
    Ok(TaskRunResult { session_id: session.id, thread_id: None })
  }

  /// Post a fire's refusal to the bound session as an error, so the user reads why nothing ran. A quota refusal also
  /// carries the quota flag.
  async fn post_fire_error(
    &self,
    session: &SessionMetadata,
    message: &str,
    quota_exhausted: bool,
  ) -> anyhow::Result<()> {
    let mut event = json!({"type": event_types::ASSISTANT_ERROR, "content": message});
    if quota_exhausted {
      event[event_types::QUOTA_EXHAUSTED] = json!(true);
    }
    self.features.store.persist_and_broadcast(&session.id, event).await?;
    Ok(())
  }

  /// Register the worker leaf and its run of one steps fire, whose chain starts with the first step's prompt.
  #[allow(clippy::too_many_arguments)]
  async fn register_steps_work(
    &self,
    task: &ScheduledTaskConfig,
    parent: &SessionMetadata,
    firing: &str,
    session_backend: Option<&str>,
    backend: &str,
    model: Option<&str>,
  ) -> anyhow::Result<(SessionMetadata, RunRecord, String)> {
    if parent.profile != TaskProfile::Manager {
      anyhow::bail!(
        "scheduled task '{}' cannot create a worker leaf under {}: the parent is not a manager task",
        task.name,
        parent.id
      );
    }
    let first_step = task
      .steps
      .as_ref()
      .and_then(|steps| steps.first())
      .expect("a scheduled-step run has a first step");
    let prompt = rounds::scheduled_step_prompt(
      first_step.prompt.as_deref().expect("validated scheduled steps have prompt text"),
      task.repo.as_deref(),
    )?;
    let leaf = self
      .features
      .store
      .create_task(
        CreateTask {
          request_id: round_request_id(&task.name, firing),
          task_parent_id: Some(parent.id.clone()),
          profile: TaskProfile::Worker,
          task: Some(TaskSpec {
            goal: format!("{} steps\n\n{}", task.name, expected_outputs::NONE_SECTION),
            repo_path: task.repo.clone(),
            base_branch: None,
            task_type: None,
            keep_worktree: false,
            cold_read: None,
            approver: TaskApprover::User,
            improve_host: None,
            needs_images: false,
            force_push_branch: None,
          }),
          name: Some(format!("{} · {}", task.name, firing)),
          backend: session_backend.map(str::to_string),
          group: None,
          session_id: None,
        },
        TaskCaller::System,
        Map::new(),
      )
      .await?;
    if session_backend.is_some() {
      let guard = self.features.store.control_lock().await;
      self
        .features
        .store
        .update_task_slot_fields_locked(
          &guard,
          &leaf.id,
          charliebot_agents::model_pool::OWNER,
          Map::from_iter([(
            charliebot_agents::model_pool::POOL_MEMBER_FIELD.to_string(),
            json!(backend),
          )]),
        )
        .await?;
    }
    let run_request = format!("{}:step:0", firing_ref(&task.name, firing));
    let run_id = charliebot_store::control_events::stable_run_id(&leaf.id, &run_request);
    let record = RunRecord {
      charliebot_home: None,
      id: run_id,
      session_id: leaf.id.clone(),
      kind: RunKind::ScheduledStep,
      input_event_ids: Vec::new(),
      task_spec_hash: None,
      task_spec_ref: None,
      prompt_snapshot_ref: None,
      retry_of_run_id: None,
      review_of_run_id: None,
      backend: Some(backend.to_string()),
      model: model.map(str::to_string),
      native_session_id: None,
      pid: None,
      pid_start: None,
      started_at: None,
      ended_at: None,
      exit_code: None,
      error: None,
      repo_path: task.repo.clone(),
      base_branch: None,
      branch_name: None,
      worktree_path: None,
      work_commits: None,
      review_start_sha: None,
      force_push_start_sha: None,
      sequence_ref: Some(SequenceRef {
        kind: SEQUENCE_KIND.to_string(),
        owner_ref: firing_ref(&task.name, firing),
        position: 0,
      }),
      raw_log_ref: None,
      events_ref: None,
      result_ref: None,
      claimed_at: None,
      held_since: None,
      output_keys: Vec::new(),
      extra: Map::new(),
    };
    let record = {
      let guard = self.features.store.control_lock().await;
      self
        .features
        .store
        .register_run_locked(&guard, &leaf.id, record, Some(prompt.as_str()))
        .await?
    };
    Ok((leaf, record, prompt))
  }

  /// The session a task's file binds, which must exist. A prompt task's session must be a manager.
  async fn bound_session(&self, task: &ScheduledTaskConfig) -> anyhow::Result<SessionMetadata> {
    let session_id = task
      .session_id
      .as_deref()
      .ok_or_else(|| anyhow::anyhow!("scheduled task '{}' has no session binding", task.name))?;
    let meta = self.features.store.load_meta(session_id).await?.ok_or_else(|| {
      anyhow::anyhow!("scheduled task '{}' bound session {session_id} does not exist", task.name)
    })?;
    if task.is_prompt() && meta.profile != TaskProfile::Manager {
      anyhow::bail!(
        "scheduled task '{}' binds task {session_id}, which is not a manager",
        task.name
      );
    }
    Ok(meta)
  }

  /// The bound session of a fire that runs: it exists, is a manager when the task is a prompt task, and is open.
  async fn fireable_binding(&self, task: &ScheduledTaskConfig) -> anyhow::Result<SessionMetadata> {
    let meta = self.bound_session(task).await?;
    if self.features.store.task_state(&meta.id)? != "open" {
      anyhow::bail!("scheduled task '{}' bound task {} is archived", task.name, meta.id);
    }
    Ok(meta)
  }

  /// Records a fire on the bound session's slot in one update: its time, its cron and its status, so the slot never
  /// pairs the fire's time with an earlier status. An admitted prompt fire and a started steps run are `delivered`.
  async fn record_bound_fire(
    &self,
    session: &SessionMetadata,
    task: &ScheduledTaskConfig,
    now: DateTime<Utc>,
    last_run_status: &str,
  ) -> anyhow::Result<()> {
    let timezone = task.timezone.parse::<Tz>()?;
    let now = isoformat_text(&now.with_timezone(&timezone))?;
    let values = json!({LAST_SCHEDULED_RUN: now, LAST_SCHEDULED_CRON: task.cron, LAST_RUN_STATUS: last_run_status});
    update_task_slot(&self.features, &session.id, &task.name, values).await?;
    Ok(())
  }

  async fn update_status(
    &self,
    session_id: &str,
    task_name: &str,
    status: &str,
  ) -> anyhow::Result<()> {
    update_task_slot(&self.features, session_id, task_name, json!({LAST_RUN_STATUS: status})).await
  }

  pub(crate) async fn run_now(&self, name: &str) -> Result<TaskRunResult, RunError> {
    let cfg = self.features.config.get().map_err(|error| RunError::Failed(error.to_string()))?;
    let snapshot = loader::load_snapshot(&self.features, &cfg)
      .map_err(|error| RunError::Failed(error.to_string()))?;
    let task = snapshot
      .tasks
      .into_iter()
      .find(|task| task.name == name)
      .ok_or_else(|| RunError::Missing(name.to_string()))?;
    // A prompt task's input queues behind the turn that runs now, so only a steps task refuses a round in flight.
    if let Some(session_id) = task.session_id.as_deref()
      && !task.is_prompt()
      && let Some(round) = rounds::round_in_flight(&self.features, &task, session_id, &cfg)
        .map_err(|error| RunError::Failed(format!("{error:#}")))?
    {
      return Err(RunError::RoundInFlight { task: name.to_string(), round });
    }
    // The same freshness check as a scheduled tick: a manual fire never runs from a prompt checkout behind its origin.
    if let Some(reason) =
      checkout_freshness::stale_refusal(&task, &self.features.services.repo_root)
        .await
        .map_err(|error| RunError::Failed(format!("{error:#}")))?
    {
      return Err(RunError::Failed(reason));
    }
    let cfg = cfg.as_ref().clone();
    if task.handler.is_some() {
      return self.run_handler_now(name, task, cfg).await;
    }
    // Every run-now runs detached, so a caller that disconnects does not cut the fire short: a prompt's input is stored
    // before its work ends, and a steps round is launched by the same path.
    let scheduler = self.clone();
    let fire = async move {
      scheduler.execute_task(task, None, false, cfg, TickTiming::at(Utc::now())).await
    };
    match self.fire_runs.run_detached(&self.features.services.startup_stop, fire).await {
      Ok(WaitedRun::Answered(result)) => {
        result.map_err(|error| RunError::Failed(format!("{error:#}")))
      }
      Ok(WaitedRun::Cut) => Err(RunError::Stopping(RUN_NOW_CUT.to_string())),
      Err(Refused::Stopping) => Err(RunError::Stopping(RUN_NOW_NOT_STARTED.to_string())),
      Err(Refused::InFlight { firing }) => {
        unreachable!("a detached run-now marks no name in flight: {firing}")
      }
    }
  }
}

/// The HTTP result of one manual fire.
pub struct TaskRunResult {
  /// The bound node that received the fire.
  pub session_id: String,
  /// The worker run id, absent for master and handler modes.
  pub thread_id: Option<String>,
}

/// The 503 details of a run-now the stop kept from starting or cut while it ran: the run did not finish, it is not
/// started again by itself, and the caller can ask again once the server is back.
const RUN_NOW_NOT_STARTED: &str = "the server is stopping, so the run did not start; \
                                 send the request again once the server is back";
const RUN_NOW_CUT: &str = "the server stopped before the run ended; the run is not started \
                           again by itself, so send the request again once the server is back";

/// Whether the manual fire could resolve its service and task.
pub enum RunError {
  /// Scheduler service has not started.
  /// No valid task by this name exists.
  Missing(String),
  /// A round of the task is still in flight; `round` names its worker session.
  RoundInFlight { task: String, round: String },
  /// A handler run of the task is still in flight; `firing` names the firing that run serves.
  HandlerInFlight { task: String, firing: String },
  /// The server is stopping: the run did not start or the stop cut it in flight; `detail` says which and that the
  /// caller can ask again once the server is back.
  Stopping(String),
  /// The task fire failed visibly.
  Failed(String),
}

/// One task fired now through the scheduler the feature registered.
pub async fn run_task_now(
  scheduler: &CronScheduler,
  name: &str,
) -> Result<TaskRunResult, RunError> {
  scheduler.run_now(name).await
}

/// A string key of one task's entry in the session's schedule slots.
fn task_slot_string(session: &SessionMetadata, task_name: &str, key: &str) -> Option<String> {
  session
    .extra
    .get(TASK_SCHEDULE_SLOTS)?
    .get(task_name)?
    .get(key)
    .and_then(Value::as_str)
    .map(str::to_string)
}

async fn wait_for_steps_boundary(mut boundary: Receiver<BoundaryNotice>) {
  loop {
    let notice = *boundary.borrow_and_update();
    if notice.state.is_settled() {
      return;
    }
    if boundary.changed().await.is_err() {
      return;
    }
  }
}

/// The sessions that an enabled task binds with a valid cron, as of `now`. The task files load once per call, and a file
/// that fails to load is logged as the tick logs it. A task whose binding or cron fails is logged and names no session.
/// The read takes no session history, so a named session may be closed: the caller checks that the session is open.
pub(crate) fn sessions_with_next_fire(
  features: &Arc<FeatureContext>,
  now: UtcDateTime,
) -> anyhow::Result<HashSet<String>> {
  let cfg = features.config.get()?;
  let snapshot = loader::load_snapshot(features, &cfg)?;
  for error in &snapshot.errors {
    tracing::warn!(task = %error.name, error = %error.error, "scheduler_invalid_task_skipped");
  }
  let mut bound = HashSet::new();
  let enabled_tasks = snapshot.tasks.iter().filter(|task| task.enabled);
  for task in enabled_tasks {
    let Some(session_id) = task.session_id.as_deref() else { continue };
    match next_fire_iso(&task.cron, &task.timezone, now) {
      Ok(_) => {
        bound.insert(session_id.to_string());
      }
      Err(error) => {
        tracing::error!(task = %task.name, error = %chain_text(features, &error), "scheduler_task_error")
      }
    }
  }
  Ok(bound)
}

#[cfg(test)]
mod tests;
