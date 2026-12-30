//! The after-run chain: a finished run is recorded, then its cold-read and review follow-ups run.

use super::model::*;
use super::outside_stop;
use super::review_spawn::{PreparedReview, reviews_of};
use super::support::*;
use crate::cold_read::{self, ColdReadOutcome};
use crate::cold_read_reread::{self, Judgment};
use crate::completion::{
  CompletionEvidence, LANDING_REF_PREFIX, LandingEvidence, SPEC_REF_PREFIX, review_ref, run_ref,
};
use crate::conditions_check;
use crate::delivery_mode::Delivery;
use crate::handoff::HandoffSource;
use crate::land::review_rebase::record_head_left_by_review;
use crate::later_run::{EndSource, later_run_claims_report_in_store, recovered_end_waits_in_store};
use crate::page_read;
use crate::review_supersession::review_superseded;
use crate::review_verdict;
use crate::spawner_backends;
use crate::spawner_prompt;
use crate::work_landing::WorkLanding;
use crate::worker_idle_compaction;
use anyhow::{Context, anyhow};
use charliebot_agents::provider_refusal;
use charliebot_agents::quota_ledger::CooldownReason;
use charliebot_agents::slot_failure;
use charliebot_agents::transport::cgroup::SessionCgroupConfig;
use charliebot_core::config::CallClass;
#[cfg(feature = "test-hooks")]
use charliebot_core::event_types;
use charliebot_core::fsutil;
use charliebot_core::text_repr;
use charliebot_services::sequence::QuotaFailure;
use charliebot_store::StoreError;
use charliebot_store::control_events::{self};
use charliebot_store::metadata::{
  COLD_READ_PAGE_PATH_FIELD, SessionMetadata, TaskType, UtcDateTime,
};
use charliebot_store::run_records::{
  self, OutsideStop, RunFacts, RunKind, RunOutcomeKind, RunRecord,
};
use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::sync::Arc;

/// The run of the node other than `run` that follows it: a retry registers after its attempt
/// ends and starts after it, and a retry that a crash left registered has not started. The run
/// listing sorts unstarted runs first, so the listing's order cannot name the successor. A run
/// that never started and ended after `run` ended is a successor refused before its process
/// launched: it follows `run`, and its own end carries the outcome. One that ended before `run`
/// ended is an earlier attempt, so it follows nothing; that record is logged, and a queued run
/// that has not ended still follows.
pub(super) fn follower_of<'a>(run: &RunRecord, runs: &'a [RunRecord]) -> Option<&'a RunRecord> {
  runs.iter().find(|other| {
    other.id != run.id
      && match other.started_at {
        Some(started) => run.started_at.is_some_and(|own| started > own),
        None => match other.ended_at {
          None => true,
          Some(ended) if run.ended_at.is_some_and(|run_ended| ended > run_ended) => true,
          Some(_) => {
            tracing::warn!(
              target: "charliebot_tasks",
              session_id = %other.session_id,
              run_id = %other.id,
              "follower_skips_unstarted_ended_run"
            );
            false
          }
        },
      }
  })
}

/// What `review_spawn_gate` decides for `maybe_spawn_review`: report `Done`, or spawn with the fresh
/// listing the gate read.
enum ReviewGate {
  Done(ReviewSpawnOutcome),
  Spawn { work_run: Box<RunRecord>, runs: Vec<RunRecord>, existing: Vec<RunRecord> },
}

/// The review of `existing` that already covers a new attempt of its work run, when the folded run
/// facts say one does: the registered retry of `retry_of`'s empty review, a review that ended in
/// Success other than the retried one, or a review still in flight. Returns its record.
fn covering_review(
  run_facts: &RunFacts,
  existing: &[RunRecord],
  retry_of: Option<&RunRecord>,
) -> anyhow::Result<Option<RunRecord>> {
  if let Some(empty) = retry_of
    && let Some(retry) = follower_of(empty, existing)
  {
    // The empty review's retry is registered already: it carries the outcome, so the retry
    // fires at most once.
    return Ok(Some(retry.clone()));
  }
  for review_run in existing {
    // A retry follows the empty review that it retries: that review's Success does not block
    // the retry.
    if run_facts.terminal_outcome(&review_run.id)? == Some(RunOutcomeKind::Success)
      && retry_of.is_none_or(|empty| empty.id != review_run.id)
    {
      return Ok(Some(review_run.clone()));
    }
  }
  for review_run in existing {
    if run_facts.terminal_outcome(&review_run.id)?.is_none() {
      return Ok(Some(review_run.clone()));
    }
  }
  Ok(None)
}

