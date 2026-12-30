//! The manager-run adapter that connects durable task inputs to the existing master queue.

mod after_run;
mod blocked_report;
mod conditions_check_run;
mod context;
mod disk;
mod empty_review;
mod failover;
mod held_reason;
mod held_runs;
mod launch;
mod launch_decision;
mod launch_not_found;
mod launch_timing;
mod launch_types;
mod manager_continuation;
mod model;
mod model_alert;
mod outside_stop;
mod process_identity;
mod prompt_retry;
mod quota_fallback;
mod reopen;
mod reservation;
mod review_spawn;
mod run_end;
mod run_turns;
mod start_refusal;
mod support;
mod wake;
mod worker_finalize;
mod worker_follow;

use quota_fallback::{Route, TurnState};

pub use disk::{FreeDiskProbe, free_disk_gib, is_out_of_space_error};
#[cfg(test)]
use disk::{free_disk_gib_from_statvfs, nearest_existing_ancestor};
pub use launch_types::LaunchSettlement;
pub(crate) use outside_stop::replayed_reboot_cut;
pub use wake::{apply_sequence_wake_duties, native_continuation_matches};

use model::*;
pub(crate) use model::{DeferredLanding, ReviewSpawnOutcome};
pub use model::{
  RUN_END_LANDING_RETRY_INTERVAL, TaskExecutionAdapter, closed_task_stop_request_id,
};
#[cfg(feature = "test-hooks")]
pub use model::{RunEndGate, RunEndPoint};
pub(crate) use support::canonical_task_spec_text;
use support::*;
pub(crate) use worker_follow::{ResumeWait, WorkerResume};

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use charliebot_agents::backend_pool::BackendPool;
use charliebot_agents::foreground::{SESSION_CGROUP_ENV, session_cgroup_dir};
use charliebot_agents::launch_loop;
use charliebot_agents::model_pool::{self, TurnStart};
use charliebot_core::cgroup::system_cgroup_base_dir;
use charliebot_core::config::BackendOption;
use charliebot_core::event_types;
use charliebot_core::home::CHARLIEBOT_HOME_ENV;
use charliebot_core::run_token::{RUN_TOKEN_ENV, RunTokenClaims, sign_run_token};
use charliebot_core::step_laps::{lap, lap_with};
use charliebot_services::backend::Env;
use charliebot_services::hooks::FeatureContext;
use charliebot_services::sequence::{SequenceExecutor, SequenceLaunchSettlement};
use charliebot_store::ChatEvent;
use charliebot_store::compact::CompactValue;
use charliebot_store::live_append;
use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
use charliebot_store::run_records::{
  self, OBSERVATION_EVENTS_REF, OBSERVATION_MODEL, OBSERVATION_NATIVE_SESSION_ID,
  OBSERVATION_RAW_LOG_REF, OBSERVATION_RESULT_REF, RunKind, RunOutcome, RunOutcomeKind, RunRecord,
};
use charliebot_store::{ControlGuard, StoreError, StoreResult};
use futures_util::future::BoxFuture;
use serde_json::{Map, Value, json};
use tokio::sync::Notify;
use tokio::sync::watch::{self, Sender};

use crate::completion::TaskCompletion;
use crate::dispatch::{DispatchExecutor, Dispatcher};
use crate::git;
use crate::handoff::{self};
use crate::kept_worktree_detach;
use crate::master_queue::{MasterQueue, SessionCallbacks, TaskTreeActivityFn};
use crate::master_state::TaskFinishCallback;
use crate::push_guard_env;
use crate::run_error;
use crate::spawner_backends;
use crate::worker_idle_compaction::DrivesFn;

impl TaskExecutionAdapter {
  /// Whether this server is letting go of its launches on its way down. A wait that fails now says nothing about
  /// the run it waited for.
  pub fn is_letting_go(&self) -> bool {
    self.launches.lock().expect("task execution launch state is not poisoned").let_go
  }
}

/// Whether the let-go has begun, with every launch aborted (`let_go_launches`). Integration tests release a held launch
/// only after this, so the release never precedes the abort.
#[cfg(feature = "test-hooks")]
impl TaskExecutionAdapter {
  pub fn launches_let_go_for_test(&self) -> bool {
    self.launches.lock().expect("task execution launch state is not poisoned").let_go
  }

  /// Whether this process still drives a run of `session_id`. The integration tests read it through this name.
  pub fn drives_a_run_of_for_test(&self, session_id: &str) -> bool {
    self.drives_session(session_id)
  }
}

#[cfg(test)]
impl TaskExecutionAdapter {
  /// Marks a run of `session_id` as in flight, as a launch does, so `drives_session` reports the session driven.
  pub(crate) fn mark_driven_for_test(&self, session_id: &str) {
    self
      .launches
      .lock()
      .expect("task execution launch state is not poisoned")
      .inflight
      .insert((session_id.to_string(), "driven-run".to_string()));
  }
}

