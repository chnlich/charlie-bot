//! Drives one manager turn or worker run to its terminal record, and prepares the worktree it works in.

use super::blocked_report::ParentReportRead;
use super::failover::*;
use super::launch_timing::LaunchTimer;
use super::manager_continuation;
use super::model::*;
use super::outside_stop;
use super::process_identity;
use super::quota_fallback::FallbackPrompt;
use super::reopen;
use super::support::*;
use super::wake::*;
use crate::delivery_mode;
use crate::git;
use crate::handoff::HandoffSource;
use crate::later_run::EndSource;
use crate::master_run;
use crate::master_state::{MasterTurnRequest, TaskRunBinding, TaskSpawnCallback};
use crate::no_work;
use crate::prompts::{self, PromptSnapshot};
use crate::session_anchors;
use crate::task_input_prompt::compose_input_prompt;
use crate::work_branch::{self, TASK_BRANCH_PREFIX};
use crate::worker::{QuotaExhaustedError, Worker, WorkerSpec};
use anyhow::{Context, anyhow};
use charliebot_agents::backend_pool::MemberFailure;
use charliebot_agents::model_pool;
use charliebot_agents::quota_ledger::switch_after_reason;
use charliebot_agents::start_gate::StartRefusedByStop;
use charliebot_agents::transport::silence::SilentTurnError;
use charliebot_core::config::{BackendOption, CharlieBotConfig};
use charliebot_core::event_types;
use charliebot_core::git::remote_ref;
use charliebot_core::text_repr;
use charliebot_services::backend::LaunchRefused;
use charliebot_services::sequence::QuotaFailure;
use charliebot_store::metadata::{SessionMetadata, TaskType, UtcDateTime};
use charliebot_store::read_set;
use charliebot_store::run_records::{
  self, OBSERVATION_BASE_BRANCH, OBSERVATION_BRANCH_NAME, OBSERVATION_NATIVE_SESSION_ID,
  OBSERVATION_REPO_PATH, OBSERVATION_WORKTREE_PATH, RunKind, RunOutcomeKind, RunRecord,
};
use charliebot_store::{NodeFacts, RunFacts, StoreError, StoreResult};
use serde_json::{Map, Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

impl TaskExecutionAdapter {
  pub(super) async fn execute_manager_turn(
    &self,
    cfg: &CharlieBotConfig,
    meta: &SessionMetadata,
    run: &RunRecord,
    option: &BackendOption,
    snapshot: &PromptSnapshot,
    timer: &mut LaunchTimer,
  ) -> anyhow::Result<()> {
    let session_id = meta.id.as_str();
    let run_id = run.id.as_str();
    let run_dir = self.features.store.run_dir(session_id, run_id);
    let events = self
      .features
      .store
      .chat_events_by_ids_in_history_order_sync(session_id, &run.input_event_ids)?;
    timer.step("input_events");
    let provenances = self.dispatch.child_report_provenances(&events).await?;
    timer.step("report_provenances");
    let (mut content, uploaded_files) =
      compose_input_prompt(&self.features, meta, &events, &provenances)?;
    if content.is_empty() {
      anyhow::bail!("run {run_id} claimed no consumable input; nothing to execute");
    }
    if let Some(prefix) = apply_sequence_wake_duties(&self.features, meta, &events).await? {
      content = format!("{prefix}{content}");
    }
    timer.step("wake_duties");
    let wake_meta = self
      .features
      .store
      .get_session(session_id)
      .await?
      .ok_or_else(|| anyhow!("session {session_id} disappeared after sequence wake duties"))?;
    let prompt_hash = snapshot.prompt_hash();
    let reloads_instructions = self
      .features
      .hooks
      .backend_type_of(&option.backend_type)
      .is_some_and(|registration| registration.traits.resume_reloads_instructions);
    let fresh_native = !native_continuation_matches(
      wake_meta.cc_session_id.as_deref(),
      wake_meta.native_prompt_hash.as_deref(),
      wake_meta.native_backend.as_deref(),
      wake_meta.native_model.as_deref(),
      &prompt_hash,
      cfg,
      option,
      reloads_instructions,
    );
    let on_demand = crate::on_demand_context::select_for_turn(
      &self.features,
      &wake_meta,
      &content,
      fresh_native,
    )?
    .text;
    timer.step("on_demand_context");
    let mut prompt = content;
    let FallbackPrompt { model_note, switched } =
      self.fallback_prompt(&wake_meta, run, &option.id)?;
    timer.step("fallback_prompt");
    // A turn that continues its conversation carries no handoff: the conversation already holds that work.
    if let Some((previous, reason)) = switched.filter(|_| fresh_native) {
      let source = if run.retry_of_run_id.is_some() {
        HandoffSource::ManagerRun { run: &previous }
      } else {
        HandoffSource::ManagerTurnStart { run: &previous }
      };
      let handoff = crate::handoff::handoff(&self.features, &wake_meta, source, &reason)?;
      prompt = format!("{}\n\n{prompt}", handoff.note);
    } else if let Some((previous, reason)) =
      auto_switch_source(&self.features, meta, run, option)?.filter(|_| fresh_native)
    {
      let handoff = crate::handoff::handoff(
        &self.features,
        &wake_meta,
        HandoffSource::ManagerRun { run: &previous },
        &reason,
      )?;
      prompt = format!("{}\n\n{prompt}", handoff.note);
    } else if let Some(note) = self.turn_start_note(&wake_meta, run).await?.filter(|_| fresh_native)
    {
      prompt = format!("{note}\n\n{prompt}");
    } else if fresh_native && wake_meta.cc_session_id.is_some() {
      let reason = manager_continuation::reset_reason(cfg, &wake_meta, option);
      let note = match previous_launched_manager_run(&self.features, &wake_meta.id, run_id)? {
        Some(previous)
          if manager_continuation::carries_handoff_summary(
            &self.features,
            cfg,
            &wake_meta,
            option,
            &previous,
          )? =>
        {
          crate::handoff::handoff(
            &self.features,
            &wake_meta,
            HandoffSource::ManagerTurnStart { run: &previous },
            &reason,
          )?
          .note
        }
        _ => session_anchors::manager_context_reset_note(&wake_meta.id, &reason),
      };
      prompt = format!("{note}\n\n{prompt}");
    } else if !fresh_native
      && wake_meta.native_prompt_hash.as_deref().is_some_and(|recorded| recorded != prompt_hash)
    {
      // The conversation continues under changed instructions, so the turn's input names the change.
      let previous_run = previous_launched_manager_run(&self.features, &wake_meta.id, run_id);
      let note =
        manager_continuation::instructions_changed_note(previous_run, &wake_meta, run_id, snapshot);
      prompt = format!("{note}\n\n{prompt}");
    }
    if let Some(model_note) = model_note {
      prompt = format!("{model_note}\n\n{prompt}");
    }
    if !on_demand.is_empty() {
      prompt = format!("{prompt}\n\n{on_demand}");
    }
    timer.step("handoff_note");
    self.persist_launch_text(session_id, run_id, &prompt)?;
    tracing::info!(
      target: "charliebot_tasks",
      session_id,
      run_id,
      backend = %option.id,
      inputs = run.input_event_ids.len(),
      prompt_hash = %prompt_hash.chars().take(12).collect::<String>(),
      fresh_native,
      "manager_turn_launching"
    );

    let queue = Arc::clone(&self.queue);
    let callbacks = self.turn_callbacks();
    let spawn_features = Arc::clone(&self.features);
    let spawn_meta = meta.clone();
    let spawn_snapshot_hash = prompt_hash;
    let spawn_cfg = Arc::new(cfg.clone());
    let spawn_option = option.clone();
    let spawn_session = session_id.to_string();
    let spawn_run = run_id.to_string();
    let spawn_timer = timer.clone();
    let on_task_spawn: TaskSpawnCallback = Arc::new(move |pid, pid_start| {
      spawn_timer.process_started(&spawn_session, &spawn_run);
      let features = Arc::clone(&spawn_features);
      let meta = spawn_meta.clone();
      let prompt_hash = spawn_snapshot_hash.clone();
      let cfg = Arc::clone(&spawn_cfg);
      let option = spawn_option.clone();
      let session_id = spawn_session.clone();
      let run_id = spawn_run.clone();
      // The turn's own task records the process, outside the launch's read set.
      let store = Arc::clone(&features.store);
      Box::pin(store.narrowed(async move {
        let pid_start =
          pid_start.ok_or_else(|| anyhow!("run {run_id} spawned without a pinned pid_start"))?;
        features.store.record_launch(&session_id, &run_id, pid, &pid_start).await?;
        features
          .store
          .record_native_anchor_with_reset(
            &session_id,
            &prompt_hash,
            &option.id,
            Some(&option.model),
            !native_anchor_matches(&meta, &prompt_hash, &cfg, &option, reloads_instructions),
          )
          .await?;
        Ok(())
      }))
    });
    let on_task_finish = self.manager_finish_recorder(
      meta,
      run_id,
      option,
      run_dir.join(run_records::RAW_LOG_NAME),
      None,
    );
    let env = self.child_env(session_id, run_id, meta.name.as_str(), run)?;
    let turn = queue
      .run_message(MasterTurnRequest {
        cfg: Arc::new(cfg.clone()),
        session_meta: meta.clone(),
        user_content: prompt,
        callbacks,
        user_event_ids: run.input_event_ids.clone(),
        task_instructions: snapshot.instructions_text(),
        task_run: TaskRunBinding {
          session_id: session_id.to_string(),
          run_id: run_id.to_string(),
          transport_dir: run_dir,
          fresh_native_context: fresh_native,
        },
        on_task_spawn,
        on_task_finish,
        backend_option: Some(option.clone()),
        extra_claude_flags: None,
        uploaded_files: (!uploaded_files.is_empty()).then_some(uploaded_files),
        extra_env: Some(env),
      })
      .await;
    // The turn has run. What follows is no part of its start.
    read_set::end();
    turn?;
    Ok(())
  }

  pub(super) async fn execute_worker_run(
    &self,
    cfg: &CharlieBotConfig,
    meta: &SessionMetadata,
    run: &RunRecord,
    option: &BackendOption,
    snapshot: &PromptSnapshot,
    launch_prompt: Option<&str>,
  ) -> anyhow::Result<()> {
    let session_id = meta.id.as_str();
    let run_id = run.id.as_str();
    let task_type = prompts::prompt_task_type(meta.task.as_ref());
    let facts = self.features.store.node_state(session_id)?;
    let continuation = self.run_continuation(meta, run, option, snapshot, &facts, &facts.runs)?;
    let reopened =
      run.kind == RunKind::Work && reopen::reopened_worker(&self.features, meta, &facts)?;
    let checkout =
      if reopened { Some(self.reopened_checkout(cfg, meta, run).await?) } else { None };
    let run = checkout.as_ref().map_or(run, |checkout| &checkout.run);
    let continued =
      continuation.as_ref().is_some_and(|continuation| continuation.native_id.is_some());
    crate::force_push_grant::record_start_tip(&self.features.store, meta, run).await?;
    let wake = is_round_wake(session_id, run);
    let context = if wake && continued {
      // The resumed conversation already holds the round's prompt, so its input is the trigger's message.
      self.batch_only_context(meta, run).await?
    } else if run.kind == RunKind::Review {
      let work_run = self
        .features
        .store
        .read_run_sync(session_id, run.review_of_run_id.as_deref().unwrap_or_default())?
        .ok_or_else(|| anyhow!("review run {run_id} names no recorded work Run"))?;
      if continued {
        self.batch_only_context(meta, run).await?
      } else {
        // The review's later messages read the node's whole history: they keep the last occurrence of a repeated id,
        // which the event-id index (first occurrence) does not give. This is the one whole-history read left here.
        let history = self.features.store.load_all_facts_view_sync(session_id)?;
        self.build_review_context(session_id, &work_run, run, &history).await?
      }
    } else if run.kind == RunKind::ConditionsCheck {
      self.build_conditions_check_context(session_id, run).await?
    } else if let Some(sequence_ref) = &run.sequence_ref {
      let Some(controller) = self.owning_controller(&sequence_ref.kind) else {
        // The run fails here, before any process starts.
        return Err(
          SequenceRunWithoutControllerError {
            message: format!(
              "sequence run {run_id} carries owner_ref {} and no registered controller owns its kind",
              text_repr::str_repr(&sequence_ref.owner_ref)
            ),
          }
          .into(),
        );
      };
      let launch_text = launch_prompt.unwrap_or_default();
      match controller.launch_context(meta, run, launch_text).await? {
        Some(context) => context,
        None => self.build_step_context(meta, run, launch_text, task_type)?,
      }
    } else if let Some(step_prompt) = launch_prompt {
      self.build_step_context(meta, run, step_prompt, task_type)?
    } else if continued {
      self.batch_only_context(meta, run).await?
    } else {
      self.build_work_context(cfg, meta, run, task_type).await?
    };
    let mut prompt = context;
    if wake && !continued {
      prompt = format!("{prompt}\n\n{}", self.batch_only_context(meta, run).await?);
    }
    if continuation.as_ref().is_some_and(|continuation| continuation.snapshot_missing) {
      self
        .features
        .store
        .append_chat_event(
          session_id,
          json!({
            "type": event_types::RESUME_CONTEXT_DROPPED,
            "reason": event_types::RESUME_REASON_PROMPT_SNAPSHOT_MISSING
          }),
        )
        .await?;
    }
    let reset = continuation.as_ref().and_then(|continuation| {
      continuation.reset_reason.as_deref().map(|reason| (&continuation.previous, reason))
    });
    if let Some((previous, reason)) = reset {
      let handoff = crate::handoff::handoff(
        &self.features,
        meta,
        HandoffSource::WorkerRun { run: previous },
        reason,
      )?;
      prompt = format!("{}\n\n{prompt}", handoff.note);
    } else if let Some((previous, from)) =
      worker_failover_source(&self.features, meta, run, option)?
    {
      let reason = {
        let cfg = self.features.config.get()?;
        Arc::clone(&self.pool)
          .selector(&cfg)
          .member_reason_code(&from, &model_pool::session_selection(meta, UtcDateTime::now()))?
          .unwrap_or_default()
      };
      let handoff = crate::handoff::handoff(
        &self.features,
        meta,
        HandoffSource::WorkerRun { run: &previous },
        &format!(
          "this task switched from backend {from} to {} after {from} {}",
          option.id,
          switch_after_reason(reason)
        ),
      )?;
      prompt = format!("{}\n\n{prompt}", handoff.note);
    }
    if let Some(note) = checkout.as_ref().and_then(|checkout| checkout.note.as_deref()) {
      prompt = format!("{note}\n\n{prompt}");
    }
    if outside_stop::is_continuation(session_id, run) {
      let note = outside_stop::continuation_note(&self.features.store, session_id, run)?;
      prompt = format!("{note}\n\n{prompt}");
    }
    drop(facts);
    self.persist_launch_text(session_id, run_id, &prompt)?;

    let mut binding = worker_binding(run_id, session_id, run);
    let registration = self
      .features
      .hooks
      .backend_type_of(&option.backend_type)
      .ok_or_else(|| anyhow!("unknown backend type {}", option.backend_type))?;
    let lifecycle = self.features.hooks.lifecycle_for(&option.backend_type)?;
    let held_native_id =
      continuation.as_ref().and_then(|continuation| continuation.native_id.clone());
    if registration.traits.preassigned_session_id {
      let preassigned = held_native_id.clone().unwrap_or_else(|| Uuid::new_v4().to_string());
      lifecycle.assign_thread_native_id(&mut binding, Some(&preassigned));
      // A re-attach rebuilds the run from its record, so the conversation the process was launched on is recorded now.
      self
        .features
        .store
        .record_observation(
          session_id,
          run_id,
          Map::from_iter([(OBSERVATION_NATIVE_SESSION_ID.to_string(), json!(preassigned))]),
        )
        .await?;
    }

    let run_dir = self.features.store.run_dir(session_id, run_id);
    let fresh_run =
      self.features.store.read_run_sync(session_id, run_id)?.ok_or_else(|| {
        anyhow!("run {run_id} lost its record while its launch context was built")
      })?;
    let worktree = if matches!(run.kind, RunKind::Review | RunKind::ConditionsCheck) {
      self
        .features
        .store
        .read_run_sync(session_id, fresh_run.review_of_run_id.as_deref().unwrap_or_default())?
        .and_then(|work_run| work_run.worktree_path)
    } else {
      fresh_run.worktree_path.clone()
    };
    let working_dir = worktree.map_or_else(|| run_dir.clone(), PathBuf::from);
    let on_spawned = process_identity::record_spawned_process(
      Arc::clone(&self.features),
      session_id.to_string(),
      run_id.to_string(),
    );
    let mut worker = Worker::new(
      Arc::clone(&self.features),
      WorkerSpec {
        thread: binding,
        working_dir,
        events_log: run_dir.join(run_records::RUN_EVENTS_NAME),
        task_description: prompt,
        cfg: Arc::new(cfg.clone()),
        backend_option: Some(option.clone()),
        extra_env: self.child_env(session_id, run_id, meta.name.as_str(), run)?,
        on_spawned: Some(on_spawned),
        instructions_content: Some(snapshot.instructions_text()),
        session_meta: Some(meta.clone()),
        held_native_id,
        run_kind: run.kind,
        completion: Arc::clone(&self.completion),
      },
    )?;
    let store = Arc::clone(&self.features.store);
    let session_id_owned = session_id.to_string();
    worker.set_pool(Arc::clone(&self.pool));
    worker.set_on_session_event(Arc::new(move |event| {
      let store = Arc::clone(&store);
      let session_id = session_id_owned.clone();
      Box::pin(async move {
        store.deliver_to_successor(&session_id, event).await?;
        Ok(())
      })
    }));
    // Every prompt document of a worker launch is read before its process starts. Only a launch that gets this far
    // drops the run's refusal count, so each refusal before the process counts toward the attempt bound.
    self.clear_prompt_refusals(session_id, run_id);
    let process_result = match worker.run().await {
      Err(error) if error.downcast_ref::<StartRefusedByStop>().is_some() => return Err(error),
      result => result,
    };
    if process_result.is_err() {
      worker.terminate().await?;
    }
    // The agent has run. The end of the run is no part of its start.
    read_set::end();
    self.end_worker_run(meta, run, option, process_result, None, EndSource::Observed).await
  }

  /// The one end-of-run handling of a worker run: it classifies the process result, records the run's end, and runs
  /// the first-launch follow-up. A first launch, a re-attach follow and a boot drain all end here.
  pub(super) async fn end_worker_run(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    option: &BackendOption,
    process_result: anyhow::Result<i32>,
    ended_at: Option<UtcDateTime>,
    source: EndSource,
  ) -> anyhow::Result<()> {
    // Open before the finish writes the terminal fact, so a driver that reads the fact also sees the end open.
    let _run_end = self.open_run_end(&meta.id, &run.id);
    let (exit_code, error_text) = match process_result {
      Ok(exit_code) => (exit_code, String::new()),
      Err(error) if master_run::is_launch_stopped(&error) => {
        // The store recorded the run as stopped when it refused the launch: the stop is the run's result, not an error.
        tracing::info!(target: "charliebot_tasks", session_id = %meta.id, run_id = %run.id, "task_run_stopped");
        (-1, String::new())
      }
      Err(error) => {
        self.record_worker_error(meta, run, &error).await?;
        (-1, error.to_string())
      }
    };
    // The finish claims the inputs the live process delivered before the terminal fact is written, because a claim after
    // it is refused. The Run's live-input state is released once its end is recorded, on every path.
    let finished: anyhow::Result<_> = async {
      #[cfg(feature = "test-hooks")]
      self.pause_at_run_end_for_test(&run.id, RunEndPoint::BeforeFinish).await;
      let facts = self.features.store.load_all_facts(&meta.id)?;
      let delivered = crate::midturn_delivery::delivered_input_ids(&facts, &run.id);
      crate::midturn_delivery::claim_finish_inputs(
        self.dispatch.as_ref(),
        meta,
        &run.id,
        run.kind,
        delivered,
        exit_code == 0,
      )
      .await?;
      self.finalize_worker_run(meta, run, option, exit_code, &error_text, ended_at, source).await
    }
    .await;
    charliebot_services::midturn_delivery::release_run(&run.id);
    let durable = finished?;
    #[cfg(feature = "test-hooks")]
    self.pause_at_run_end_for_test(&run.id, RunEndPoint::AfterFinish).await;
    // Read after the finish: the finish keeps the stored pid, so a stop requested between the
    // process end and the finish is in the facts this read sees. A stop requested after the finish
    // is recorded by `request_stop` for a run that may still continue, and `continue_outside_stop`
    // checks it under the lock.
    let fresh = self.features.store.read_run_sync(&meta.id, &run.id)?.ok_or_else(|| {
      StoreError::not_found(run_records::run_not_found_in_task_text(&run.id, &meta.id))
    })?;
    let outside_stop = self.outside_end(meta, run, option, exit_code, source, &fresh).await?;
    self.after_worker_run(meta, &fresh, &durable, outside_stop, source).await
  }

  /// Record the error that ended a worker run. A refused launch keeps its own event, and a member failure that fails
  /// over enters the failure map that decides the failover. Every other error is logged.
  pub(super) async fn record_worker_error(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    error: &anyhow::Error,
  ) -> anyhow::Result<()> {
    let session_id = meta.id.as_str();
    let run_id = run.id.as_str();
    if let Some(refusal) = error.downcast_ref::<LaunchRefused>() {
      tracing::warn!(target: "charliebot_tasks", session_id, run_id, error = %refusal.message, failure = ?refusal.failure, "task_run_launch_refused");
      if refusal.failure.fails_over() {
        let failure = QuotaFailure {
          resets_at: refusal.resets_at,
          message: refusal.message.clone(),
          reason: refusal.failure.availability_reason().map(str::to_string),
          account_label: None,
        };
        self
          .quota_failures
          .lock()
          .expect("worker quota failure map is not poisoned")
          .insert((session_id.to_string(), run_id.to_string()), failure);
      }
      let quota = Some(refusal.failure == MemberFailure::Quota);
      self.record_launch_error_event(session_id, run_id, &refusal.message, quota).await?;
    } else if let Some(quota) = error.downcast_ref::<QuotaExhaustedError>() {
      tracing::warn!(target: "charliebot_tasks", session_id, run_id, error = %quota, "task_run_quota_exhausted");
      let resets_at = quota
        .resets_at
        .map(|value| value.format(&Rfc3339))
        .transpose()?
        .map(|value| UtcDateTime::parse(&value))
        .transpose()?;
      let failure = QuotaFailure {
        resets_at,
        message: quota.to_string(),
        reason: quota.failure().availability_reason().map(str::to_string),
        account_label: quota.account_label().map(str::to_string),
      };
      self
        .quota_failures
        .lock()
        .expect("worker quota failure map is not poisoned")
        .insert((session_id.to_string(), run_id.to_string()), failure);
    } else if error.downcast_ref::<SilentTurnError>().is_some() {
      tracing::error!(target: "charliebot_tasks", session_id, run_id, error = %error, "task_run_silence_ended");
      if let Err(record_error) =
        self.record_launch_error_event(session_id, run_id, &error.to_string(), None).await
      {
        tracing::error!(
          target: "charliebot_tasks",
          session_id,
          run_id,
          error = %record_error,
          "task_run_silence_error_record_failed"
        );
      }
    } else {
      tracing::error!(target: "charliebot_tasks", session_id, run_id, error = %error, "task_run_failed");
    }
    Ok(())
  }

  /// Give a new worker run the checkout of the latest run, and make it continue a successful review that no blocked
  /// report followed. `parent_reports` is the read made before the control lock, if one was made.
  pub(super) async fn inherit_worker_continuation_after(
    &self,
    meta: &SessionMetadata,
    run: &mut RunRecord,
    parent_reports: Option<&ParentReportRead>,
  ) -> StoreResult<()> {
    let Some(latest) = self.features.store.list_run_records_sync(&meta.id)?.last().cloned() else {
      return Ok(());
    };
    let facts = self.features.store.node_state(&meta.id)?;
    if !facts.task()?.close_events.is_empty()
      && !reopen::reopened_worker(&self.features, meta, &facts)?
    {
      return Ok(());
    }
    run.repo_path = latest.repo_path.clone();
    run.base_branch = latest.base_branch.clone();
    run.branch_name = latest.branch_name.clone();
    run.worktree_path = latest.worktree_path.clone();
    if latest.kind == RunKind::Review
      && facts.runs.terminal_outcome(&latest.id)? == Some(RunOutcomeKind::Success)
      && !self.read_parent_reports(meta, &latest, parent_reports)?.blocked
    {
      // A wake continues the latest review and reads the head that review reads (`continued_review`).
      let continued =
        crate::work_commits::continued_review(&self.features.store, &meta.id, &latest).await?;
      run.work_commits = continued.work_commits;
      run.review_start_sha = continued.review_start_sha;
      run.kind = RunKind::Review;
      run.review_of_run_id = latest.review_of_run_id;
      run.backend = latest.backend;
      run.model = latest.model;
    }
    Ok(())
  }

  /// [`Self::inherit_worker_continuation_after`] with no earlier read of the parent's reports.
  #[cfg(test)]
  pub(super) async fn inherit_worker_continuation(
    &self,
    meta: &SessionMetadata,
    run: &mut RunRecord,
  ) -> StoreResult<()> {
    self.inherit_worker_continuation_after(meta, run, None).await
  }

  pub(super) fn run_continuation(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    option: &BackendOption,
    snapshot: &PromptSnapshot,
    facts: &NodeFacts,
    runs: &RunFacts,
  ) -> anyhow::Result<Option<RunContinuation>> {
    // An outside stop's continuation resumes the conversation of the run it continues, which is
    // its previous record.
    let continuation = outside_stop::is_continuation(&meta.id, run);
    let wake = is_round_wake(&meta.id, run);
    if !continuation && !wake && (run.sequence_ref.is_some() || run.retry_of_run_id.is_some()) {
      return Ok(None);
    }
    // A review that the server spawns starts fresh: an earlier review's conversation, handoff and landing record are
    // not its own. A dispatch wake (its input batch is claimed) and an outside stop's continuation resume the
    // conversation they follow.
    if run.kind == RunKind::Review && run.input_event_ids.is_empty() && !continuation {
      return Ok(None);
    }
    if meta.task.as_ref().is_some_and(|task| task.task_type == Some(TaskType::ColdRead)) {
      return Ok(None);
    }
    // A reopened worker's conversation is its last work run's, so the review run that
    // followed that run is skipped.
    let reopened = run.kind == RunKind::Work && !facts.task()?.close_events.is_empty();
    let mut previous = None;
    for record in self.features.store.list_run_records_sync(&meta.id)? {
      if record.id != run.id && !(reopened && record.kind == RunKind::Review) {
        previous = Some(record);
      }
    }
    let Some(previous) = previous else {
      return Ok(None);
    };
    if run.kind == RunKind::Review {
      if previous.kind != RunKind::Review
        || previous.review_of_run_id != run.review_of_run_id
        || (!continuation && runs.terminal_outcome(&previous.id)? != Some(RunOutcomeKind::Success))
      {
        return Ok(None);
      }
    } else if run.kind == RunKind::Work {
      if !facts.task()?.close_events.is_empty()
        && !reopen::reopened_worker(&self.features, meta, facts)?
      {
        return Ok(None);
      }
    } else if !(run.kind == RunKind::Iteration && (continuation || wake)) {
      // An improve iteration's continuation resumes the conversation its stopped or waiting run left.
      return Ok(None);
    }
    // A previous run whose prompt snapshot is gone cannot show that its prompt matches this run's, so this run starts
    // fresh from the session's chat.
    let snapshot_missing =
      previous.prompt_snapshot_ref.as_deref().is_some_and(|path| !Path::new(path).is_file());
    let prior_hash = previous
      .prompt_snapshot_ref
      .as_deref()
      .filter(|_| !snapshot_missing)
      .map(|path| -> anyhow::Result<String> {
        let text =
          fs::read_to_string(path).with_context(|| format!("reading prompt snapshot {path}"))?;
        let snapshot: Value =
          serde_json::from_str(&text).with_context(|| format!("parsing prompt snapshot {path}"))?;
        snapshot
          .get("prompt_hash")
          .and_then(Value::as_str)
          .map(str::to_string)
          .ok_or_else(|| anyhow!("prompt snapshot {path} has no prompt_hash"))
      })
      .transpose()?;
    let reloads_instructions = self
      .features
      .hooks
      .backend_type_of(&option.backend_type)
      .is_some_and(|registration| registration.traits.worker_resume_reloads_instructions);
    let cfg = self.features.config.get()?;
    let matched = native_continuation_matches(
      previous.native_session_id.as_deref(),
      prior_hash.as_deref(),
      previous.backend.as_deref(),
      previous.model.as_deref(),
      &snapshot.prompt_hash(),
      &cfg,
      option,
      // A worker's instructions reach some backends through a channel that a resumed conversation does not reload
      // (Codex takes them as a `--profile`), so there a changed prompt hash starts a follow-up run fresh.
      reloads_instructions,
    );
    // A review that cannot resume the conversation it follows starts fresh, as a spawned review does: the earlier
    // review's handoff is not the new review's own context.
    if run.kind == RunKind::Review && !matched {
      return Ok(None);
    }
    let reset_reason = match previous.native_session_id.as_deref().filter(|_| matched) {
      _ if snapshot_missing => {
        Some(session_anchors::PROMPT_SNAPSHOT_MISSING_RESET_REASON.to_string())
      }
      None => Some(unresumed_reason(&cfg, &previous, option)),
      // The transcript of a reopened or waiting worker may have left this host, which the resume cannot read.
      Some(id) if (reopened || wake) && !self.native_conversation_held(option, id)? => {
        Some(session_anchors::CONVERSATION_MISSING_RESET_REASON.to_string())
      }
      Some(_) => None,
    };
    let native_id = if reset_reason.is_none() { previous.native_session_id.clone() } else { None };
    Ok(Some(RunContinuation { previous, native_id, reset_reason, snapshot_missing }))
  }

  /// Whether the backend of *option* still holds the native conversation *native_id* on this host.
  fn native_conversation_held(
    &self,
    option: &BackendOption,
    native_id: &str,
  ) -> anyhow::Result<bool> {
    let cfg = self.features.config.get()?;
    self
      .features
      .hooks
      .lifecycle_for(&option.backend_type)?
      .holds_native_conversation(&cfg, option, native_id)
  }

  pub(super) async fn prepare_worktree(
    &self,
    cfg: &CharlieBotConfig,
    meta: &SessionMetadata,
    run: &RunRecord,
    repo_path: &Path,
  ) -> anyhow::Result<(String, String, String, String)> {
    let (base_branch, remote_tip) = match run
      .base_branch
      .clone()
      .or_else(|| meta.task.as_ref().and_then(|task| task.base_branch.clone()))
    {
      Some(base_branch) => (base_branch, None),
      None => {
        let (default_branch, remote_tip) =
          git::git_remote_default_branch_and_tip(repo_path).await?;
        (remote_ref(&default_branch), remote_tip)
      }
    };
    let branch_name = run.branch_name.clone().unwrap_or_else(|| {
      format!("{TASK_BRANCH_PREFIX}{}-{}", OffsetDateTime::now_utc().unix_timestamp(), &run.id[..8])
    });
    let worktree_root = PathBuf::from(&cfg.paths.worktree_dir);
    fs::create_dir_all(&worktree_root)
      .with_context(|| format!("creating worktree root {}", worktree_root.display()))?;
    let worktree_path = worktree_root.join(git::git_worktree_dir_name(&branch_name));
    let resolution =
      git::resolve_base_branch(repo_path, &base_branch, remote_tip.as_deref()).await?;
    let task_type = meta.task.as_ref().and_then(|task| task.task_type);
    // The record names the landing base. The start point is the requested base, which the worktree is cut from and
    // which the returned value keeps for the worker's prompt. Only a landing task resolves a landing base: a task
    // branch start lands on its owner's base, which the owner's own preparation judged for publication, so only
    // another landing base is judged here. A task that never lands keeps the requested base.
    let landing_base = if delivery_mode::lands(task_type) {
      work_branch::landing_base(
        &self.features.store,
        repo_path,
        meta.task_parent_id.as_deref(),
        &base_branch,
      )
      .await?
    } else {
      base_branch.clone()
    };
    let landing_published = landing_base != base_branch || resolution.published;
    // Judged before the worktree exists: a landing base that origin lacks would fail the review's landing after the
    // whole work.
    delivery_mode::require_published_base(task_type, &landing_base, landing_published)
      .map_err(anyhow::Error::msg)?;
    git::git_add_worktree(repo_path, &resolution, &branch_name, &worktree_path).await?;
    let worktree_path = worktree_path
      .canonicalize()
      .with_context(|| format!("resolving worktree {}", worktree_path.display()))?;
    self
      .features
      .store
      .record_observation(
        &meta.id,
        &run.id,
        Map::from_iter([
          (OBSERVATION_REPO_PATH.to_string(), json!(repo_path.to_string_lossy())),
          (OBSERVATION_BASE_BRANCH.to_string(), json!(landing_base)),
          (OBSERVATION_BRANCH_NAME.to_string(), json!(branch_name)),
          (OBSERVATION_WORKTREE_PATH.to_string(), json!(worktree_path.to_string_lossy())),
        ]),
      )
      .await?;
    Ok((
      base_branch,
      branch_name,
      worktree_path.to_string_lossy().into_owned(),
      resolution.start_point,
    ))
  }

  pub(super) async fn worker_outcome(
    &self,
    run_dir: &Path,
    option: &BackendOption,
  ) -> anyhow::Result<String> {
    if !self.result_succeeded(run_dir, option).await? {
      return Ok(RunOutcomeKind::Failed.as_str().to_string());
    }
    // A run that could run no command did no work, whatever its result says; see `no_work`.
    let events_path = run_dir.join(run_records::RUN_EVENTS_NAME);
    let ended_without_work =
      tokio::task::spawn_blocking(move || no_work::ended_without_work(&events_path))
        .await
        .context("joining run no-work reader")??;
    let outcome = if ended_without_work { RunOutcomeKind::Failed } else { RunOutcomeKind::Success };
    Ok(outcome.as_str().to_string())
  }

  /// Whether the run's result event reports success: the raw log's result, else the events log's.
  pub(super) async fn result_succeeded(
    &self,
    run_dir: &Path,
    option: &BackendOption,
  ) -> anyhow::Result<bool> {
    let raw_path = run_dir.join(run_records::RAW_LOG_NAME);
    if raw_path.is_file() {
      let translate = crate::native_session::fresh_translate(&self.features, option, Some(run_dir));
      let (_, result, _) =
        charliebot_agents::transport::recovery::scan_result_exit(&raw_path, translate)?;
      if result.as_ref().is_some_and(result_success) {
        return Ok(true);
      }
    }
    let events_path = run_dir.join(run_records::RUN_EVENTS_NAME);
    if events_path.is_file() {
      let events_path = events_path.clone();
      if tokio::task::spawn_blocking(move || events_log_result_success(&events_path))
        .await
        .context("joining run result reader")??
      {
        return Ok(true);
      }
    }
    Ok(false)
  }
}

/// Whether a run continues an iteration that waited for a trigger: an iteration run that claims inputs before it
/// launches.
fn is_round_wake(session_id: &str, run: &RunRecord) -> bool {
  run.kind == RunKind::Iteration
    && !run.input_event_ids.is_empty()
    && !outside_stop::is_continuation(session_id, run)
}

/// Why a previous run's conversation does not resume, in the words the run's handoff states.
fn unresumed_reason(
  cfg: &CharlieBotConfig,
  previous: &RunRecord,
  option: &BackendOption,
) -> String {
  if let Some(backend) =
    previous.backend.as_deref().filter(|backend| !backend_holds_conversation(cfg, backend, option))
  {
    return session_anchors::backend_switch_reset_reason(backend, &option.id);
  }
  if let Some(model) = previous.model.as_deref().filter(|model| *model != option.model) {
    return session_anchors::model_switch_reset_reason(model, &option.model);
  }
  if previous.native_session_id.is_none() {
    "the previous run recorded no native conversation id, so this run starts a fresh native conversation".to_string()
  } else {
    "this task's managed instructions or sources changed since the previous run, so this run starts a fresh native conversation"
      .to_string()
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::prompts::PromptSnapshot;
  use crate::test_fixtures;
  use crate::test_support::task_runtime_over;
  use charliebot_core::config::BackendOption;
  use charliebot_store::HistoryWork;
  use serde_json::json;

  #[tokio::test]
  async fn dispatch_manager_turn_reads_its_batch_from_a_large_history() {
    let home = tempfile::tempdir().unwrap();
    let features = test_fixtures::claude_features(
      &home.path().join("home"),
      &test_fixtures::claude_config(None),
    );
    let tasks = task_runtime_over(features);
    let features = &tasks.features;
    let meta = test_fixtures::manager_session(
      features,
      "dispatch-large-history",
      "fable",
      None,
      "claude-dispatch",
    )
    .await;
    features
      .store
      .append_chat_event(
        &meta.id,
        json!({"id":"large-unrelated-history", "type":"assistant", "content":"x".repeat(256 * 1024)}),
      )
      .await
      .unwrap();
    features
      .store
      .append_chat_event(
        &meta.id,
        json!({"id":"dispatch-input", "type":"user", "content":"Run the queued task"}),
      )
      .await
      .unwrap();
    let scan =
      features.store.scan_live_facts(&meta.id).unwrap().expect("the history scan completes");
    assert!(features.store.seal_scanned_facts(&meta.id, &scan).unwrap());
    features.store.evict_recovery_history(&meta.id);

    let mut run = manager_run_record(&meta.id, "dispatch-large-history-run", "fable", None);
    run.input_event_ids = vec!["dispatch-input".to_string()];
    let run_dir = features.store.run_dir(&meta.id, &run.id);
    std::fs::create_dir_all(run_dir.parent().unwrap()).unwrap();
    std::fs::write(&run_dir, "the test stops before starting a backend").unwrap();
    let option = BackendOption {
      id: "fable".to_string(),
      label: "Fable".to_string(),
      model: "claude-fable-5-1".to_string(),
      prompt_overlay: None,
      billing: None,
      backend_type: "cc-claude".to_string(),
      type_fields: Default::default(),
      visible: true,
    };
    let config = features.config.get().unwrap();
    let before: HistoryWork = features.store.history_work();

    let error = tasks
      .adapter
      .execute_manager_turn(
        &config,
        &meta,
        &run,
        &option,
        &PromptSnapshot::default(),
        &mut LaunchTimer::start(),
      )
      .await
      .expect_err("the occupied run path stops the test before it starts a backend");

    assert!(
      error.to_string().contains("dispatch-large-history-run"),
      "the failure names its run path: {error:#}"
    );
    let after = features.store.history_work();
    assert_eq!(after.file_reads - before.file_reads, 0, "dispatch reads no whole chat log");
    assert_eq!(after.full_folds - before.full_folds, 0, "dispatch selects from sealed task facts");
    assert_eq!(
      after.event_history_views - before.event_history_views,
      0,
      "dispatch creates no whole-history view"
    );
  }
}