impl TaskExecutionAdapter {
  /// `outside_stop` names the outside end the run's process took, when it took one (see
  /// `outside_stop`).
  pub(crate) async fn after_worker_run(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    durable_outcome: &str,
    outside_stop: Option<OutsideStop>,
    source: EndSource,
  ) -> anyhow::Result<()> {
    let result =
      self.after_worker_run_inner(meta, run, durable_outcome, outside_stop, source).await;
    // Every end of a worker run reaches here, after its follow-up has registered any review in the worktree.
    self.remove_idle_worktree_target(&meta.id, run).await;
    // The arm is an optimization: its failure is logged and does not fail the run's chain.
    if let Err(error) = worker_idle_compaction::arm_paused_worker(self, &meta.id).await {
      tracing::error!(target: "charliebot_tasks", session = %meta.id, error = ?error, "worker_idle_compaction_arm_failed");
    }
    self.dispatch.dispatch_pending(&meta.id).await?;
    result
  }

  /// Test hooks over the worker's delivery chain (feature `test-hooks`): one run's chain for its durable outcome, and
  /// the quota failure a launch records before its chain runs.
  #[cfg(feature = "test-hooks")]
  pub async fn after_worker_run_for_test(
    &self,
    session_id: &str,
    run_id: &str,
    outcome: &str,
  ) -> anyhow::Result<()> {
    let meta = self.features.store.load_task_meta(session_id).await?;
    let run = self
      .features
      .store
      .read_run_sync(session_id, run_id)?
      .ok_or_else(|| anyhow!(run_records::run_not_found_in_task_text(run_id, session_id)))?;
    self.after_worker_run(&meta, &run, outcome, None, EndSource::Observed).await
  }

  #[cfg(feature = "test-hooks")]
  pub fn record_quota_failure_for_test(
    &self,
    session_id: &str,
    run_id: &str,
    resets_at: Option<UtcDateTime>,
  ) {
    let failure = QuotaFailure {
      resets_at,
      message: "synthetic quota error".to_string(),
      reason: Some(event_types::QUOTA_REASON_QUOTA_ERROR.to_string()),
      account_label: None,
    };
    self
      .quota_failures
      .lock()
      .expect("worker quota failure map is not poisoned")
      .insert((session_id.to_string(), run_id.to_string()), failure);
  }

  /// Test hook: the member failure of one class (`reason`, a switch event reason) that a run's end records, with no
  /// stated reset.
  #[cfg(feature = "test-hooks")]
  pub fn record_failure_class_for_test(&self, session_id: &str, run_id: &str, reason: &str) {
    let failure = QuotaFailure {
      resets_at: None,
      message: format!("synthetic {reason} error"),
      reason: Some(reason.to_string()),
      account_label: None,
    };
    self
      .quota_failures
      .lock()
      .expect("worker quota failure map is not poisoned")
      .insert((session_id.to_string(), run_id.to_string()), failure);
  }