/// Whether the launch state's in-flight launches or the recovery's resume follows drive a run of `session_id`.
fn drives_session_in(
  launches: &Mutex<LaunchState>,
  recovery: &RecoveryState,
  session_id: &str,
) -> bool {
  let of_node = |(session, _): &LaunchKey| session == session_id;
  launches.lock().expect("task execution launch state is not poisoned").inflight.iter().any(of_node)
    || recovery
      .resume_follows
      .lock()
      .expect("resume follow set is not poisoned")
      .iter()
      .any(of_node)
}

impl TaskExecutionAdapter {
  /// Whether this process still drives a run of `session_id` (`drives_run` over the node's runs). A run's terminal fact
  /// lands before its after-run chain, which reports to the parent, so a reader of the chain's results waits for false.
  pub(crate) fn drives_session(&self, session_id: &str) -> bool {
    drives_session_in(&self.launches, &self.recovery, session_id)
  }

  /// `drives_session` as a closure that owns its launch state, for a start gate that outlives the adapter's borrow.
  pub(crate) fn drives_session_fn(&self) -> DrivesFn {
    let launches = Arc::clone(&self.launches);
    let recovery = Arc::clone(&self.recovery);
    let drives: DrivesFn =
      Arc::new(move |session_id: &str| drives_session_in(&launches, &recovery, session_id));
    drives
  }

  /// Build the adapter that dispatches manager turns on `queue`.
  pub fn new(
    features: Arc<FeatureContext>,
    pool: Arc<BackendPool>,
    completion: Arc<TaskCompletion>,
    queue: Arc<MasterQueue>,
    dispatch: Arc<Dispatcher>,
  ) -> Self {
    Self {
      features,
      pool,
      completion,
      queue,
      dispatch,
      launches: Arc::new(Mutex::new(LaunchState::default())),
      held_run_pass: Arc::new(tokio::sync::Mutex::new(())),
      recovery: Arc::new(RecoveryState::default()),
      quota_failures: Arc::new(Mutex::new(HashMap::new())),
      quota_waits: Arc::new(Mutex::new(HashMap::new())),
      quota_wake: Arc::new(Notify::new()),
      #[cfg(feature = "test-hooks")]
      quota_clock: Arc::new(Mutex::new(None)),
      failover_left: Arc::new(Mutex::new(HashMap::new())),
      free_disk: Arc::new(free_disk_gib),
    }
  }

  /// The adapter with `probe` as its free-space reading in place of the filesystem's. A test stack sets it to hold runs
  /// at a reading it chooses.
  pub fn with_free_disk_probe(mut self, probe: FreeDiskProbe) -> Self {
    self.free_disk = probe;
    self
  }

