//! Quota failover: the quota failure a run records, the retry it registers, and the failover that
//! re-launches the run on the next pool member.

use super::backend_text;
use super::model::*;
use super::quota_fallback::Route;
use super::support::*;
use crate::auto_switch::{self, MemberSwitch};
use crate::completion_evidence::run_ref;
use crate::handoff::HandoffSource;
use crate::later_run::{EndSource, later_run_claims_report_in_store, success_report_held};
use crate::master_run;
use crate::refused_turn;
use crate::report_runs;
use crate::spawner_backends;
use anyhow::anyhow;
use charliebot_agents::model_pool;
use charliebot_agents::quota_ledger::{CooldownReason, switch_cause, switch_recovery_label};
use charliebot_agents::slot_failure;
use charliebot_agents::slot_selector::SelectionContext;
use charliebot_core::config::BackendOption;
use charliebot_core::event_types;
use charliebot_services::hooks::FeatureContext;
use charliebot_services::sequence::QuotaFailure;
use charliebot_store::compact::CompactValue;
use charliebot_store::control_events::{self};
use charliebot_store::metadata::{SessionMetadata, UtcDateTime};
use charliebot_store::run_records::{self, RunKind, RunRecord};
use charliebot_store::{ChatEvent, StoreError};
use serde_json::{Map, Value, json};
use std::sync::Arc;

impl TaskExecutionAdapter {
  /// The quota failure recorded for one run, left recorded for the owner that takes it.
  pub(super) fn quota_failure_of(&self, session_id: &str, run_id: &str) -> Option<QuotaFailure> {
    self
      .quota_failures
      .lock()
      .expect("worker quota failure map is not poisoned")
      .get(&(session_id.to_string(), run_id.to_string()))
      .cloned()
  }

  /// Remove and return the members the failover chain left before one run, empty for a run that began no chain.
  pub(super) fn take_failover_left(&self, session_id: &str, run_id: &str) -> Vec<String> {
    self
      .failover_left
      .lock()
      .expect("failover chain map is not poisoned")
      .remove(&(session_id.to_string(), run_id.to_string()))
      .unwrap_or_default()
  }

  /// Remove and return the quota failure recorded for one run, distinguishing no failure from an unknown reset.
  pub fn take_quota_failure(&self, session_id: &str, run_id: &str) -> Option<QuotaFailure> {
    self
      .quota_failures
      .lock()
      .expect("worker quota failure map is not poisoned")
      .remove(&(session_id.to_string(), run_id.to_string()))
  }

  /// The request id of the retry one run's quota failover registers. The store derives the retry's id from it.
  pub(crate) fn failover_request_id(session_id: &str, run_id: &str) -> String {
    control_events::stable_run_id(session_id, &format!("quota-failover:{run_id}"))
  }

  /// The stored id of the retry one run's quota failover registers. The recovery replay compares it with the retry
  /// records to tell that retry from an operator's.
  pub(crate) fn failover_retry_id(session_id: &str, run_id: &str) -> String {
    control_events::stable_run_id(session_id, &Self::failover_request_id(session_id, run_id))
  }