  pub(super) async fn after_worker_run_inner(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    durable_outcome: &str,
    outside_stop: Option<OutsideStop>,
    source: EndSource,
  ) -> anyhow::Result<()> {
    let session_id = meta.id.as_str();
    if let Some(sequence_ref) = &run.sequence_ref {
      let Some(controller) = self.owning_controller(&sequence_ref.kind) else {
        // A Run whose owning package is gone only logs its finish.
        tracing::warn!(
          target: "charliebot_tasks",
          session_id,
          run_id = %run.id,
          owner_ref = %sequence_ref.owner_ref,
          "sequence_run_without_controller"
        );
        return Ok(());
      };
      // A continued run leaves the owner's end step for its continuation's end, which the owner
      // awaits.
      if outside_stop.is_some()
        && controller.continues_outside_stop()
        && self.continue_outside_stop(meta, run).await?
      {
        return Ok(());
      }
      let tree = self.sequence_tree()?;
      // The failure stays recorded: the owner that settles the run's launch takes it from here.
      let quota_failure = self.quota_failure_of(session_id, &run.id);
      controller.after_run(session_id, run, quota_failure.as_ref(), &tree).await?;
      return Ok(());
    }

    if let Some(stop) = outside_stop {
      if self.continue_outside_stop(meta, run).await? {
        return Ok(());
      }
      if outside_stop::is_continuation(session_id, run) {
        let first =
          outside_stop::continued_stop(&self.features.store, session_id, run)?.unwrap_or(stop);
        let summary = outside_stop::second_stop_summary(first, stop);
        self.report_failure_to_parent(session_id, run, durable_outcome, Some(&summary)).await?;
        return Ok(());
      }
    }
    let quota_failure = self.take_quota_failure(session_id, &run.id);
    let failover_left = self.take_failover_left(session_id, &run.id);
    // Any run that ended on a member failure which records the member out, with the shared classification's reason.
    // That holds whether a pool chose the member or the request named it: one out record is shared by every pool that
    // lists it.
    if let Some(failure) = quota_failure.as_ref()
      && let Some(reason) = failure.reason.as_deref()
      && let Some(backend) = run.backend.as_deref()
    {
      let cfg = self.features.config.get()?;
      let pool = Arc::clone(&self.pool);
      let selector = pool.selector(&cfg);
      let failed = spawner_backends::failed_run_backend_id(&cfg, &pool, meta, run, backend)?;
      slot_failure::record_session_failure(
        &selector,
        meta,
        &failed,
        failure.account_label.as_deref(),
        reason,
        &failure.message,
        failure.resets_at,
        UtcDateTime::now(),
      )?;
    }

    // A recovered end waits while a later run of the task is queued or live, as the startup replay waits (`replay_skips`):
    // that run's end owns the task's next step. The outcome is already recorded.
    if source == EndSource::Recovered
      && let Some(outcome) = RunOutcomeKind::parse(durable_outcome)
      && recovered_end_waits_in_store(&self.features.store, meta, run, outcome)?
    {
      return Ok(());
    }
    // A verify run that ends with no RESULT trailer records its backend fault whether it exited 0 or failed, before
    // any delivery branch reads the run. A member failure recorded above already explains the missing trailer, and a
    // second record would replace its recovery time and reason with the iteration cooldown's.
    if matches!(
      RunOutcomeKind::parse(durable_outcome),
      Some(RunOutcomeKind::Success | RunOutcomeKind::Failed)
    ) && quota_failure.as_ref().is_none_or(|failure| failure.reason.is_none())
    {
      self.record_empty_verify_verdict(meta, run).await?;
    }
    if run.kind == RunKind::ConditionsCheck {
      return self
        .after_conditions_check_run(meta, run, durable_outcome, quota_failure.as_ref(), source)
        .await;
    }
    if run.kind == RunKind::Review {
      return self
        .after_review_run(meta, run, durable_outcome, quota_failure, failover_left, false, source)
        .await;
    }
    if run.kind == RunKind::Work
      && durable_outcome == RunOutcomeKind::Success.as_str()
      && self.report_declared_blocker_to_parent(meta, run, source).await?
    {
      return Ok(());
    }
    let task_type = meta.task.as_ref().and_then(|task| task.task_type);
    if task_type == Some(TaskType::ColdRead)
      && matches!(
        RunOutcomeKind::parse(durable_outcome),
        Some(RunOutcomeKind::Success | RunOutcomeKind::Failed)
      )
    {
      return self.after_cold_read_run(meta, run, durable_outcome).await;
    }
    // A script-run work run whose spec lists a test condition waits for its conditions check, which decides its delivery.
    // A run that pauses on a trigger or an input has delivered nothing yet: the work run that follows gets the check.
    if run.kind == RunKind::Work
      && durable_outcome == RunOutcomeKind::Success.as_str()
      && conditions_check::requires_check(meta.task.as_ref()).map_err(anyhow::Error::msg)?
    {
      if self.completion.pause_delivery(session_id, &run.id)?.is_some() {
        return Ok(());
      }
      return self.start_conditions_check(meta, run, None, source).await;
    }
    if durable_outcome == RunOutcomeKind::Success.as_str() {
      if spawner_prompt::reviewer_run_follows(meta.task.as_ref()) {
        let completion = Arc::clone(&self.completion);
        if completion.pause_delivery(session_id, &run.id)?.is_some() {
          return Ok(());
        }
        if let ReviewSpawnOutcome::NoReviewer(reason) =
          self.maybe_spawn_review(session_id, run, None).await?
        {
          self.report_no_reviewer_to_parent(meta, run, &reason, source).await?;
        }
        return Ok(());
      }
      self.cleanup_worktree_if_delivered(session_id, run).await?;
      return Ok(());
    }
    if matches!(
      RunOutcomeKind::parse(durable_outcome),
      Some(RunOutcomeKind::Failed | RunOutcomeKind::Interrupted)
    ) {
      let mut summary = None;
      if let Some(failure) =
        quota_failure.as_ref().filter(|_| durable_outcome == RunOutcomeKind::Failed.as_str())
      {
        match self
          .fail_over_quota(meta, run, failure, HandoffSource::WorkerRun { run }, failover_left)
          .await?
        {
          Failover::Moved => return Ok(()),
          Failover::Exhausted(message) => summary = Some(message),
          Failover::NoMember => summary = Some(self.single_model_failure_summary(meta, run).await?),
        }
      }
      // A recovered end records its outcome and sends no report while a later run of the task claims the task's
      // next report; see `later_run_claims_report_in_store`.
      if source == EndSource::Recovered
        && later_run_claims_report_in_store(&self.features.store, meta, run)?
      {
        return Ok(());
      }
      self.report_failure_to_parent(session_id, run, durable_outcome, summary.as_deref()).await?;
    }
    Ok(())
  }