  /// Reserve one fresh input batch or schedule one queued run.
  pub async fn call(
    &self,
    session_id: &str,
    pending_inputs: &[ChatEvent],
    launch_run_id: Option<&str>,
  ) -> StoreResult<Option<String>> {
    // A stop begun before this reservation launches nothing: the input stays pending for the next start to dispatch.
    if self.features.services.startup_stop.is_cancelled() {
      return Ok(None);
    }
    let route = self
      .route_of_dispatch(session_id, !pending_inputs.is_empty(), launch_run_id)
      .await
      .map_err(|error| StoreError::invalid(format!("{error:#}")))?;
    let mut own_member = None;
    let fallback = match route {
      Some(Route::Wait(wait)) => {
        self
          .begin_wait(session_id, &wait)
          .await
          .map_err(|error| StoreError::new(format!("{error:#}")))?;
        return Ok(None);
      }
      Some(Route::Fallback(fallback)) => {
        self.end_wait(session_id);
        Some(fallback)
      }
      Some(Route::Own(member)) => {
        self.end_wait(session_id);
        own_member = member;
        None
      }
      None => None,
    };
    lap("route");
    let mut scheduled = None;
    let mut member_event: Option<ChatEvent> = None;
    // A manager's turn-start switch persists its intent under the control lock and records its event after the lock,
    // once the handoff is assembled outside it.
    let mut switch_intent: Option<(SessionMetadata, Value)> = None;
    // An Auto set with no selectable member ends the turn here, after the end of this lock. The flag marks a single-model
    // worker, whose failure goes to its parent; a pool-bound worker keeps the turn's own error.
    let mut exhausted_turn: Option<(String, String, bool)> = None;
    // A turn start that changes an Auto session's member records its event: a worker's under the control lock, and a
    // manager's after its handoff is assembled. The turn start loads no log and waits for no aggregator build, which
    // feeds the whole live log.
    let live_epoch = self.features.store.live_aggregator_epoch(session_id);
    self.features.store.warm_node_state(session_id)?;
    // A new worker run may continue a review, which the parent's reports decide. They are read before the lock.
    let parent_reports = match launch_run_id {
      None => self.read_parent_reports_before_lock(session_id).await?,
      Some(_) => None,
    };
    lap("parent_reports");
    // A turn start may leave the session's login on an old usage reading, so that login is read again first, outside
    // the lock. A failure here leaves the stored reading, and the turn start below reports what is wrong with it.
    if fallback.is_none() && own_member.is_none() {
      let read = async {
        let cfg = self.features.config.get()?;
        let meta = self.features.store.load_task_meta(session_id).await?;
        model_pool::refresh_before_move(&self.pool, &cfg, &meta, self.quota_now()).await
      };
      if let Err(error) = read.await {
        tracing::warn!(target: "charliebot_tasks", session_id, error = %format!("{error:#}"), "usage_read_skipped");
      }
      lap("usage_read");
    }
    // A changed batch names a different run. Release both locks before reserving that run, before
    // changing the pool member, registering a record or claiming any input.
    let run_lists = self.features.store.hold_session_run_lists(session_id);
    let run_id;
    loop {
      let Some(predicted) = self.predicted_run_id(session_id, launch_run_id)? else {
        return Ok(None);
      };
      let _run_lock = self.features.store.run_lock(session_id, &predicted).await;
      let lock_holder = self.features.store.control_lock_holder();
      let guard =
        self.features.store.control_lock_after_tree_index_with_facts(&[session_id]).await?;
      lap_with("lock", lock_holder);
      let mut meta = self.features.store.load_task_meta(session_id).await?;
      let state = self.features.store.node_state(session_id)?;
      if state.task_state()? != "open" {
        return Ok(None);
      }
      // An improve loop launches the run that takes its worker's trigger input, so a dispatch starts none until the
      // worker's task is closed.
      if launch_run_id.is_none()
        && meta.profile == TaskProfile::Worker
        && state.task()?.close_events.is_empty()
        && pending_inputs.iter().any(|event| {
          event.get("type").and_then(CompactValue::as_str) == Some(event_types::SCHEDULED_TRIGGER)
        })
        && self
          .features
          .store
          .list_run_records_sync(session_id)?
          .iter()
          .any(|run| run.kind == RunKind::Iteration)
      {
        return Ok(None);
      }
      if let Some(launch_run_id) = launch_run_id {
        let run =
          self.features.store.read_run_sync(session_id, launch_run_id)?.ok_or_else(|| {
            StoreError::not_found(run_records::run_not_found_in_task_text(
              launch_run_id,
              session_id,
            ))
          })?;
        if state.runs.terminal_outcome(&run.id)?.is_some()
          || run.pid.is_some()
          || state.runs.stop_requested(&run.id, None)
        {
          return Ok(None);
        }
        if run.kind == RunKind::ManagerTurn
          && run.input_event_ids.is_empty()
          && !pending_inputs.is_empty()
        {
          self.dispatch.claim_input_batch_locked(&guard, session_id, &run.id, None)?;
        } else if run.kind == RunKind::ManagerTurn
          && run.input_event_ids.is_empty()
          && self.features.store.closed_ancestor_blocker(session_id)?.is_none()
        {
          // A queued manager turn with no input is void. Under a closed ancestor it reserves instead, so its launch
          // path withholds and stops it.
          tracing::info!(target: "charliebot_tasks", session_id, run_id = %run.id, "queued_run_void_reservation");
          return Ok(None);
        }
        if run.kind == RunKind::ManagerTurn {
          let cfg =
            self.features.config.get().map_err(|error| StoreError::new(error.to_string()))?;
          let recorded = run.backend.as_deref().unwrap_or_default();
          if let Some(fallback) = &fallback {
            self.features.store.set_queued_run_backend_locked(
              &guard,
              session_id,
              &run.id,
              &fallback.member,
              &fallback.model,
            )?;
          } else if let Some(own) = &own_member {
            self.features.store.set_queued_run_backend_locked(
              &guard,
              session_id,
              &run.id,
              &own.member,
              &own.model,
            )?;
            if cfg.backends.pool(&meta.backend).is_some() {
              model_pool::set_current_member(&self.features, session_id, &own.member)
                .await
                .map_err(|error| StoreError::new(format!("{error:#}")))?;
            }
          } else if !recorded.is_empty()
            && !quota_fallback::is_own(
              &cfg,
              &model_pool::session_backend_id_or_default(&cfg, &meta)
                .map_err(|error| StoreError::invalid(error.to_string()))?,
              recorded,
            )
          {
            // The queued run was routed to the default pool before the own backend recovered.
            match model_pool::start_turn(
              &self.features,
              &self.pool,
              &cfg,
              &mut meta,
              self.quota_now(),
            )
            .await
            .map_err(|error| StoreError::invalid(error.to_string()))?
            {
              TurnStart::Exhausted(_) => {}
              turn => {
                let (backend, model) =
                  spawner_backends::resolve_session_default_backend_model(&cfg, &meta)
                    .map_err(|error| StoreError::invalid(error.to_string()))?;
                self.features.store.set_queued_run_backend_locked(
                  &guard,
                  session_id,
                  &run.id,
                  &backend,
                  model.as_deref().unwrap_or_default(),
                )?;
                if let TurnStart::Changed(change) = turn {
                  let intent = change.event();
                  handoff::write_pending_switch(
                    &self.features.store.run_dir(session_id, &run.id),
                    &intent,
                  )
                  .map_err(|error| StoreError::new(format!("{error:#}")))?;
                  switch_intent = Some((meta.clone(), intent));
                }
              }
            }
          }
        }
        run_id = run.id;
      } else {
        let pending_now = self.dispatch.claimable_turn_inputs(session_id)?;
        if pending_now.is_empty() {
          return Ok(None);
        }
        if reservation::dispatch_run_id(session_id, &pending_now) != predicted {
          guard.release().await?;
          continue;
        }
        let cfg = self.features.config.get().map_err(|error| StoreError::new(error.to_string()))?;
        // Turn start runs before the run is built, so the run records the member this turn runs on. A turn on the
        // default pool leaves the session's own member as it is.
        let (change, exhausted) = match &fallback {
          Some(_) => (None, None),
          None => match model_pool::start_turn(
            &self.features,
            &self.pool,
            &cfg,
            &mut meta,
            self.quota_now(),
          )
          .await
          .map_err(|error| StoreError::invalid(error.to_string()))?
          {
            TurnStart::Kept => (None, None),
            TurnStart::Changed(change) => (Some(change), None),
            TurnStart::Exhausted(message) => (None, Some(message)),
          },
        };
        lap("member");
        let (backend, model) = match (&fallback, &exhausted) {
          (Some(fallback), _) => (fallback.member.clone(), Some(fallback.model.clone())),
          (None, Some(_)) => (String::new(), None),
          (None, None) => spawner_backends::resolve_session_default_backend_model(&cfg, &meta)
            .map_err(|error| StoreError::invalid(error.to_string()))?,
        };
        run_id = predicted;
        if self.features.store.read_run_sync(session_id, &run_id)?.is_none() {
          let run = if meta.profile == TaskProfile::Manager {
            let mut run = manager_run_record(session_id, &run_id, &backend, model.as_deref());
            if exhausted.is_some() {
              // The turn never names a member: it ends with the exhausted error.
              run.backend = meta
                .extra(model_pool::POOL_MEMBER_FIELD)
                .and_then(Value::as_str)
                .map(str::to_string);
            }
            run
          } else {
            let mut run = worker_run_record(session_id, &run_id, &backend, model.as_deref());
            self
              .inherit_worker_continuation_after(&meta, &mut run, parent_reports.as_ref())
              .await?;
            run
          };
          let task_spec = canonical_task_spec_text(meta.task.as_ref())?;
          // The record stores what the reads decided, and a later start launches it without reading again.
          guard.check_reads()?;
          self
            .features
            .store
            .register_run_locked(&guard, session_id, run, task_spec.as_deref())
            .await?;
        }
        match self.dispatch.claim_input_batch_locked(&guard, session_id, &run_id, None) {
          Ok(bound) if !bound.is_empty() => {}
          Ok(_) => {
            return Err(StoreError::new(format!(
              "dispatch reserved run {run_id} against a batch that vanished within one lock hold ({session_id})"
            )));
          }
          Err(StoreError::Conflict(blockers)) => {
            tracing::info!(target: "charliebot_tasks", session_id, run_id, error = %blockers.join("; "), "dispatch_reservation_contested");
            return Ok(None);
          }
          Err(error) => return Err(error),
        }
        if let Some(change) = change {
          if meta.profile == TaskProfile::Manager {
            let intent = change.event();
            let run_dir = self.features.store.run_dir(session_id, &run_id);
            handoff::write_pending_switch(&run_dir, &intent)
              .map_err(|error| StoreError::new(format!("{error:#}")))?;
            switch_intent = Some((meta.clone(), intent));
          } else {
            member_event = Some(
              self.features.store.append_control_fact(&guard, session_id, change.event()).await?,
            );
          }
        }
        if let Some(message) = exhausted {
          let single_model_worker =
            meta.profile == TaskProfile::Worker && cfg.backends.pool(&meta.backend).is_none();
          exhausted_turn = Some((run_id.clone(), message, single_model_worker));
        }
      }
      if exhausted_turn.is_none() {
        let key = (session_id.to_string(), run_id.clone());
        let mut state = self.launches.lock().expect("task execution launch state is not poisoned");
        if !state.inflight.contains(&key) {
          state.inflight.insert(key.clone());
          let (sender, _) = watch::channel(None);
          state.settlements.insert(key.clone(), sender);
          scheduled = Some(key);
        }
      }
      if let Err(error) = guard.release().await {
        if let Some(key) = &scheduled {
          self.release_launch(key);
        }
        return Err(error);
      }
      break;
    }
    drop(run_lists);
    lap("reserve");
    if let Some((meta, intent)) = switch_intent {
      match self.record_turn_start_switch(&meta, &run_id, &intent).await {
        Ok((_, event)) => member_event = Some(event),
        Err(error) => {
          if let Some(key) = &scheduled {
            self.release_launch(key);
          }
          return Err(error);
        }
      }
    }
    if let Some(event) = member_event {
      live_append::announce_without_cold_build(
        &self.features.store,
        session_id,
        &event,
        live_epoch,
      )
      .await?;
    }
    if launch_run_id.is_none() && exhausted_turn.is_none() {
      self.note_own_backend(session_id, TurnState::Runs).await;
    }
    lap("record");
    if let Some(fallback) = &fallback
      && let Some((_, scheduled_run)) = &scheduled
    {
      let meta = self.features.store.load_task_meta(session_id).await?;
      self
        .announce_fallback(&meta, scheduled_run, fallback)
        .await
        .map_err(|error| StoreError::new(format!("{error:#}")))?;
    }
    if let Some((run_id, message, single_model_worker)) = exhausted_turn {
      // The turn ends with this one error and its input is consumed: the retry the user would resend has no member
      // to run on either. The run lands terminal first, so no reader mistakes it for one waiting to launch.
      let mut outcome = RunOutcome::new(RunOutcomeKind::Failed);
      outcome.error = Some(message.clone());
      self.dispatch.finish_run(session_id, &run_id, outcome).await?;
      self
        .features
        .store
        .persist_and_broadcast(
          session_id,
          json!({
            "type": event_types::ASSISTANT_ERROR,
            "content": message.clone(),
            event_types::QUOTA_EXHAUSTED: true,
          }),
        )
        .await?;
      self.features.store.mark_unread(session_id).await?;
      self
        .report_lost_trigger(session_id, &run_id, &message)
        .await
        .map_err(|error| StoreError::new(format!("{error:#}")))?;
      if single_model_worker {
        // The parent learns the model and its recovery time from the same report a run's failure sends.
        let run = self.features.store.read_run_sync(session_id, &run_id)?.ok_or_else(|| {
          StoreError::not_found(run_records::run_not_found_in_task_text(&run_id, session_id))
        })?;
        self
          .report_failure_to_parent(
            session_id,
            &run,
            RunOutcomeKind::Failed.as_str(),
            Some(&message),
          )
          .await
          .map_err(|error| StoreError::new(format!("{error:#}")))?;
      }
      // The lock is released, so a slow owner message delays no other write.
      self.note_own_backend(session_id, TurnState::Failed).await;
      return Ok(Some(run_id));
    }
    if let Some(key) = scheduled {
      self.schedule_launch(key.0.clone(), key.1.clone(), None, None);
    }
    Ok(Some(run_id))
  }