  /// Continue a failed run on the next member of its pool, as one retry run. A session whose backend is a pool id
  /// switches in that pool; a session bound to one model has no pool here, so the result is `NoMember`. The caller has
  /// already recorded a member that records out. `left` are the members the failover chain left before this run; this
  /// run's member joins them.
  pub(super) async fn fail_over_quota(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    failure: &QuotaFailure,
    source: HandoffSource<'_>,
    mut left: Vec<String>,
  ) -> anyhow::Result<Failover> {
    let cfg = self.features.config.get()?;
    let backend = run
      .backend
      .as_deref()
      .filter(|backend| !backend.is_empty())
      .ok_or_else(|| anyhow!("run {} records no backend; refusing to substitute one", run.id))?;
    // The member the failed run ran on, which is the member to leave, not a pool id the run record may name.
    let from = spawner_backends::failed_run_backend_id(&cfg, &self.pool, meta, run, backend)?;
    let from = from.as_str();
    let pool_id =
      spawner_backends::failover_pool_id(&cfg, meta, run.kind == RunKind::Review, from)?;
    let Some(pool_id) = pool_id else { return Ok(Failover::NoMember) };
    left.push(from.to_string());
    let switch = auto_switch::switch_member(
      &self.features,
      &self.pool,
      &pool_id,
      meta,
      source,
      from,
      failure,
      &left,
    )
    .await?;
    let member = match switch {
      MemberSwitch::Moved { member } => member,
      MemberSwitch::Exhausted(message) => return Ok(Failover::Exhausted(message)),
    };
    let retry = crate::task_sessions::create_retry(
      &self.features.store,
      &cfg,
      &meta.id,
      &Self::failover_request_id(&meta.id, &run.id),
      &run.id,
      Some(&member),
      Some(run.input_event_ids.clone()),
    )
    .await?;
    self
      .failover_left
      .lock()
      .expect("failover chain map is not poisoned")
      .insert((meta.id.clone(), retry.id.clone()), left);
    tracing::warn!(
      target: "charliebot_tasks",
      session_id = %meta.id,
      run_id = %run.id,
      retry_run_id = %retry.id,
      from_backend = from,
      to_backend = %member,
      pool = %pool_id,
      "worker_quota_failover"
    );
    self.launch(&meta.id, &retry.id)?;
    Ok(Failover::Moved)
  }

  pub(crate) async fn report_failure_to_parent(
    &self,
    session_id: &str,
    run: &RunRecord,
    outcome: &str,
    summary: Option<&str>,
  ) -> anyhow::Result<()> {
    self.report_failure_to_parent_with_decider(session_id, run, outcome, summary, None).await
  }

  /// Report the blocker a worker run declared, and return true when the blocker owns the run's end. A recovered end
  /// keeps the blocker unsent while a later run of its task claims the task's next report
  /// (`later_run_claims_report_in_store`): that run's own end reports.
  pub(crate) async fn report_declared_blocker_to_parent(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    source: EndSource,
  ) -> anyhow::Result<bool> {
    let run_dir = self.features.store.run_dir(&meta.id, &run.id);
    let Some(summary) = crate::worker_blocker::read_report(&run_dir)? else { return Ok(false) };
    if source == EndSource::Recovered
      && later_run_claims_report_in_store(&self.features.store, meta, run)?
    {
      return Ok(true);
    }
    self.report_failure_to_parent(&meta.id, run, "blocked", Some(&summary)).await?;
    Ok(true)
  }

  /// Report that the review of a successful work run found no reviewer backend. A recovered end keeps the report unsent
  /// only while a later run of its task is queued or live (`success_report_held`).
  pub(crate) async fn report_no_reviewer_to_parent(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    reason: &str,
    source: EndSource,
  ) -> anyhow::Result<()> {
    if success_report_held(&self.features.store, &meta.id, run, source).await? {
      return Ok(());
    }
    let summary =
      format!("review of work run {} found no available reviewer backend; {reason}", run.id);
    self.report_failure_to_parent(&meta.id, run, "blocked", Some(&summary)).await
  }

  pub(super) async fn report_failure_to_parent_with_decider(
    &self,
    session_id: &str,
    run: &RunRecord,
    outcome: &str,
    summary: Option<&str>,
    deciding_run: Option<&RunRecord>,
  ) -> anyhow::Result<()> {
    let result_refs = [run_ref(&run.id)];
    self
      .report_failure_to_parent_with_refs_and_decider(
        session_id,
        run,
        outcome,
        summary,
        deciding_run,
        &result_refs,
      )
      .await
  }