  /// A verify run that ended, by exit 0 or by failure, with no `RESULT:` trailer in its report produced an empty
  /// verdict: the member that produced it records a failure — a bare provider refusal sorts by the shared classifier with its stated reset
  /// time, anything else is an iteration failure — so the pool cools it instead of picking it again. A report that
  /// carries the trailer, a non-verify task, and a run with no recorded backend record nothing.
  async fn record_empty_verify_verdict(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
  ) -> anyhow::Result<()> {
    if meta.task.as_ref().and_then(|task| task.task_type) != Some(TaskType::Verify) {
      return Ok(());
    }
    let Some(backend) = run.backend.as_deref().filter(|backend| !backend.is_empty()) else {
      return Ok(());
    };
    let events_log =
      self.features.store.run_dir(&meta.id, &run.id).join(run_records::RUN_EVENTS_NAME);
    let report = read_worker_summary_file(&events_log).await?.unwrap_or_default();
    if crate::verify_trailer::report_has_result_trailer(&report) {
      return Ok(());
    }
    let now = UtcDateTime::now();
    let (reason, resets_at, detail) = match provider_refusal::bare_answer_refusal(&report) {
      Some(refusal) => (
        refusal.failure.availability_reason().expect("a bare refusal records a reason"),
        refusal.resets_at,
        format!("verify run {} returned a provider refusal with no RESULT trailer", run.id),
      ),
      None => (
        CooldownReason::IterationFailure.event_reason(),
        None,
        format!("verify run {} left no RESULT trailer", run.id),
      ),
    };
    let cfg = self.features.config.get()?;
    let selector = self.pool.selector(&cfg);
    let failed = spawner_backends::failed_run_backend_id(&cfg, &self.pool, meta, run, backend)?;
    slot_failure::record_session_failure(
      &selector, meta, &failed, None, reason, &detail, resets_at, now,
    )?;
    Ok(())
  }

  /// The cold-read delivery chain: report the answer, retry the next backend, or report that every model failed
  /// (`_after_cold_read_run`). An empty answer is a failed attempt. A retry takes a new work run in the same child, and
  /// only an open task's newest failed attempt takes one. A closed child is settled: a boot replay of it takes no step.
  pub(crate) async fn after_cold_read_run(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    durable_outcome: &str,
  ) -> anyhow::Result<()> {
    let session_id = meta.id.as_str();
    let store = &self.features.store;
    if store.node_facts(session_id)?.task()?.task_state != "open" {
      tracing::info!(target: "charliebot_tasks", session_id, run_id = %run.id, "cold_read_replay_closed_task");
      return Ok(());
    }
    let error = if durable_outcome == RunOutcomeKind::Success.as_str() {
      let events_log = store.run_dir(session_id, &run.id).join(run_records::RUN_EVENTS_NAME);
      match read_worker_summary_file(&events_log).await? {
        // A reader fault is a failed attempt, so the next backend reads the page and no verdict is reported.
        Some(answer) => match cold_read_reread::judge(&answer) {
          Judgment::ReaderFault(reason) => format!("reader fault: {reason}"),
          Judgment::Read { .. } => return self.complete_cold_read(meta, run, &answer).await,
        },
        None => "empty final answer".to_string(),
      }
    } else {
      self.cold_read_attempt_error(session_id, run).await?
    };
    let work_runs = store
      .list_run_records_sync(session_id)?
      .into_iter()
      .filter(|record| record.kind == RunKind::Work)
      .collect::<Vec<_>>();
    // A retry registers only for an open task's newest failed attempt: a later work run is this attempt's retry.
    if follower_of(run, &work_runs).is_some() {
      tracing::info!(target: "charliebot_tasks", session_id, run_id = %run.id, "cold_read_retry_settled");
      return Ok(());
    }
    self.record_cold_read_attempt(meta, run, &error)?;
    let tried = work_runs.iter().filter_map(|record| record.backend.clone()).collect::<Vec<_>>();
    let cfg = self.features.config.get()?;
    let pool = Arc::clone(&self.pool);
    let parent_id = meta.task_parent_id.as_deref().unwrap_or_default();
    let selection = spawner_backends::select_verify_backend(
      &cfg,
      store,
      parent_id,
      CallClass::ColdRead,
      &tried,
      &pool,
      meta.needs_images(),
    )
    .await?;
    if let Some((backend, model, _tried)) = selection {
      let run_id =
        control_events::stable_run_id(session_id, &format!("cold-read:work:{}", work_runs.len()));
      {
        let guard = store.control_lock().await;
        let record = worker_run_record(session_id, &run_id, &backend, model.as_deref());
        let task_spec = canonical_task_spec_text(meta.task.as_ref())?;
        store.register_run_locked(&guard, session_id, record, task_spec.as_deref()).await?;
      }
      self.launch(session_id, &run_id)?;
      return Ok(());
    }
    let body = self.cold_read_report(meta, run, ColdReadOutcome::AllFailed)?;
    self
      .report_failure_to_parent(session_id, run, RunOutcomeKind::Failed.as_str(), Some(&body))
      .await
  }