  /// Whether a run of this session other than `run` works in `worktree_path` and has no terminal outcome yet.
  pub(crate) fn worktree_has_live_run(
    &self,
    session_id: &str,
    run: &RunRecord,
    worktree_path: &str,
  ) -> anyhow::Result<bool> {
    for other in self.features.store.list_run_records_sync(session_id)? {
      if other.id != run.id
        && other.worktree_path.as_deref() == Some(worktree_path)
        && !self.features.store.run_has_terminal_outcome(session_id, &other.id)?
      {
        return Ok(true);
      }
    }
    Ok(false)
  }

  async fn cleanup_worktree_if_delivered(
    &self,
    session_id: &str,
    run: &RunRecord,
  ) -> anyhow::Result<()> {
    let Some(meta) = self.features.store.load_meta(session_id).await? else { return Ok(()) };
    if meta.task.as_ref().is_some_and(|task| task.keep_worktree) {
      // The worktree stays for the process that needs it. Its branch is released once no other run of the task still
      // works in it: a run that a restart re-attached is live until it ends, and its checkout keeps the branch.
      if let Some(worktree_path) = run.worktree_path.as_deref()
        && !self.worktree_has_live_run(session_id, run, worktree_path)?
      {
        kept_worktree_detach::detach_kept_worktree(Path::new(worktree_path), &run.id).await;
      }
      return Ok(());
    }
    if self.features.store.task_state(session_id)? != "completed" {
      return Ok(());
    }
    // A worker's idle compaction runs in this worktree, so it ends before the worktree goes. A failure is logged here
    // and does not keep the worktree.
    if let Err(error) = self.features.hooks.settle_idle_compaction(session_id).await {
      tracing::warn!(target: "charliebot_tasks", session = %session_id, error = ?error, "worktree_cleanup_idle_compaction_failed");
    }
    let fields = Map::from_iter([
      (event_types::RUN_ID.to_string(), json!(run.id)),
      ("session".to_string(), json!(session_id)),
    ]);
    let run_dir = self.features.store.run_dir(session_id, &run.id);
    git::git_worktree_remove_reporting(
      run.repo_path.as_deref(),
      run.worktree_path.as_deref(),
      run.branch_name.as_deref(),
      &run.id,
      Path::new(&self.features.config.get()?.paths.worktree_dir),
      &run_dir,
      &fields,
      "Task worktree",
      "task_worktree_cleanup_failed",
      "task_worktree_remove_failed",
    )
    .await;
    Ok(())
  }