  /// Reports `run`'s failure to its parent with `result_refs` as the report's refs, which name `run` first. Then the
  /// worker is archived if `deciding_run` (`run` when `None`) is its last ended run and no work remains.
  pub(super) async fn report_failure_to_parent_with_refs_and_decider(
    &self,
    session_id: &str,
    run: &RunRecord,
    outcome: &str,
    summary: Option<&str>,
    deciding_run: Option<&RunRecord>,
    result_refs: &[String],
  ) -> anyhow::Result<()> {
    let Some(meta) = self.features.store.load_meta(session_id).await? else { return Ok(()) };
    let Some(parent_id) = meta.task_parent_id.as_deref() else { return Ok(()) };
    // A closed worker owes no failure report, and the source lookup below reads its whole chat log. The check under
    // the control lock repeats this test, so ending here changes no delivery.
    if self.features.store.task_state(session_id)? != "open" {
      return Ok(());
    }
    let source = self.features.store.load_all_facts(session_id)?.into_iter().rev().find(|event| {
      event.get("type").and_then(CompactValue::as_str) == Some(event_types::RUN_FINISHED)
        && event.get(event_types::RUN_ID).and_then(CompactValue::as_str) == Some(run.id.as_str())
    });
    let Some(source) = source else { return Ok(()) };
    let summary = match summary {
      Some(summary) => summary.to_string(),
      None => self.worker_failure_summary(session_id, run).await?,
    };
    let summary = report_runs::with_run_notes(
      &self.features.store,
      session_id,
      &summary,
      result_refs,
      deciding_run,
    )
    .await;
    let parent_epoch = self.features.store.prime_aggregator(parent_id).await?;
    let (report, report_created) = {
      let guard = self.features.store.control_lock().await;
      if self.features.store.task_state(session_id)? != "open" {
        guard.release().await?;
        return Ok(());
      }
      let out = self
        .dispatch
        .deliver_child_report_locked(
          &guard,
          session_id,
          source,
          outcome,
          &summary,
          Some(result_refs),
          Some(parent_id),
        )
        .await?;
      guard.release().await?;
      out
    };
    if report_created {
      self.features.store.announce_appended_event(parent_id, &report, parent_epoch).await?;
      if self.features.store.task_state(parent_id)? != "open" {
        tracing::info!(
          target: "charliebot_tasks",
          parent = parent_id,
          child = session_id,
          report = ?report.get("id"),
          "child_report_into_archived_parent_kept_as_history"
        );
      } else {
        self.dispatch.wake_parent_or_retry(parent_id, &report, "worker_failure_report").await;
      }
    }
    let archive_run = deciding_run.unwrap_or(run);
    let completion = Arc::clone(&self.completion);
    completion.archive_unsuccessful_worker(session_id, &archive_run.id, outcome).await?;
    Ok(())
  }

  /// The failure summary of a run whose backend is one model: that model's exhausted line with its recovery time, a blank
  /// line, then the run's own error text.
  pub(super) async fn single_model_failure_summary(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
  ) -> anyhow::Result<String> {
    let backend = run
      .backend
      .as_deref()
      .filter(|backend| !backend.is_empty())
      .ok_or_else(|| anyhow!("run {} records no backend; refusing to substitute one", run.id))?;
    let cfg = self.features.config.get()?;
    let selector = self.pool.selector(&cfg);
    let exhausted =
      selector.exhausted_message(backend, &SelectionContext::new(UtcDateTime::now()))?;
    let own = self.worker_failure_summary(&meta.id, run).await?;
    Ok(format!("{exhausted}\n\n{own}"))
  }

  pub(super) async fn worker_failure_summary(
    &self,
    session_id: &str,
    run: &RunRecord,
  ) -> anyhow::Result<String> {
    // The error that ended the run states the failure. The run's last output can be the report that the error refused.
    if let Some(error) = run.error.as_deref().filter(|error| !error.is_empty()) {
      return Ok(error.to_string());
    }
    let events_path =
      self.features.store.run_dir(session_id, &run.id).join(run_records::RUN_EVENTS_NAME);
    if events_path.is_file() {
      if let Some(summary) = read_worker_summary_file(&events_path).await? {
        return Ok(summary);
      }
      if let Some(error) = read_worker_error_file(&events_path).await? {
        return Ok(error);
      }
    }
    Ok(format!("run {} failed without a reportable output", run.id))
  }