  /// The success report, then the automatic completion closes the child (`_complete_cold_read`). A record that fails
  /// is stated in the report, and the child still closes: the answer is never read again on another model for it.
  pub(super) async fn complete_cold_read(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    answer: &str,
  ) -> anyhow::Result<()> {
    let backend_id =
      run.backend.as_deref().with_context(|| format!("cold-read run {} has no backend", run.id))?;
    let record_error = match self.record_cold_read_page(meta, run, backend_id, answer).await {
      Ok(()) => None,
      Err(error) => {
        let error = format!("{error:#}");
        tracing::warn!(
          target: "charliebot_tasks",
          session_id = %meta.id,
          run_id = %run.id,
          error = %error,
          "cold_read_record_failed"
        );
        Some(error)
      }
    };
    let outcome = match record_error.as_deref() {
      None => ColdReadOutcome::Answered { backend_id, answer },
      Some(error) => ColdReadOutcome::Unrecorded { backend_id, error },
    };
    let body = self.cold_read_report(meta, run, outcome)?;
    let completion = Arc::clone(&self.completion);
    match completion
      .evaluate_automatic_completion(&meta.id, &run.id, Some(&body), None, None, None)
      .await
    {
      Ok(_) => Ok(()),
      Err(StoreError::Conflict(blockers)) => {
        tracing::warn!(
          target: "charliebot_tasks",
          session_id = %meta.id,
          run_id = %run.id,
          blockers = ?blockers,
          "cold_read_delivery_close_blocked"
        );
        Ok(())
      }
      Err(error) => Err(error.into()),
    }
  }

  /// Records this run's read of its page in the page's session, when a session holds the page.
  async fn record_cold_read_page(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    backend_id: &str,
    answer: &str,
  ) -> anyhow::Result<()> {
    let page = &cold_spec(meta, &run.id)?.page_path;
    let config = self.features.config.get()?;
    let Some(owner) = page_read::owning_session(&config.charliebot_home, Path::new(page))? else {
      return Ok(());
    };
    page_read::record_run(&self.features, &owner, page, &run.id, backend_id, answer).await
  }

  /// The failed run's error for its attempt line: the error event, else its closing text, else a fallback.
  pub(super) async fn cold_read_attempt_error(
    &self,
    session_id: &str,
    run: &RunRecord,
  ) -> anyhow::Result<String> {
    let events_log =
      self.features.store.run_dir(session_id, &run.id).join(run_records::RUN_EVENTS_NAME);
    if events_log.is_file() {
      if let Some(error) = read_worker_error_file(&events_log).await? {
        return Ok(error);
      }
      if let Some(text) = read_worker_summary_file(&events_log).await? {
        return Ok(text);
      }
    }
    Ok(format!("run {} failed without a reportable output", run.id))
  }

  /// Record one failed attempt on the run's evidence file, which the report reads back (`_record_cold_read_attempt`).
  pub(super) fn record_cold_read_attempt(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    error: &str,
  ) -> anyhow::Result<()> {
    let cold = cold_spec(meta, &run.id)?;
    let evidence_path =
      self.features.store.run_dir(&meta.id, &run.id).join(cold_read::EVIDENCE_FILENAME);
    let mut evidence = if evidence_path.is_file() {
      serde_json::from_slice::<Value>(&fs::read(&evidence_path)?)?
    } else {
      json!({ (COLD_READ_PAGE_PATH_FIELD): cold.page_path, "page_sha256": null })
    };
    evidence["error"] = json!(error);
    fsutil::atomic_write_text_renamed(
      &evidence_path,
      &text_repr::json_dumps(&evidence, &text_repr::DEFAULT_JSON),
    )?;
    Ok(())
  }

  /// The report body for one settled cold read: the page and its sha256, every failed attempt in run order, then the
  /// answer or the all-failed trailer (`_cold_read_report`). The sha256 is the settling run's, read at its launch.
  pub(super) fn cold_read_report(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    outcome: ColdReadOutcome<'_>,
  ) -> anyhow::Result<String> {
    let cold = cold_spec(meta, &run.id)?;
    let session_id = meta.id.as_str();
    let store = &self.features.store;
    let mut attempts = Vec::new();
    let mut page_sha256 = None;
    for record in store.list_run_records_sync(session_id)? {
      if record.kind != RunKind::Work {
        continue;
      }
      let evidence_path = store.run_dir(session_id, &record.id).join(cold_read::EVIDENCE_FILENAME);
      if !evidence_path.is_file() {
        continue;
      }
      let evidence = serde_json::from_slice::<Value>(&fs::read(&evidence_path)?)?;
      if record.id == run.id {
        page_sha256 = evidence["page_sha256"].as_str().map(str::to_string);
      }
      if let (Some(error), Some(backend)) = (evidence["error"].as_str(), record.backend.as_deref())
      {
        attempts.push((backend.to_string(), error.to_string()));
      }
    }
    let page_sha256 = match page_sha256 {
      Some(digest) => digest,
      // The settling run never read the page: its launch failed on the read, so the page is stated as it stands now.
      None => cold_read::page_sha256(&fs::read(&cold.page_path)?),
    };
    Ok(cold_read::format_report(&cold.page_path, &page_sha256, &attempts, outcome))
  }