  /// The session callbacks of a manager turn, with the task-tree activity read the queue consults.
  pub(crate) fn turn_callbacks(&self) -> SessionCallbacks {
    let features = Arc::clone(&self.features);
    let tree_activity: TaskTreeActivityFn = Arc::new(move |id| {
      let activity = features.store.task_tree_activity(id)?;
      Ok((activity.has_running_tasks, activity.work_state))
    });
    self.queue.session_callbacks(
      Arc::clone(&self.features),
      Arc::clone(&self.completion),
      tree_activity,
    )
  }

  /// The finish recorder both manager-turn paths hand the master queue: it records the run's evidence, lands the
  /// terminal fact with the observed exit, and dispatches the node's pending inputs. It records the observation
  /// before persisting `master_done` and
  /// `run_finished` under the control lock. `ended_at` is the drain rule's end time for a turn that ended unseen; None
  /// keeps the observed write time.
  pub fn manager_finish_recorder(
    &self,
    meta: &SessionMetadata,
    run_id: &str,
    option: &BackendOption,
    raw_log: PathBuf,
    ended_at: Option<UtcDateTime>,
  ) -> TaskFinishCallback {
    let features = Arc::clone(&self.features);
    let dispatch = Arc::clone(&self.dispatch);
    let adapter = self.clone();
    let session_id = meta.id.clone();
    let run_id = run_id.to_string();
    let option = option.clone();
    let meta = meta.clone();
    Arc::new(move |native_session_id, exit_code, extras, done_event, run_error_text| {
      let features = Arc::clone(&features);
      let dispatch = Arc::clone(&dispatch);
      let adapter = adapter.clone();
      let session_id = session_id.clone();
      let run_id = run_id.clone();
      let option = option.clone();
      let meta = meta.clone();
      let raw_log = raw_log.clone();
      Box::pin(async move {
        let finished: anyhow::Result<bool> = async {
          // The finish recorder claims only the inputs the live Run delivered, as its persisted events name them, so a
          // queued message the live Run never took stays pending for the next turn.
          let delivered = features.store.run_turn_facts_sync(
            &session_id,
            &run_id,
            &[event_types::INPUT_DELIVERED],
          )?;
          let delivered = crate::midturn_delivery::delivered_input_ids(&delivered, &run_id);
          crate::midturn_delivery::claim_finish_inputs(
            dispatch.as_ref(),
            &meta,
            &run_id,
            RunKind::ManagerTurn,
            delivered,
            exit_code == 0,
          )
          .await?;
          features
            .store
            .record_observation(
              &session_id,
              &run_id,
              Map::from_iter([
                (OBSERVATION_NATIVE_SESSION_ID.to_string(), json!(native_session_id)),
                (
                  OBSERVATION_MODEL.to_string(),
                  json!(
                    extras
                      .get("model")
                      .and_then(Value::as_str)
                      .filter(|model| !model.is_empty())
                      .unwrap_or(&option.model)
                  ),
                ),
                (OBSERVATION_RAW_LOG_REF.to_string(), json!(raw_log.to_string_lossy())),
                (OBSERVATION_RESULT_REF.to_string(), json!(raw_log.to_string_lossy())),
              ]),
            )
            .await?;

          // The turn's end event is kept beside the run's logs, so a `master_done` fact lost to a
          // rolled-back sync can be restored verbatim on recovery.
          let done_path =
            features.store.run_dir(&session_id, &run_id).join(crate::prompts::DONE_EVENT_FILENAME);
          charliebot_core::fsutil::atomic_write_text(
            &done_path,
            &serde_json::to_string(&done_event)?,
          )
          .map_err(|error| anyhow::anyhow!("keeping the turn's done event: {error}"))?;

          // Fold the run facts and read the run's turn end outside the control lock. The in-lock reads fold only what
          // landed since, and the turn end is read again when the history moved.
          let _ = features.store.node_state(&session_id);
          let run_lock = features.store.run_lock(&session_id, &run_id).await;
          let turn_end = || {
            features.store.run_turn_facts_sync(&session_id, &run_id, &[event_types::MASTER_DONE])
          };
          let seen = features.store.history_identity(&session_id)?;
          let mut recorded = turn_end()?;
          let guard = features.store.control_lock_with_facts(&[&session_id]).await?;
          // A `master_done` this run already has — durable or still syncing — is not written twice: a
          // retried finish after a rolled-back sync finds the fact gone and persists it again.
          if features.store.history_identity(&session_id)? != seen {
            recorded = turn_end()?;
          }
          // The turn end is appended under the lock and announced after its release.
          let live_epoch = features.store.live_aggregator_epoch(&session_id);
          let append_done = |guard: &ControlGuard| {
            recorded
              .is_empty()
              .then(|| features.store.append_chat_event_locked(guard, &session_id, done_event))
              .transpose()
          };
          let announce_done = async |done: Option<ChatEvent>| match done {
            Some(done) => {
              let store = &features.store;
              live_append::announce_without_cold_build(store, &session_id, &done, live_epoch).await
            }
            None => Ok(()),
          };
          if features.store.run_has_terminal_outcome(&session_id, &run_id)? {
            let done = append_done(&guard)?;
            tracing::info!(
              target: "charliebot_tasks",
              session_id,
              run_id,
              "manager_finish_already_recorded"
            );
            guard.release().await?;
            announce_done(done).await?;
            return Ok(true);
          }
          let stop_requested = features.store.run_stop_requested(&session_id, &run_id)?;
          let kind = if stop_requested {
            RunOutcomeKind::Interrupted
          } else if exit_code == 0 {
            RunOutcomeKind::Success
          } else {
            RunOutcomeKind::Failed
          };
          let mut outcome = RunOutcome::new(kind);
          outcome.exit_code = Some(exit_code);
          outcome.ended_at = ended_at;
          outcome.error = run_error_text;
          let done = append_done(&guard)?;
          features.store.record_finish_locked(guard, &session_id, &run_id, outcome.clone()).await?;
          drop(run_lock);
          announce_done(done).await?;

          dispatch.finish_run(&session_id, &run_id, outcome).await?;
          // The failed run's terminal fact is durable, so the retry this switch registers points at a finished run.
          adapter.auto_quota_failover(&meta, &run_id, &extras).await?;
          Ok(true)
        }
        .await;
        charliebot_services::midturn_delivery::release_run(&run_id);
        if let Err(error) = finished {
          tracing::error!(
            target: "charliebot_tasks",
            session_id,
            run_id,
            error = %error,
            "run_finish_record_failed"
          );
          return Err(error);
        }
        // Inputs admitted during this turn waited for the serialized consumer; the turn's finish is what dispatches
        // their next run.
        dispatch.dispatch_pending(&session_id).await?;
        Ok(true)
      })
    })
  }