  /// Run a manager turn's inputs again when the turn ended on a member failure.
  ///
  /// Every such end records its failed slot. A pool-id session first takes the one member-switch path
  /// (`auto_switch::switch_member`), and the retry run on the next member reuses the failed turn's input. When the
  /// session's backend has no member left, the inputs run on the default manager pool, or wait for the earliest
  /// recovery (`quota_fallback`). Two ends run nothing again: one that leaves the failed backend selectable, and a
  /// policy refusal after which every backend has refused these inputs. Such an end posts the error, tells the parent
  /// of a launched run (`refused_turn`), and reports the turn's scheduled-trigger inputs to their owner
  /// (`report_lost_trigger`).
  pub(super) async fn auto_quota_failover(
    &self,
    meta: &SessionMetadata,
    run_id: &str,
    extras: &Map<String, Value>,
  ) -> anyhow::Result<()> {
    let Some(failure) = auto_quota_failure(extras) else { return Ok(()) };
    let run = self.features.store.read_run_sync(&meta.id, run_id)?.ok_or_else(|| {
      StoreError::not_found(run_records::run_not_found_in_task_text(run_id, &meta.id))
    })?;
    if let (Some(backend), Some(reason)) =
      (run.backend.as_deref().filter(|backend| !backend.is_empty()), failure.reason.as_deref())
    {
      let cfg = self.features.config.get()?;
      let pool = Arc::clone(&self.pool);
      let selector = pool.selector(&cfg);
      let failed = spawner_backends::failed_run_backend_id(&cfg, &pool, meta, &run, backend)?;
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
    let cfg = self.features.config.get()?;
    let own = model_pool::session_backend_id_or_default(&cfg, meta)?;
    // A pool session first moves to the next member of its own pool; a turn already on the default pool does not.
    let on_own_pool = cfg.backends.pool(&own).is_some()
      && run.backend.as_deref().is_none_or(|backend| backend_text::is_own(&cfg, &own, backend));
    let refused = self.policy_refused_backends(&meta.id, run_id)?;
    if on_own_pool {
      // A member that refused these inputs stays left, also after its cooldown.
      let left = refused.clone();
      match self
        .fail_over_quota(meta, &run, &failure, HandoffSource::ManagerRun { run: &run }, left)
        .await?
      {
        Failover::Moved | Failover::NoMember => return Ok(()),
        Failover::Exhausted(_) => {}
      }
    }
    if self.continue_elsewhere(meta, &run, &refused).await? {
      return Ok(());
    }
    // Nothing runs these inputs again: post the error that the turn held back, and tell the parent.
    self
      .features
      .store
      .persist_and_broadcast(
        &meta.id,
        json!({
          "type": event_types::ASSISTANT_ERROR,
          "content": failure.message.clone(),
          event_types::QUOTA_EXHAUSTED:
            failure.reason.as_deref() == Some(event_types::QUOTA_REASON_QUOTA_ERROR),
        }),
      )
      .await?;
    refused_turn::notify_launched_member_failure(
      &self.features,
      &self.dispatch,
      &meta.id,
      run_id,
      &failure.message,
    )
    .await?;
    self.report_lost_trigger(&meta.id, run_id, &failure.message).await
  }

  /// Run the inputs of a manager run that ended on a member failure again: on the default pool or the recovered own
  /// backend now, or as a queued retry that waits. Returns false when the own backend that failed stays selectable, and
  /// when every backend has refused the inputs on policy (`refused`).
  async fn continue_elsewhere(
    &self,
    meta: &SessionMetadata,
    run: &RunRecord,
    refused: &[String],
  ) -> anyhow::Result<bool> {
    let cfg = self.features.config.get()?;
    if self.every_backend_refused(&cfg, meta, refused).await? {
      return Ok(false);
    }
    let route = self.manager_route(&cfg, meta, run.backend.as_deref(), refused).await?;
    let own = model_pool::session_backend_id_or_default(&cfg, meta)?;
    let failed_on_own =
      run.backend.as_deref().is_none_or(|backend| backend_text::is_own(&cfg, &own, backend));
    let backend = match &route {
      Route::Own(None) if failed_on_own => return Ok(false),
      Route::Own(None) => {
        Some(spawner_backends::resolve_session_default_backend_model(&cfg, meta)?.0)
      }
      Route::Own(Some(own)) if run.backend.as_ref() == Some(&own.member) => return Ok(false),
      Route::Own(Some(own)) => Some(own.member.clone()),
      Route::Fallback(fallback) => Some(fallback.member.clone()),
      Route::Wait(_) => None,
    };
    let retry = crate::task_sessions::create_retry(
      &self.features.store,
      &cfg,
      &meta.id,
      &Self::failover_request_id(&meta.id, &run.id),
      &run.id,
      backend.as_deref(),
      Some(run.input_event_ids.clone()),
    )
    .await?;
    match route {
      Route::Wait(wait) => self.begin_wait(&meta.id, &wait).await?,
      Route::Fallback(fallback) => {
        self.announce_fallback(meta, &retry.id, &fallback).await?;
        self.launch(&meta.id, &retry.id)?;
      }
      Route::Own(_) => self.launch(&meta.id, &retry.id)?,
    }
    Ok(true)
  }
}

/// Whether the run's process executes beyond this host: its task names an `improve_host`, and the improve launcher
/// carries the process to that host. This host prepares no worktree for such a run, and its brief names none.
pub(super) fn backend_runs_beyond_this_host(meta: &SessionMetadata) -> bool {
  meta.improve_host().is_some()
}

/// The member failure an Auto session's manager turn ended on, read from the finish extras. The recorder writes the
/// availability reason the shared classification chose, beside the message it classified.
pub(super) fn auto_quota_failure(extras: &Map<String, Value>) -> Option<QuotaFailure> {
  let message = extras.get(master_run::FINISH_ERROR_MESSAGE).and_then(Value::as_str)?.to_string();
  let reason = extras.get(master_run::FINISH_FAILURE_REASON).and_then(Value::as_str)?.to_string();
  let resets_at = extras
    .get(master_run::FINISH_QUOTA_RESETS_AT)
    .and_then(Value::as_str)
    .and_then(|text| UtcDateTime::parse(text).ok());
  let account_label = extras
    .get(master_run::FINISH_FAILURE_ACCOUNT_LABEL)
    .and_then(Value::as_str)
    .map(str::to_string);
  Some(QuotaFailure { resets_at, message, reason: Some(reason), account_label })
}

/// The failed run an Auto switch retry continues, with the reason its fresh conversation starts, when this run is a
/// retry the Auto set's quota failover registered.
pub(super) fn auto_switch_source(
  features: &FeatureContext,
  meta: &SessionMetadata,
  run: &RunRecord,
  option: &BackendOption,
) -> anyhow::Result<Option<(RunRecord, String)>> {
  if features.config.get()?.backends.pool(&meta.backend).is_none() {
    return Ok(None);
  }
  let Some(previous_id) = run.retry_of_run_id.as_deref() else { return Ok(None) };
  let Some(previous) = features.store.read_run_sync(&meta.id, previous_id)? else {
    return Ok(None);
  };
  let from = previous.backend.clone().unwrap_or_default();
  if from == option.id || from.is_empty() {
    return Ok(None);
  }
  let is_switch = |event: &ChatEvent| {
    event
      .get(event_types::QUOTA_FAILOVER_REASON)
      .and_then(CompactValue::as_str)
      .is_some_and(|reason| CooldownReason::from_event_reason(reason).is_some())
      && event.get("from").and_then(CompactValue::as_str) == Some(from.as_str())
      && event.get("to").and_then(CompactValue::as_str) == Some(option.id.as_str())
  };
  // The switch that registered this retry is recent, so the read starts at the log's end and stops at it.
  let (events, _) = features.store.live_events_from_end_sync(
    &meta.id,
    &[event_types::QUOTA_FAILOVER],
    is_switch,
  )?;
  let Some(switch) = events.first().filter(|event| is_switch(event)) else {
    return Ok(None);
  };
  let reason = switch
    .get(event_types::QUOTA_FAILOVER_REASON)
    .and_then(CompactValue::as_str)
    .unwrap_or_default();
  let recovers_at = switch
    .get(event_types::QUOTA_FAILOVER_RECOVERS_AT)
    .and_then(CompactValue::as_str)
    .unwrap_or_default();
  Ok(Some((
    previous,
    format!(
      "pool '{}' switched from {from} to {}: {}, {} {recovers_at}",
      meta.backend,
      option.id,
      switch_cause(reason),
      switch_recovery_label(reason)
    ),
  )))
}