  /// The work run's next review. `retry_of` names the empty review whose one retry this is
  /// (`after_empty_review`); the other callers start the first review or the retry of a failed
  /// review.
  pub(crate) async fn maybe_spawn_review(
    &self,
    session_id: &str,
    work_run: &RunRecord,
    retry_of: Option<&RunRecord>,
  ) -> anyhow::Result<ReviewSpawnOutcome> {
    let store = &self.features.store;
    let _run_lists = store.hold_session_run_lists(session_id);
    // Warm the incremental fact folds and the run listing outside the lock; the in-lock reads fold
    // only what landed since and answer the listing from the hold.
    let _ = store.run_facts(session_id);
    let _ = store.task_state(session_id);
    let _ = store.list_run_records_sync(session_id);
    // The eligibility checks run without the lock first, so an ineligible call skips the slow
    // reviewer selection. The same checks repeat inside the lock before the attempt registers.
    let (work_run, runs, existing) = match self.review_spawn_gate(session_id, work_run, retry_of)? {
      ReviewGate::Done(outcome) => return Ok(outcome),
      ReviewGate::Spawn { work_run, runs, existing } => (work_run, runs, existing),
    };
    let prepared =
      match self.prepare_review_attempt(session_id, &work_run, &runs, &existing, None).await? {
        PreparedReview::Ready(prepared) => prepared,
        PreparedReview::NoReviewer(reason) => {
          return Ok(ReviewSpawnOutcome::NoReviewer(reason));
        }
      };
    let guard = store.control_lock_with_facts(&[session_id]).await?;
    let (work_run, existing) = match self.review_spawn_gate(session_id, &work_run, retry_of)? {
      ReviewGate::Done(outcome) => {
        guard.release().await?;
        return Ok(outcome);
      }
      ReviewGate::Spawn { work_run, runs: _, existing } => (work_run, existing),
    };
    let run_id =
      self.launch_review_attempt(guard, session_id, &work_run, &existing, None, prepared).await?;
    Ok(ReviewSpawnOutcome::Pending(run_id))
  }

  /// The eligibility checks of `maybe_spawn_review`, on whatever lock state the caller holds: the task
  /// is open, the work run ended in Success, and no review of it already covers a new attempt. The slow
  /// reviewer selection runs only after this passes.
  fn review_spawn_gate(
    &self,
    session_id: &str,
    work_run: &RunRecord,
    retry_of: Option<&RunRecord>,
  ) -> anyhow::Result<ReviewGate> {
    let store = &self.features.store;
    if store.task_state(session_id)? != "open" {
      return Ok(ReviewGate::Done(ReviewSpawnOutcome::NotEligible));
    }
    let run_facts = store.run_facts(session_id)?;
    if run_facts.terminal_outcome(&work_run.id)? != Some(RunOutcomeKind::Success) {
      return Ok(ReviewGate::Done(ReviewSpawnOutcome::NotEligible));
    }
    let mut work_run = work_run.clone();
    if let Some(fresh) = store.read_run_sync(session_id, &work_run.id)? {
      work_run = fresh;
    }
    let runs = store.list_run_records_sync(session_id)?;
    let existing = reviews_of(&runs, &work_run);
    if let Some(blocker) = covering_review(&run_facts, &existing, retry_of)? {
      return Ok(ReviewGate::Done(ReviewSpawnOutcome::Pending(blocker.id)));
    }
    Ok(ReviewGate::Spawn { work_run: Box::new(work_run), runs, existing })
  }

  /// Reports a review blocked to its parent: the head states the work's landing, and the body
  /// quotes the review's verdict. Then the work's worktree is removed when the work is delivered
  /// (`cleanup_worktree_if_delivered`).
  pub(super) async fn report_blocked_review(
    &self,
    session_id: &str,
    run: &RunRecord,
    work_run: &RunRecord,
    head: &str,
    verdict: &str,
  ) -> anyhow::Result<()> {
    self
      .report_failure_to_parent_with_decider(
        session_id,
        work_run,
        "blocked",
        Some(&format!("{head}\n\nReview verdict:\n{verdict}")),
        Some(run),
      )
      .await?;
    self.cleanup_worktree_if_delivered(session_id, work_run).await
  }