  /// Whether this process already drives `run_id`: its launch is in flight, or a resume follow holds it.
  pub(crate) fn drives_run(&self, session_id: &str, run_id: &str) -> bool {
    let key = (session_id.to_string(), run_id.to_string());
    self
      .launches
      .lock()
      .expect("task execution launch state is not poisoned")
      .inflight
      .contains(&key)
      || self
        .recovery
        .resume_follows
        .lock()
        .expect("resume follow set is not poisoned")
        .contains(&key)
  }

  pub(crate) fn child_env(
    &self,
    session_id: &str,
    run_id: &str,
    agent: &str,
    run: &RunRecord,
  ) -> StoreResult<Env> {
    let key = self
      .features
      .credentials
      .get()
      .map_err(|error| StoreError::new(error.to_string()))?
      .access_key()
      .map_err(|error| StoreError::new(error.to_string()))?
      .filter(|key| !key.is_empty())
      .ok_or_else(|| StoreError::new(
        "run-token signing requires credentials.yaml charliebot.access_key; agent child environments cannot be built without it",
      ))?;
    let token = sign_run_token(
      &RunTokenClaims {
        session_id: session_id.to_string(),
        run_id: run_id.to_string(),
        agent: if agent.is_empty() { "worker".to_string() } else { agent.to_string() },
      },
      &key,
    )
    .map_err(|error| StoreError::new(error.to_string()))?;
    let home = self
      .features
      .config
      .get()
      .map_err(|error| StoreError::new(error.to_string()))?
      .charliebot_home
      .clone();
    let mut env = Env::from([
      (launch_loop::SESSION_ID_ENV.to_string(), session_id.to_string()),
      (
        SESSION_CGROUP_ENV.to_string(),
        session_cgroup_dir(&system_cgroup_base_dir(), session_id).to_string_lossy().into_owned(),
      ),
      (RUN_TOKEN_ENV.to_string(), token),
      (CHARLIEBOT_HOME_ENV.to_string(), home.to_string_lossy().into_owned()),
    ]);
    let inherited_count = push_guard_env::inherited_config_count()
      .map_err(|error| StoreError::new(error.to_string()))?;
    push_guard_env::apply(&mut env, &home, run, inherited_count)
      .map_err(|error| StoreError::new(format!("{error:#}")))?;
    Ok(env)
  }
}

