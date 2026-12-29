//! The launch of a registered run: the claim, the launch snapshot, the launch task, and the
//! withheld or failed launch record.

use super::disk::*;
use super::held_reason::shortfall_text;
use super::launch_decision::LaunchDecision;
use super::launch_not_found;
use super::launch_timing::LaunchTimer;
use super::launch_types::LaunchSettlement;
use super::model::*;
use super::prompt_retry::is_unreadable_prompt_launch;
use super::start_refusal::is_stop_return;
use super::support::*;
use crate::completion_evidence::run_ref;
use crate::handoff::{self, HandoffNote};
use crate::later_run::EndSource;
use crate::prompts::{self, OverlayError, PromptSnapshot, TaskPromptError};
use crate::report_runs::LAUNCH_WITHHELD_PREFIX;
use crate::session_anchors;
use crate::spawner_backends;
use crate::worker::{self};
use anyhow::anyhow;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::event_types;
use charliebot_core::fsutil;
use charliebot_services::hooks::ReattachHold;
use charliebot_store::ChatEvent;
use charliebot_store::compact::CompactValue;
use charliebot_store::control_events::{self, ACTOR_SYSTEM};
use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
use charliebot_store::run_records::{
  self, OBSERVATION_EVENTS_REF, OBSERVATION_PROMPT_SNAPSHOT_REF, RunKind, RunOutcome,
  RunOutcomeKind, RunRecord,
};
use charliebot_store::{StoreError, StoreResult};
use serde_json::{Map, Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

impl TaskExecutionAdapter {
  /// Schedule a registered run once.
  pub fn launch(&self, session_id: &str, run_id: &str) -> StoreResult<()> {
    self.launch_with_created_at(session_id, run_id, None)
  }

  /// Schedule a registered run once. `created_at` is when the run's session create call returned; a launch that then
  /// finds the session missing logs its state with the milliseconds since that instant.
  pub fn launch_created_at(
    &self,
    session_id: &str,
    run_id: &str,
    created_at: Instant,
  ) -> StoreResult<()> {
    self.launch_with_created_at(session_id, run_id, Some(created_at))
  }

  fn launch_with_created_at(
    &self,
    session_id: &str,
    run_id: &str,
    created_at: Option<Instant>,
  ) -> StoreResult<()> {
    self.claim_launch(session_id, run_id, None, created_at);
    Ok(())
  }

  /// Claim a registered run and schedule its launch task. The claim and the task's registration share one lock window,
  /// so a held-run start cannot land between them. A run that a claim or a held launch already holds is left to it.
  pub(super) fn claim_launch(
    &self,
    session_id: &str,
    run_id: &str,
    prompt: Option<String>,
    created_at: Option<Instant>,
  ) {
    let key: LaunchKey = (session_id.to_string(), run_id.to_string());
    let mut state = self.launches.lock().expect("task execution launch state is not poisoned");
    if state.inflight.contains(&key) {
      return;
    }
    state.inflight.insert(key.clone());
    let (sender, _) = watch::channel(None);
    state.settlements.insert(key, sender);
    self.schedule_locked(
      &mut state,
      session_id.to_string(),
      run_id.to_string(),
      prompt,
      created_at,
    );
  }

  /// Recheck a registered run and execute its manager turn.
  pub async fn execute_run(
    &self,
    session_id: &str,
    run_id: &str,
  ) -> anyhow::Result<LaunchSettlement> {
    let mut timer = LaunchTimer::start();
    LaunchTimer::scope(self.execute_run_with_prompt(session_id, run_id, None, &mut timer)).await
  }

  pub(super) async fn execute_run_with_prompt(
    &self,
    session_id: &str,
    run_id: &str,
    launch_prompt: Option<&str>,
    timer: &mut LaunchTimer,
  ) -> anyhow::Result<LaunchSettlement> {
    timer.step("task_start");
    let cfg = self.features.config.get().map_err(|error| StoreError::new(error.to_string()))?;
    let meta;
    let run;
    let repo_less_script;
    let mut decision;
    {
      // The index warm runs before the lock so no holder builds or waits for it under
      // `control_lock`. Its failure lands on the run as the launch failure, as a failed decision
      // read does: the run never waits queued without a fact.
      let guard = match self.features.store.control_lock_after_tree_index() {
        Ok(lock) => match lock.await {
          Ok(guard) => guard,
          Err(error) => return self.land_launch_index_failure(session_id, run_id, error).await,
        },
        Err(error) => return self.land_launch_index_failure(session_id, run_id, error).await,
      };
      meta = self.features.store.load_task_meta(session_id).await?;
      run = self.features.store.read_run_sync(session_id, run_id)?.ok_or_else(|| {
        StoreError::not_found(run_records::run_not_found_in_task_text(run_id, session_id))
      })?;
      let worker_run = executable_run_kind(&meta, &run)?;
      repo_less_script = is_repo_less_script_run(&meta, &run);
      decision = super::launch_decision::decide_launch(
        &self.features.store,
        session_id,
        run_id,
        worker_run,
        || self.ended_sequence_stop(&cfg, &run),
        || {
          disk_headroom_shortfall(&cfg, &self.free_disk, 0, repo_less_script)
            .map(|shortfall| shortfall.map(|s| shortfall_text(&s)))
        },
      );
      guard.release().await?;
    }
    timer.step("launch_decision");
    // A new worker run queues behind the held runs that wait: they start first, oldest first, and this run waits when
    // one of them cannot start. A repository-less script run takes no place in that queue. The check runs outside the
    // control lock, because the held-run pass takes the pass gate before the control lock.
    if matches!(&decision, Ok(LaunchDecision::Launch))
      && meta.profile == TaskProfile::Worker
      && is_worker_kind(run.kind)
      && run.started_at.is_none()
      && !self.held_runs().contains(&(session_id.to_string(), run_id.to_string()))
      && let Some(reason) = self
        .admit_new_launch(&(session_id.to_string(), run_id.to_string()), repo_less_script)
        .await?
    {
      decision = Ok(LaunchDecision::Held { reason });
    }
    // A failed read or settle leaves the run queued with no fact, so it lands on the run as the launch failure.
    let withheld = match decision {
      Ok(LaunchDecision::Settled(settlement)) => return Ok(settlement),
      Ok(LaunchDecision::Held { reason }) => {
        return Ok(self.hold_queued_run(session_id, &run, launch_prompt, &reason).await?);
      }
      Ok(LaunchDecision::Withheld { reason, stop_request }) => Some((reason, stop_request)),
      Ok(LaunchDecision::Launch) => None,
      Err(error) => {
        let error = anyhow::Error::from(error);
        self.land_launch_failure(&meta, &run, &error, "StoreError").await;
        return Err(error);
      }
    };
    if let Some((reason, stop_request)) = withheld {
      if let Err(error) =
        self.settle_withheld_run(&meta, &run, &reason, stop_request.as_deref()).await
      {
        let error = anyhow::Error::from(error);
        self.land_launch_failure(&meta, &run, &error, "StoreError").await;
        return Err(error);
      }
      return Ok(LaunchSettlement { outcome: None, withheld: Some(format!("withheld: {reason}")) });
    }

    let option = match self.resolve_run_backend(&cfg, &meta, &run) {
      Ok(option) => option,
      Err(error) => {
        self.land_launch_failure(&meta, &run, &error, "ValueError").await;
        return Err(error);
      }
    };
    timer.step("backend_option");
    let snapshot = match self.prepare_launch_snapshot(Arc::clone(&cfg), &meta, &run, &option).await
    {
      Ok(snapshot) => snapshot,
      Err(error) if is_unreadable_prompt_launch(&error, run.kind) => {
        return Ok(self.refuse_prompt_launch(&meta, &run, launch_prompt, &error).await?);
      }
      Err(error) if error.downcast_ref::<TaskPromptError>().is_some() => {
        tracing::error!(target: "charliebot_tasks", session_id, run_id, kind = run.kind.as_str(), error = %error, "task_prompt_preparation_failed");
        let reason = format!("prompt preparation failed: {error}");
        self.record_launch_withheld(&meta, &run, &reason).await?;
        return Ok(LaunchSettlement {
          outcome: None,
          withheld: Some(format!("withheld: {reason}")),
        });
      }
      Err(error) => {
        self.land_launch_failure(&meta, &run, &error, "RuntimeError").await;
        return Err(error);
      }
    };
    timer.step("prompt_snapshot");
    if meta.profile == TaskProfile::Manager {
      if let Err(error) =
        self.execute_manager_turn(&cfg, &meta, &run, &option, &snapshot, timer).await
      {
        self.clear_refused_start(session_id, run_id, &error).await?;
        if is_stop_return(&error) {
          return Err(error);
        }
        self.land_launch_failure(&meta, &run, &error, "RuntimeError").await;
        return Err(error);
      }
    } else {
      if let Err(error) =
        self.execute_worker_run(&cfg, &meta, &run, &option, &snapshot, launch_prompt).await
      {
        self.clear_refused_start(session_id, run_id, &error).await?;
        if is_stop_return(&error) {
          return Err(error);
        }
        // The prompt documents of a worker run are read before its process starts, so the refusal never follows
        // a launch.
        if is_unreadable_prompt_launch(&error, run.kind) {
          return Ok(self.refuse_prompt_launch(&meta, &run, launch_prompt, &error).await?);
        }
        let error_kind = launch_error_class(&error, "RuntimeError");
        self.land_launch_failure(&meta, &run, &error, error_kind).await;
        return Err(error);
      }
    }
    let outcome = self.await_terminal(session_id, run_id).await?;
    Ok(LaunchSettlement { outcome: Some(outcome), withheld: None })
  }

  /// Persist a named stop before recording the withheld reason and waking the parent.
  pub(super) async fn settle_withheld_run(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    reason: &str,
    stop_request: Option<&str>,
  ) -> StoreResult<()> {
    let session_id = meta.id.as_str();
    if let Some(stop_request) = stop_request {
      let stop = self.features.store.request_stop(session_id, &run.id, stop_request).await?;
      if run.pid.is_none() || stop.outcome.is_some() {
        self.remove_idle_worktree_target(session_id, run).await;
      }
    }
    self.record_launch_withheld(meta, run, reason).await?;
    Ok(())
  }

  /// Schedule the launch task of a run whose claim the caller already holds.
  pub(super) fn schedule_launch(
    &self,
    session_id: String,
    run_id: String,
    prompt: Option<String>,
    created_at: Option<Instant>,
  ) {
    let mut state = self.launches.lock().expect("task execution launch state is not poisoned");
    self.schedule_locked(&mut state, session_id, run_id, prompt, created_at);
  }

  /// Register the launch task of a run under the lock the caller holds. The task's own removal of its entry takes that
  /// lock too, so the task cannot end before its entry exists.
  pub(super) fn schedule_locked(
    &self,
    state: &mut LaunchState,
    session_id: String,
    run_id: String,
    prompt: Option<String>,
    created_at: Option<Instant>,
  ) {
    let key = (session_id.clone(), run_id.clone());
    if state.let_go || self.features.services.startup_stop.is_cancelled() {
      // A task started now would outlive the let-go, or the stop, and run into the runtime's teardown. The run stays
      // queued, and the next boot's dispatch launches it.
      state.inflight.remove(&key);
      tracing::info!(target: "charliebot_tasks", session_id, run_id, "run_launch_after_stop");
      return;
    }
    let adapter = self.clone();
    let mut timer = LaunchTimer::start();
    // The task's own removal of its entry takes this lock, so it cannot run before the insert below.
    let task = tokio::spawn(async move {
      // This launch decides the run's hold again: a run still held is noted once more when the decision holds it.
      adapter
        .launches
        .lock()
        .expect("task execution launch state is not poisoned")
        .held
        .remove(&(session_id.clone(), run_id.clone()));
      let launch =
        adapter.execute_run_with_prompt(&session_id, &run_id, prompt.as_deref(), &mut timer);
      let result = LaunchTimer::scope(launch).await;
      let settlement = match result {
        Ok(settlement) => settlement,
        Err(error) => {
          let shutdown_cancelled = is_stop_return(&error);
          if !shutdown_cancelled {
            tracing::error!(target: "charliebot_tasks", session_id, run_id, error = %error, "task_run_execution_failed");
            if error
              .downcast_ref::<StoreError>()
              .is_some_and(|store_error| matches!(store_error, StoreError::NotFound(_)))
            {
              launch_not_found::log_session_not_found(
                &adapter.features.store,
                &session_id,
                &run_id,
                created_at,
                &error,
              );
            }
          }
          if is_out_of_space_error(error.as_ref()) {
            adapter.note_launch_out_of_space(&session_id, &run_id);
          }
          match adapter.terminal_outcome(&session_id, &run_id) {
            Ok(Some(outcome)) => LaunchSettlement { outcome: Some(outcome), withheld: None },
            Ok(None) => LaunchSettlement {
              outcome: None,
              withheld: Some(if shutdown_cancelled {
                "manager turn cancelled at server shutdown".to_string()
              } else {
                format!("failed-to-start: {error}")
              }),
            },
            Err(read_error) => {
              tracing::error!(target: "charliebot_tasks", session_id, run_id, error = %read_error, "run_terminal_read_failed");
              LaunchSettlement {
                outcome: None,
                withheld: Some(format!("failed-to-start: {error}")),
              }
            }
          }
        }
      };
      let key = (session_id, run_id);
      let mut state = adapter.launches.lock().expect("task execution launch state is not poisoned");
      state.tasks.remove(&key);
      state.pass_starts.remove(&key);
      if state.held.get(&key) == Some(&true) {
        // A held run that a sequence awaits keeps its entry: the held-run pass starts it again and settles it.
        return;
      }
      state.inflight.remove(&key);
      if let Some(sender) = state.settlements.remove(&key) {
        let _ = sender.send(Some(settlement));
      }
    });
    state.tasks.insert(key, task);
  }

  /// Cancel every launch task at the server's let-go and wait for each to end. A cancelled launch runs none of its
  /// failure paths, so it lands no terminal fact, and a started agent keeps running. The next boot then launches a run
  /// that has no process and re-attaches one that has (`recovery::reconcile_node`). A launch that finished before the
  /// cancel keeps its own result. The first panicked launch task is returned after every task has ended.
  pub(crate) async fn let_go_launches(&self) -> anyhow::Result<()> {
    self.end_all_waits();
    // The flag and the aborts share one lock, so a reader that sees the flag sees every launch already aborted.
    let tasks = {
      let mut state = self.launches.lock().expect("task execution launch state is not poisoned");
      state.let_go = true;
      let tasks = std::mem::take(&mut state.tasks);
      for task in tasks.values() {
        task.abort();
      }
      tasks
    };
    let mut failure = None;
    for (key, task) in tasks {
      match task.await {
        Ok(()) => {}
        Err(error) if error.is_cancelled() => {
          tracing::info!(target: "charliebot_tasks", session_id = %key.0, run_id = %key.1, "run_launch_let_go");
          // The let-go Run's process outlives this server; the next boot reattaches it with a state of its own, so
          // this server's state stops taking writes, as the manager's cancelled path does.
          charliebot_services::midturn_delivery::release_run(&key.1);
          self
            .launches
            .lock()
            .expect("task execution launch state is not poisoned")
            .inflight
            .remove(&key);
        }
        Err(error) => {
          failure.get_or_insert(
            anyhow::Error::new(error).context(format!("joining the launch task of run {}", key.1)),
          );
        }
      }
    }
    failure.map_or(Ok(()), Err)
  }

  pub(crate) fn resolve_run_backend(
    &self,
    cfg: &CharlieBotConfig,
    meta: &SessionMetadata,
    run: &RunRecord,
  ) -> anyhow::Result<BackendOption> {
    let backend = run_backend_id(run)?;
    spawner_backends::resolve_run_option(
      cfg,
      &self.pool,
      backend,
      run.model.as_deref(),
      run.kind == RunKind::Work && meta.needs_images(),
    )
  }

  /// The option a live run that a restart reattached runs on: its session's recorded member, see
  /// [`spawner_backends::resolve_reattached_run_option`].
  pub(crate) fn resolve_reattached_run_backend(
    &self,
    cfg: &CharlieBotConfig,
    meta: &SessionMetadata,
    run: &RunRecord,
  ) -> anyhow::Result<BackendOption> {
    let backend = run_backend_id(run)?;
    spawner_backends::resolve_reattached_run_option(
      cfg,
      &self.pool,
      meta,
      backend,
      run.model.as_deref(),
      &run.id,
    )
  }

  pub(super) async fn prepare_launch_snapshot(
    &self,
    cfg: Arc<CharlieBotConfig>,
    meta: &SessionMetadata,
    run: &RunRecord,
    option: &BackendOption,
  ) -> anyhow::Result<PromptSnapshot> {
    let checkout = self.features.services.repo_root.clone();
    self.features.hooks.seed_session_goal(meta, &self.features).await?;
    let coherent = prompts::assemble_coherent_snapshot_for_launch(
      &self.features.store,
      cfg,
      Arc::clone(&self.features.hooks),
      checkout,
      meta,
      run,
      option,
    )
    .await?;
    let run_dir = self.features.store.run_dir(&meta.id, &run.id);
    let snapshot_path = run_dir.join(charliebot_store::run_records::SNAPSHOT_FILENAME);
    let snapshot_text = serde_json::to_string_pretty(&coherent.snapshot.to_json_dict())?;
    fsutil::atomic_write_text(&snapshot_path, &snapshot_text)?;
    self
      .features
      .store
      .record_observation(
        &meta.id,
        &run.id,
        Map::from_iter([(
          OBSERVATION_PROMPT_SNAPSHOT_REF.to_string(),
          json!(snapshot_path.to_string_lossy()),
        )]),
      )
      .await?;
    if !coherent.declared || coherent.overlay_error.is_some() {
      self.alert_overlay_inactive(meta, option, coherent.overlay_error.as_ref()).await?;
    }
    Ok(coherent.snapshot)
  }

  pub(super) async fn alert_overlay_inactive(
    &self,
    meta: &SessionMetadata,
    option: &BackendOption,
    overlay_error: Option<&OverlayError>,
  ) -> StoreResult<()> {
    let reason = if overlay_error.is_some() { "unreadable" } else { "undeclared" };
    tracing::warn!(target: "charliebot_tasks", session_id = %meta.id, backend = %option.id, reason, "task_overlay_inactive");
    let mut event = Map::from_iter([
      ("type".to_string(), json!(event_types::BACKEND_OVERLAY_INACTIVE)),
      ("backend".to_string(), json!(option.id)),
      ("reason".to_string(), json!(reason)),
    ]);
    if let Some(error) = overlay_error {
      event.insert("overlay".to_string(), json!(option.prompt_overlay));
      event.insert("error".to_string(), json!(error.class_name()));
    }
    self.features.store.persist_and_broadcast(&meta.id, Value::Object(event)).await?;
    Ok(())
  }

  /// Drop the launch claim of a run that will not launch from this call, so a later dispatch can schedule it.
  pub(super) fn release_launch(&self, key: &(String, String)) {
    let mut state = self.launches.lock().expect("task execution launch state is not poisoned");
    state.inflight.remove(key);
    state.settlements.remove(key);
  }

  /// Assemble a turn-start switch's handoff outside the control lock, write its finished note, then record the switch's
  /// `quota_failover` event with the summary the assembly reached. The event follows the note on disk, so a recorded
  /// `ok` summary always has its note. Return the note and the recorded event.
  pub(super) async fn record_turn_start_switch(
    &self,
    meta: &SessionMetadata,
    run_id: &str,
    intent: &Value,
  ) -> StoreResult<(String, ChatEvent)> {
    let store = &self.features.store;
    let previous = previous_launched_manager_run(&self.features, &meta.id, run_id)?;
    let assembled = handoff::turn_start(&self.features, meta, intent, previous.as_ref())
      .map_err(|error| StoreError::new(format!("{error:#}")))?;
    handoff::write_finished_note(&store.run_dir(&meta.id, run_id), &assembled.note)
      .map_err(|error| StoreError::new(format!("{error:#}")))?;
    let mut event = intent.clone();
    event[event_types::QUOTA_FAILOVER_SUMMARY] = json!(assembled.summary);
    let guard = store.control_lock().await;
    let event = store.append_control_fact(&guard, &meta.id, event).await?;
    guard.release().await?;
    Ok((assembled.note, event))
  }

  /// The note a manager run launches with when its turn starts on a member its pool switched to, or `None` when the run
  /// carries no such switch. A crash between the switch's intent and its finished note leaves the intent in the run's
  /// handoff note file; the launch finishes the note and records the event before it starts. A retry takes the
  /// mid-turn failover's note and reads no intent.
  pub(super) async fn turn_start_note(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
  ) -> StoreResult<Option<String>> {
    if run.retry_of_run_id.is_some() {
      return Ok(None);
    }
    let run_dir = self.features.store.run_dir(&meta.id, &run.id);
    // Only a manager turn-start switch writes this file; check its presence before opening it on an ordinary turn.
    match run_dir.join(prompts::HANDOFF_NOTE_FILENAME).try_exists() {
      Ok(false) => return Ok(None),
      Ok(true) => {}
      Err(error) => {
        tracing::warn!(
          target: "charliebot_tasks",
          session_id = %meta.id,
          run_id = %run.id,
          error = %error,
          "turn_start_note_unreadable"
        );
        return Ok(Some(session_anchors::manager_context_reset_note(
          &meta.id,
          "this turn starts a fresh conversation, so read the session chat history",
        )));
      }
    }
    match handoff::read_note(&run_dir) {
      Ok(None) => Ok(None),
      Ok(Some(HandoffNote::Finished(note))) => Ok(Some(note)),
      Ok(Some(HandoffNote::Pending(intent))) => {
        let epoch = self.features.store.prime_aggregator(&meta.id).await?;
        let (note, event) = self.record_turn_start_switch(meta, &run.id, &intent).await?;
        self.features.store.announce_appended_event(&meta.id, &event, epoch).await?;
        Ok(Some(note))
      }
      Err(error) => {
        tracing::warn!(
          target: "charliebot_tasks",
          session_id = %meta.id,
          run_id = %run.id,
          error = %format!("{error:#}"),
          "turn_start_note_unreadable"
        );
        Ok(Some(session_anchors::manager_context_reset_note(
          &meta.id,
          "this turn starts a fresh conversation, so read the session chat history",
        )))
      }
    }
  }

  pub(super) fn persist_launch_text(
    &self,
    session_id: &str,
    run_id: &str,
    prompt: &str,
  ) -> StoreResult<()> {
    let path = self
      .features
      .store
      .run_dir(session_id, run_id)
      .join(charliebot_store::run_records::LAUNCH_TEXT_FILENAME);
    fsutil::atomic_write_text(&path, prompt)
      .map_err(|error| charliebot_store::path_error(&path, error))
  }

  pub(super) async fn record_launch_withheld(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    reason: &str,
  ) -> StoreResult<()> {
    let session_id = &meta.id;
    let run_id = &run.id;
    let event_id = control_events::stable_withheld_event_id(run_id, reason);
    let epoch = self.features.store.prime_aggregator(session_id).await?;
    let parent_epoch = match meta.task_parent_id.as_deref() {
      Some(parent) => Some(self.features.store.prime_aggregator(parent).await?),
      None => None,
    };
    // Warm the shared history read outside the lock; the in-lock read answers from the warm cache.
    let _ = self.features.store.load_all_facts_shared_sync(session_id)?;
    let (event, report, report_created) = {
      let guard = self.features.store.control_lock().await;
      let existing = self
        .features
        .store
        .load_all_facts_shared_sync(session_id)?
        .iter()
        .find(|fact| fact.get("id").and_then(CompactValue::as_str) == Some(event_id.as_str()))
        .map(|event| event.as_ref().clone());
      let event = match existing {
        Some(event) => event,
        None => {
          let event = control_events::build_control_event(
            event_types::RUN_LAUNCH_WITHHELD,
            ACTOR_SYSTEM,
            session_id,
            Some(&event_id),
            None,
            [
              (event_types::RUN_ID.to_string(), json!(run_id)),
              ("reason".to_string(), json!(reason)),
            ],
          );
          self.features.store.append_control_fact(&guard, session_id, event).await?
        }
      };
      let result = if let Some(parent) = meta.task_parent_id.as_deref() {
        self
          .dispatch
          .deliver_child_report_locked(
            &guard,
            session_id,
            event.clone(),
            "blocked",
            &format!("{LAUNCH_WITHHELD_PREFIX}{reason}"),
            Some(&[run_ref(run_id)]),
            Some(parent),
          )
          .await?
      } else {
        (ChatEvent::Null, false)
      };
      guard.release().await?;
      (event, result.0, result.1)
    };
    self.features.store.announce_appended_event(session_id, &event, epoch).await?;
    if report_created
      && let (Some(parent), Some(parent_epoch)) = (meta.task_parent_id.as_deref(), parent_epoch)
    {
      self.features.store.announce_appended_event(parent, &report, parent_epoch).await?;
      self.dispatch.wake_parent_or_retry(parent, &report, "launch_withheld_report").await;
    }
    if meta.profile == TaskProfile::Manager {
      self.record_turn_launch_notice(session_id, run_id, reason).await?;
    }
    Ok(())
  }

  /// Land a failed task-tree index warm on the run as its launch failure. The launch decision's
  /// reads take the warmed lock; when the warm itself fails, the run's meta and record still read
  /// under the plain control lock, and the warm's error settles the run as a failed decision read
  /// does.
  async fn land_launch_index_failure(
    &self,
    session_id: &str,
    run_id: &str,
    error: StoreError,
  ) -> anyhow::Result<LaunchSettlement> {
    let (meta, run) = {
      let guard = self.features.store.control_lock().await;
      let meta = self.features.store.load_task_meta(session_id).await?;
      let run = self.features.store.read_run_sync(session_id, run_id)?.ok_or_else(|| {
        StoreError::not_found(run_records::run_not_found_in_task_text(run_id, session_id))
      })?;
      guard.release().await?;
      (meta, run)
    };
    executable_run_kind(&meta, &run)?;
    let error = anyhow::Error::from(error);
    self.land_launch_failure(&meta, &run, &error, "StoreError").await;
    Err(error)
  }

  /// Lands a launch the server refused, as a recovered end whether it refused before or after readiness: the refused
  /// run holds its failure report while a later run of its task waits, since that later run's end owns the report.
  pub(crate) async fn land_launch_failure(
    &self,
    meta: &SessionMetadata,
    initial_run: &RunRecord,
    error: &anyhow::Error,
    error_kind: &str,
  ) {
    let session_id = meta.id.as_str();
    let run_id = initial_run.id.as_str();
    tracing::error!(target: "charliebot_tasks", session_id, run_id, kind = initial_run.kind.as_str(), error = %error, "task_run_launch_failed");
    let run = self
      .features
      .store
      .read_run_sync(session_id, run_id)
      .ok()
      .flatten()
      .unwrap_or_else(|| initial_run.clone());
    let error_text = format!("{error_kind}: {error}").chars().take(2000).collect::<String>();
    if run.pid.is_some() && is_out_of_space_error(error.as_ref()) {
      if let Err(landing_error) =
        self.record_launch_error_event(session_id, run_id, &error_text, None).await
      {
        tracing::error!(target: "charliebot_tasks", session_id, run_id, error = %landing_error, "task_run_launch_failure_landing_failed");
      }
      // The launched run's end lands when the space returns, as every other out-of-space landing does.
      self.note_launch_out_of_space(session_id, run_id);
      return;
    }
    let landing = async {
      self.record_launch_error_event(session_id, run_id, &error_text, None).await?;
      let mut outcome = RunOutcome::new(RunOutcomeKind::Failed);
      outcome.exit_code = Some(-1);
      outcome.error = Some(error_text.clone());
      self.dispatch.finish_run(session_id, run_id, outcome).await?;
      if meta.profile == TaskProfile::Manager {
        self.record_turn_launch_notice(session_id, run_id, &error_text).await?;
        self.dispatch.dispatch_pending(session_id).await?;
      } else {
        let run = self.features.store.read_run_sync(session_id, run_id)?.ok_or_else(|| {
          StoreError::not_found(run_records::run_not_found_in_task_text(run_id, session_id))
        })?;
        let durable = self
          .terminal_outcome(session_id, run_id)?
          .unwrap_or_else(|| RunOutcomeKind::Failed.as_str().to_string());
        self.after_worker_run(meta, &run, &durable, false, EndSource::Recovered).await?;
      }
      Ok::<(), anyhow::Error>(())
    }
    .await;
    if let Err(landing_error) = landing {
      tracing::error!(target: "charliebot_tasks", session_id, run_id, error = %landing_error, "task_run_launch_failure_landing_failed");
      if is_out_of_space_error(landing_error.as_ref()) {
        self.start_run_end_landing_retry(session_id, Some(run_id));
      }
    }
  }

  pub(super) async fn record_launch_error_event(
    &self,
    session_id: &str,
    run_id: &str,
    error_text: &str,
    quota_exhausted: Option<bool>,
  ) -> anyhow::Result<()> {
    let event_path =
      self.features.store.run_dir(session_id, run_id).join(run_records::RUN_EVENTS_NAME);
    let mut event = Map::from_iter([
      ("type".to_string(), json!(event_types::ERROR)),
      ("message".to_string(), json!(error_text)),
      ("content".to_string(), json!(error_text)),
      ("timestamp".to_string(), json!(UtcDateTime::now().to_isoformat_text())),
    ]);
    if let Some(quota_exhausted) = quota_exhausted {
      event.insert(event_types::QUOTA_EXHAUSTED.to_string(), json!(quota_exhausted));
    }
    worker::append_run_event_to_path(&event_path, &Value::Object(event))?;
    self
      .features
      .store
      .record_observation(
        session_id,
        run_id,
        Map::from_iter([(OBSERVATION_EVENTS_REF.to_string(), json!(event_path.to_string_lossy()))]),
      )
      .await?;
    Ok(())
  }

  pub(super) async fn record_turn_launch_notice(
    &self,
    session_id: &str,
    run_id: &str,
    reason: &str,
  ) -> StoreResult<()> {
    let run = self.features.store.read_run_sync(session_id, run_id)?.ok_or_else(|| {
      StoreError::not_found(run_records::run_not_found_in_task_text(run_id, session_id))
    })?;
    let outcome = if run.pid.is_some() { "Turn failed" } else { "Turn did not start" };
    let event_id = control_events::stable_turn_launch_event_id(run_id, reason);
    let epoch = self.features.store.prime_aggregator(session_id).await?;
    // Warm the shared history read outside the lock; the in-lock read answers from the warm cache.
    let _ = self.features.store.load_all_facts_shared_sync(session_id)?;
    let event = {
      let guard = self.features.store.control_lock().await;
      if self
        .features
        .store
        .load_all_facts_shared_sync(session_id)?
        .iter()
        .any(|event| event.get("id").and_then(CompactValue::as_str) == Some(event_id.as_str()))
      {
        guard.release().await?;
        return Ok(());
      }
      let event = self.features.store.append_chat_event_locked(
        &guard,
        session_id,
        json!({
          "id": event_id,
          "type": event_types::ERROR,
          "source": "turn_launch",
          (event_types::RUN_ID): run_id,
          "content": format!("{outcome}: {reason}"),
          "timestamp": UtcDateTime::now().to_isoformat_text(),
        }),
      )?;
      guard.release().await?;
      event
    };
    self.features.store.announce_appended_event(session_id, &event, epoch).await?;
    Ok(())
  }

  /// Waits for a run's terminal outcome once no end of the run is open. The fact is read before the open check: an end
  /// opens before its finish writes the fact, so a fact read here belongs to an end that is closed or still counted.
  pub(super) async fn await_terminal(&self, session_id: &str, run_id: &str) -> StoreResult<String> {
    loop {
      let terminal = self.terminal_outcome(session_id, run_id)?;
      if let Some(outcome) = terminal.filter(|_| !self.run_end_open(session_id, run_id)) {
        return Ok(outcome);
      }
      tokio::time::sleep(Duration::from_millis(200)).await;
    }
  }

  pub(super) fn terminal_outcome(
    &self,
    session_id: &str,
    run_id: &str,
  ) -> StoreResult<Option<String>> {
    let outcome = self.features.store.node_state(session_id)?.runs.terminal_outcome(run_id)?;
    Ok(outcome.map(|outcome| outcome.as_str().to_string()))
  }

  pub(super) fn note_launch_out_of_space(&self, session_id: &str, run_id: &str) {
    self.start_run_end_landing_retry(session_id, Some(run_id));
  }

  /// Follow a live worker run without holding the startup reconcile pass open. The follow holds `hold` — the login
  /// reservation a reattach took for the run — until the run's follow ends.
  pub(crate) fn follow_run_in_background(
    &self,
    session_id: &str,
    run_id: &str,
    hold: ReattachHold,
  ) {
    let key = (session_id.to_string(), run_id.to_string());
    self.recovery.resume_follows.lock().expect("resume follow set is not poisoned").insert(key);
    let adapter = self.clone();
    let session_id = session_id.to_string();
    let run_id = run_id.to_string();
    tokio::spawn(async move {
      if let Err(error) = adapter.resume_run(&session_id, &run_id, None, hold).await {
        if is_out_of_space_error(error.as_ref()) {
          adapter.start_run_end_landing_retry(&session_id, Some(&run_id));
        }
        tracing::error!(target: "charliebot_tasks", session_id, run_id, error = %error, "task_resume_follow_failed");
      }
    });
  }
}

/// The run pairings the launch adapter executes: a manager turn of a manager task, or a worker run of a
/// worker task. Any other pairing has no executable adapter. Answers whether the run is a worker run.
fn executable_run_kind(meta: &SessionMetadata, run: &RunRecord) -> StoreResult<bool> {
  let manager_run = meta.profile == TaskProfile::Manager && run.kind == RunKind::ManagerTurn;
  let worker_run = meta.profile == TaskProfile::Worker && is_worker_kind(run.kind);
  if manager_run || worker_run {
    return Ok(worker_run);
  }
  Err(StoreError::invalid(format!(
    "run {} (profile={}, kind={}) has no executable adapter",
    run.id,
    meta.profile.as_str(),
    run.kind.as_str()
  )))
}

/// The backend id a run records. A run with no backend is refused rather than given one.
fn run_backend_id(run: &RunRecord) -> anyhow::Result<&str> {
  run
    .backend
    .as_deref()
    .filter(|backend| !backend.is_empty())
    .ok_or_else(|| anyhow!("run {} records no backend; refusing to substitute one", run.id))
}