  #[allow(clippy::too_many_arguments)]
  pub(crate) async fn after_review_run(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    durable_outcome: &str,
    quota_failure: Option<QuotaFailure>,
    failover_left: Vec<String>,
    replaying: bool,
    source: EndSource,
  ) -> anyhow::Result<()> {
    let session_id = meta.id.as_str();
    let work_run = self
      .features
      .store
      .read_run_sync(session_id, run.review_of_run_id.as_deref().unwrap_or_default())?
      .ok_or_else(|| anyhow!("review run {} names no recorded work Run", run.id))?;
    // The startup replay skips the same superseded reviews, and also a failed review that a later review outlives or
    // whose own failure the parent already holds (`replayed_failure_superseded`, `run_reported_in_store`). A live end
    // applies only the shared rule, so a failed review's live end reports at its own end.
    let runs = self.features.store.list_run_records_sync(session_id)?;
    let node_facts = self.features.store.node_facts(session_id)?;
    let task_facts = node_facts.task()?;
    if review_superseded(run, &runs, |id| task_facts.terminal_run_outcome(id))? {
      tracing::debug!(
        target: "charliebot_tasks",
        session_id,
        run_id = %run.id,
        work_run = %work_run.id,
        "review_followup_superseded"
      );
      return Ok(());
    }
    // A moved head's review that ended without a verdict is started once more before its failure is reported.
    if matches!(
      RunOutcomeKind::parse(durable_outcome),
      Some(RunOutcomeKind::Failed | RunOutcomeKind::Interrupted)
    ) {
      let session_dir = self.features.store.session_dir(session_id);
      // A trigger continuation inherits the earlier review start, so it cannot attribute a change to this attempt.
      if run.input_event_ids.is_empty()
        && self.features.store.task_state(session_id)? == "open"
        && self.completion.pause_delivery(session_id, &run.id)?.is_none()
        && record_head_left_by_review(&work_run, run, &session_dir).await?
        && self.spawn_moved_head_review(session_id, &work_run, run, source).await?
      {
        return Ok(());
      }
      if self.retry_moved_head_review(session_id, &work_run, run).await? {
        return Ok(());
      }
    }
    if durable_outcome == RunOutcomeKind::Failed.as_str() {
      match self.maybe_spawn_review(session_id, &work_run, None).await? {
        ReviewSpawnOutcome::NoReviewer(reason) => {
          self
            .report_failure_to_parent_with_decider(
              session_id,
              &work_run,
              "blocked",
              Some(&format!(
                "review of work run {} failed and no reviewer backend is selectable; {reason}",
                work_run.id
              )),
              Some(run),
            )
            .await?;
        }
        ReviewSpawnOutcome::Pending(retried_id) => {
          let events = self.features.store.load_all_facts(session_id)?;
          if run_records::terminal_outcome(&events, &retried_id)? == Some(RunOutcomeKind::Success) {
            // A replay finds the failed run's retry already finished: the retry carries the outcome, so the
            // failure is stale and no report goes to the parent.
            if replaying {
              return Ok(());
            }
            let mut summary = None;
            if let Some(failure) = quota_failure.as_ref() {
              match self
                .fail_over_quota(
                  meta,
                  run,
                  failure,
                  HandoffSource::WorkerRun { run },
                  failover_left,
                )
                .await?
              {
                Failover::Moved => return Ok(()),
                Failover::Exhausted(message) => summary = Some(message),
                Failover::NoMember => {
                  summary = Some(self.single_model_failure_summary(meta, run).await?)
                }
              }
            }
            self
              .report_failure_to_parent(session_id, run, durable_outcome, summary.as_deref())
              .await?;
          }
        }
        ReviewSpawnOutcome::NotEligible => {}
      }
      return Ok(());
    }
    if durable_outcome == RunOutcomeKind::Interrupted.as_str() {
      self.report_failure_to_parent(session_id, run, durable_outcome, None).await?;
      return Ok(());
    }
    if durable_outcome != RunOutcomeKind::Success.as_str() {
      return Ok(());
    }
    let task_state = self.features.store.task_state(session_id)?;
    if task_state != "open" {
      tracing::debug!(
        target: "charliebot_tasks",
        session_id,
        run_id = %run.id,
        work_run = %work_run.id,
        task_state,
        "review_followup_skipped_closed_task"
      );
      self.cleanup_worktree_if_delivered(session_id, &work_run).await?;
      return Ok(());
    }
    // A review of a task without a repository has no landing to decide with: its declared stop refuses the work. The
    // report goes out whatever the task waits for, as a work run's does.
    if review_verdict::has_no_repository(&work_run) {
      let run_dir = self.features.store.run_dir(session_id, &run.id);
      if let Some(verdict) = crate::worker_blocker::read_report(&run_dir)? {
        let head = format!("review run {} refused work run {}", run.id, work_run.id);
        return self.report_blocked_review(session_id, run, &work_run, &head, &verdict).await;
      }
    }
    let completion = Arc::clone(&self.completion);
    if completion.pause_delivery(session_id, &run.id)?.is_some() {
      return Ok(());
    }
    // A queued review of a moved head can move the head again: that is recorded before its own follow-ups read the head.
    let session_dir = self.features.store.session_dir(session_id);
    if self.review_needed_head_read_by(session_id, run)?.is_some() {
      record_head_left_by_review(&work_run, run, &session_dir).await?;
    }
    // A moved head's review that ended with no verdict and no landing is started once more, as a failed one is.
    if self.retry_unanswered_moved_head_review(session_id, &work_run, run).await? {
      return Ok(());
    }
    // A head that moved to a change this review did not read gets its own review before the work is delivered.
    if self.spawn_moved_head_review(session_id, &work_run, run, source).await? {
      return Ok(());
    }
    let mut result_refs = vec![run_ref(&work_run.id)];
    if let Some(spec_hash) = &work_run.task_spec_hash {
      result_refs.push(format!("{SPEC_REF_PREFIX}{spec_hash}"));
    }
    result_refs.push(review_ref(&run.id));
    let evidence = if work_run.repo_path.as_deref().is_some_and(|repo_path| !repo_path.is_empty()) {
      let branch_only = crate::delivery_mode::of_task(meta.task.as_ref()) == Delivery::Branch;
      let WorkLanding { delivered, on_main, reason } = if branch_only {
        let (landing, reason) =
          crate::branch_delivery::approved_branch(&work_run, &session_dir).await?;
        WorkLanding { delivered: landing, on_main: None, reason }
      } else {
        // Before readiness, and while the boot pass's launches run, the landing read waits: its GitHub verdict can take
        // minutes, and the launches dispatch queued inputs behind it.
        if crate::deferred_landing::defer_until_ready(self, session_id, run) {
          return Ok(());
        }
        let config = self.features.config.get()?;
        let session_cgroup = SessionCgroupConfig::from_config(&config);
        crate::work_landing::landing_for_work(&work_run, &session_dir, &session_cgroup).await?
      };
      // This read can register the task's re-read trigger; its wake starts the run that reads the landing again.
      if delivered.is_none() && completion.pause_delivery(session_id, &run.id)?.is_some() {
        return Ok(());
      }
      let Some((branch, commit, repo_path)) = delivered else {
        // A review that moved the branch and called no landing leaves a head that no review read.
        if on_main.is_none() {
          record_head_left_by_review(&work_run, run, &session_dir).await?;
        }
        // The landing read can record a head that moved while it ran: that head's reviews then own the follow-up.
        if self.spawn_moved_head_review(session_id, &work_run, run, source).await? {
          return Ok(());
        }
        // A commit that main holds is a landing: the head names it as landed, and the refusal says why it is not
        // delivered. Only a work that main does not hold is reported as not landed.
        let base = work_run.base_branch.as_deref().unwrap_or("the requested base");
        let head = match on_main {
          Some(landed) => format!(
            "review run {} ended with work run {} landed on {base} at {}, and it is not delivered: {reason}",
            run.id,
            work_run.id,
            landed.chars().take(12).collect::<String>()
          ),
          None => format!(
            "review run {} ended without landing work run {} on {base}: {reason}",
            run.id, work_run.id
          ),
        };
        // A review that stopped before its push states its verdict in its closing words; the
        // report quotes them.
        let events_log =
          self.features.store.run_dir(session_id, &run.id).join(run_records::RUN_EVENTS_NAME);
        let Some(verdict) = read_worker_summary_file(&events_log).await? else {
          return self.after_empty_review(session_id, run, &work_run, &head, source).await;
        };
        return self.report_blocked_review(session_id, run, &work_run, &head, &verdict).await;
      };
      let ref_prefix =
        if branch_only { crate::branch_delivery::APPROVED_REF_PREFIX } else { LANDING_REF_PREFIX };
      result_refs.push(format!("{ref_prefix}{branch}@{commit}"));
      // The delivery summary carries the landing record's evidence: the draft PR and the CI page
      // that gated the push, or the no-CI note of a landing the CI gate does not hold.
      let landing_record = crate::land::read_landing_record(&session_dir)?;
      let mut summary = format!(
        "work run {} delivered after review {} landed {} on {branch}",
        work_run.id,
        run.id,
        commit.chars().take(12).collect::<String>()
      );
      if !reason.is_empty() {
        summary.push_str(&format!("; {reason}"));
      }
      if let Some(record) = &landing_record {
        match record.state.as_str() {
          crate::land::STATE_LANDED => {
            if let Some(pr_url) = &record.pr_url {
              result_refs.push(format!("pr:{pr_url}"));
              result_refs.push(format!("ci:{pr_url}/checks"));
            }
          }
          crate::land::STATE_LANDED_NO_CI => {
            summary.push_str(
              " (no CI gate: the base is not the default branch, declares no pull_request workflow, \
               or the head holds no dev/required-checks.txt)",
            );
          }
          _ => {}
        }
      }
      CompletionEvidence {
        summary,
        result_refs,
        run_ids: vec![work_run.id.clone()],
        review_run_ids: vec![run.id.clone()],
        landing: Some(LandingEvidence { branch, commit, repo_path: Some(repo_path) }),
        user_finished: false,
      }
    } else {
      CompletionEvidence {
        summary: format!(
          "work run {} delivered after review {} checked the reported paths against the acceptance tests",
          work_run.id, run.id
        ),
        result_refs,
        run_ids: vec![work_run.id.clone()],
        review_run_ids: vec![run.id.clone()],
        landing: None,
        user_finished: false,
      }
    };
    // The close cites the review that landed the work: it is the newest successful run of the delivery, so its
    // conclusion leads. The reviewed work run stays in the evidence as a delivered run.
    let completion_result = completion
      .evaluate_automatic_completion(session_id, &run.id, None, None, None, Some(&evidence))
      .await;
    let cleanup_result = self.cleanup_worktree_if_delivered(session_id, &work_run).await;
    match completion_result {
      Ok(_) => cleanup_result?,
      Err(StoreError::Conflict(blockers)) => {
        tracing::warn!(
          target: "charliebot_tasks",
          session_id,
          run_id = %run.id,
          blockers = ?blockers,
          "task_delivery_close_blocked"
        );
        cleanup_result?;
      }
      Err(error) => {
        cleanup_result?;
        return Err(error.into());
      }
    }
    Ok(())
  }
}