impl DispatchExecutor for TaskExecutionAdapter {
  fn launch<'a>(
    &'a self,
    session_id: &'a str,
    pending_inputs: &'a [ChatEvent],
    launch_run_id: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<Option<String>>> {
    Box::pin(async move {
      // The inputs stay pending for the continuation or for the dispatch that ends the cut run.
      if launch_run_id.is_none() {
        let runs = self.features.store.list_run_records_sync(session_id)?;
        for run in &runs {
          if self.owes_reboot_continuation(session_id, run, &runs)? {
            return Ok(None);
          }
        }
      }
      self.call(session_id, pending_inputs, launch_run_id).await
    })
  }

  fn run_succeeded(&self, session_id: &str, backend: Option<&str>) {
    if let Some(backend) = backend {
      self.note_answered(backend);
    }
    // The run's end stands whether or not the marker write lands, so a failure is logged and the finish goes on.
    if let Err(error) = self.clear_upstream_refusal(session_id) {
      tracing::error!(target: "charliebot_tasks", session_id, error = %error, "task_upstream_refusal_clear_failed");
    }
  }
}

impl SequenceExecutor for TaskExecutionAdapter {
  fn launch<'a>(
    &'a self,
    session_id: &'a str,
    run_id: &'a str,
    prompt: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<()>> {
    Box::pin(async move {
      self.claim_launch(session_id, run_id, prompt.map(str::to_string), None);
      Ok(())
    })
  }

  fn launch_and_settle<'a>(
    &'a self,
    session_id: &'a str,
    run_id: &'a str,
    prompt: Option<&'a str>,
  ) -> BoxFuture<'a, StoreResult<SequenceLaunchSettlement>> {
    Box::pin(async move {
      // The fact is read before the open check, as in `await_terminal`: a finished run whose end is still open
      // awaits its outside-stop continuation below.
      let terminal = self.terminal_outcome(session_id, run_id)?;
      if let Some(outcome) = terminal.filter(|_| !self.run_end_open(session_id, run_id)) {
        return Ok(SequenceLaunchSettlement { outcome: Some(outcome), withheld: None });
      }
      let run = self.features.store.read_run_sync(session_id, run_id)?.ok_or_else(|| {
        StoreError::not_found(run_records::run_not_found_in_task_text(run_id, session_id))
      })?;
      if run.pid.is_some() {
        let outcome = self.await_terminal(session_id, run_id).await?;
        return Ok(SequenceLaunchSettlement { outcome: Some(outcome), withheld: None });
      }
      <Self as SequenceExecutor>::launch(self, session_id, run_id, prompt).await?;
      let key = (session_id.to_string(), run_id.to_string());
      let mut receiver = {
        let state = self.launches.lock().expect("task execution launch state is not poisoned");
        state.settlements.get(&key).map(Sender::subscribe)
      };
      if let Some(receiver) = receiver.as_mut() {
        loop {
          if let Some(settlement) = receiver.borrow().clone() {
            return Ok(SequenceLaunchSettlement {
              outcome: settlement.outcome,
              withheld: settlement.withheld,
            });
          }
          receiver
            .changed()
            .await
            .map_err(|_| StoreError::new(format!("run {run_id} launch settlement closed")))?;
        }
      }
      if let Some(outcome) = self.terminal_outcome(session_id, run_id)? {
        return Ok(SequenceLaunchSettlement { outcome: Some(outcome), withheld: None });
      }
      Err(StoreError::new(format!(
        "run {run_id} settled without a terminal fact or launch verdict"
      )))
    })
  }
}

#[cfg(test)]
mod manager_turn_reads_tests;

#[cfg(test)]
mod review_commits_tests;

#[cfg(test)]
#[path = "execution_tests.rs"]
mod tests;

#[cfg(test)]
mod reopen_tests;

#[cfg(test)]
mod review_spawn_tests;

#[cfg(test)]
mod outside_stop_tests;

#[cfg(test)]
mod parent_wake_tests;
