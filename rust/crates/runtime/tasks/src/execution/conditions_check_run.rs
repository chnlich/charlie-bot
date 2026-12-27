//! The conditions check that a finished script-run task's work run starts: a run of the work run's sandbox that
//! compares the spec's listed test conditions with the scripts. Its rules say that it changes no file, commits nothing,
//! reruns no script and starts no other run. In code it has no landing path and no fix round, and its end gives the
//! work run's completion summary (`conditions_check`).

use std::collections::HashSet;

use anyhow::anyhow;
use charliebot_store::StoreError;
use charliebot_store::control_events;
use charliebot_store::metadata::SessionMetadata;
use charliebot_store::run_records::{RUN_EVENTS_NAME, RunKind, RunOutcomeKind, RunRecord};

use super::model::*;
use super::support::*;
use crate::completion_evidence::{review_ref, run_ref};
use crate::conditions_check;
use crate::later_run::{EndSource, later_run_follows_in_store, run_reported_in_store};
use crate::prompts;
use crate::review::{self, ReviewerBackendDecision};
use crate::review_text;

impl TaskExecutionAdapter {
  /// Starts the conditions check of `work_run`, a successful script-run work run. The check runs on a backend other than
  /// the work run's when one is selectable. When no reviewer backend can run it, the work run completes as not checked.
  pub(super) async fn start_conditions_check(
    &self,
    meta: &SessionMetadata,
    work_run: &RunRecord,
    source: EndSource,
  ) -> anyhow::Result<()> {
    let session_id = meta.id.as_str();
    let store = &self.features.store;
    let _run_lists = store.hold_session_run_lists(session_id);
    // Warm the activity memo and the session's run listing outside the lock; the in-lock reads answer
    // from them, and a run-record write drops the kept listing so the in-lock read stays current.
    let _ = store.task_state(session_id);
    let _ = store.list_run_records_sync(session_id);
    let guard = store.control_lock().await;
    if store.task_state(session_id)? != "open" {
      guard.release().await?;
      return Ok(());
    }
    let runs = store.list_run_records_sync(session_id)?;
    if runs.iter().any(|run| is_check_of(run, &work_run.id)) {
      guard.release().await?;
      return Ok(());
    }
    // An earlier check's backend stays open to this one: a second check must not fall back to the work run's backend.
    let used_backends = runs
      .iter()
      .filter(|run| run.kind != RunKind::ConditionsCheck)
      .filter_map(|run| run.backend.clone())
      .collect::<HashSet<_>>();
    guard.release().await?;
    // Reviewer selection probes the backends, which is slow work: it runs outside the lock.
    let (backend, model, _tried) =
      match self.select_reviewer(session_id, work_run, &[], &used_backends, &[]).await? {
        ReviewerBackendDecision::Selected(selection) => selection,
        ReviewerBackendDecision::Unavailable { reason } => {
          let reason = format!("no reviewer backend could run the check: {reason}");
          let summary = conditions_check::delivery(Err(reason), None);
          return self.complete_work(meta, work_run, None, &summary, source).await;
        }
      };
    let run_id =
      control_events::stable_run_id(session_id, &format!("conditions_check:{}", work_run.id));
    let record = RunRecord {
      kind: RunKind::ConditionsCheck,
      review_of_run_id: Some(work_run.id.clone()),
      backend: Some(backend),
      model,
      repo_path: work_run.repo_path.clone(),
      base_branch: work_run.base_branch.clone(),
      branch_name: work_run.branch_name.clone(),
      worktree_path: work_run.worktree_path.clone(),
      ..worker_run_record(session_id, &run_id, "", None)
    };
    // The selection ran outside the lock, so the open-state and no-check-yet checks repeat inside it.
    let guard = store.control_lock().await;
    if store.task_state(session_id)? != "open" {
      guard.release().await?;
      return Ok(());
    }
    if store.list_run_records_sync(session_id)?.iter().any(|run| is_check_of(run, &work_run.id)) {
      guard.release().await?;
      return Ok(());
    }
    store
      .register_run_locked(
        &guard,
        session_id,
        record,
        Some(&format!("conditions check of work run {}", work_run.id)),
      )
      .await?;
    guard.release().await?;
    self.launch(session_id, &run_id)?;
    Ok(())
  }

  /// The context of a conditions check: the spec, the work run's report, and the log pointer.
  pub(super) async fn build_conditions_check_context(
    &self,
    session_id: &str,
    check_run: &RunRecord,
  ) -> anyhow::Result<String> {
    let work_run = self.work_run_of_check(session_id, check_run)?;
    let meta = self.features.store.load_meta(session_id).await?;
    let task = meta.as_ref().and_then(|meta| meta.task.as_ref());
    let spec = review_text::review_spec_text(task.ok_or_else(|| {
      anyhow!("conditions check {} needs its node's task record for the spec", check_run.id)
    })?)?;
    let worker_log_path =
      self.features.store.run_dir(session_id, &work_run.id).join(RUN_EVENTS_NAME);
    let report = review::extract_review_context(session_id, &work_run.id, &worker_log_path).await;
    Ok(prompts::conditions_check_task_context(&worker_log_path, &spec, report.as_deref()))
  }

  /// The end of a conditions check: its conclusion's first line leads the summary the work run completes with,
  /// whatever the verdict — a mismatch completes the task with `CONDITIONS: mismatch` and its table. A check that ends
  /// without a verdict completes the work run as not checked, with the reason in its summary. A check of a work run
  /// that another work run follows decides nothing.
  pub(super) async fn after_conditions_check_run(
    &self,
    meta: &SessionMetadata,
    check_run: &RunRecord,
    durable_outcome: &str,
    source: EndSource,
  ) -> anyhow::Result<()> {
    let session_id = meta.id.as_str();
    // Both automatic completion and unsuccessful-worker archival require an open task.
    // A closed task's pending report is recovered separately from its durable close fact.
    // A restart between the completion and the worktree removal leaves only the removal owed.
    if source == EndSource::Recovered && self.features.store.task_state(session_id)? != "open" {
      let work_run = self.work_run_of_check(session_id, check_run)?;
      return self.cleanup_completed_work(session_id, &work_run).await;
    }
    let work_run = self.work_run_of_check(session_id, check_run)?;
    if later_run_follows_in_store(&self.features.store, session_id, &work_run, &[RunKind::Work])? {
      return Ok(());
    }
    let succeeded = durable_outcome == RunOutcomeKind::Success.as_str();
    let conclusion = if succeeded {
      let events_log = self.features.store.run_dir(session_id, &check_run.id).join(RUN_EVENTS_NAME);
      super::support::read_worker_summary_file(&events_log).await?
    } else {
      None
    };
    let judgment = match (succeeded, conclusion) {
      (true, Some(conclusion)) => match conditions_check::verdict_of(&conclusion) {
        Some(verdict) => Ok((verdict, conclusion)),
        None => Err(
          "the check's conclusion does not begin with one of the three CONDITIONS lines"
            .to_string(),
        ),
      },
      (true, None) => Err("the check run wrote no conclusion".to_string()),
      (false, _) => Err(format!("the check run ended {durable_outcome}")),
    };
    let fallback = (check_run.backend == work_run.backend).then(|| {
      format!(
        "The check ran on the work run's backend {}: no other backend was selectable.",
        check_run.backend.as_deref().unwrap_or_default()
      )
    });
    let judgment =
      judgment.as_ref().map(|(verdict, text)| (*verdict, text.as_str())).map_err(String::clone);
    let summary = conditions_check::delivery(judgment, fallback.as_deref());
    // A `review:` ref names a successful run, so a check that ended any other way is cited as a plain run.
    let check_ref = if succeeded { review_ref(&check_run.id) } else { run_ref(&check_run.id) };
    self.complete_work(meta, &work_run, Some((check_run, check_ref)), &summary, source).await
  }

  /// Delivers the work run's result through the completion path: the check's summary leads the report, and the
  /// completion's own gates still apply — a missing expected output reports the task blocked, and a trigger or an
  /// input that is pending by now pauses the delivery. The delivery names the work run and, when a check ran, the
  /// check run among its result refs: `review:` for a successful check, `run:` otherwise. A recovered end whose work run the parent already heard about sends nothing
  /// more: an older server's blocked report stands, and the task is archived as that report left it.
  async fn complete_work(
    &self,
    meta: &SessionMetadata,
    work_run: &RunRecord,
    check: Option<(&RunRecord, String)>,
    summary: &str,
    source: EndSource,
  ) -> anyhow::Result<()> {
    let session_id = meta.id.as_str();
    if self.completion.pause_delivery(session_id, &work_run.id)?.is_some() {
      return Ok(());
    }
    if source == EndSource::Recovered
      && run_reported_in_store(&self.features.store, meta, work_run)?
    {
      let archive_run = check.as_ref().map_or(work_run, |(run, _)| run);
      self.completion.archive_unsuccessful_worker(session_id, &archive_run.id, "blocked").await?;
      return Ok(());
    }
    let mut refs = vec![run_ref(&work_run.id)];
    refs.extend(check.map(|(_, check_ref)| check_ref));
    match self
      .completion
      .evaluate_automatic_completion(
        session_id,
        &work_run.id,
        Some(summary),
        Some(&refs),
        None,
        None,
      )
      .await
    {
      Ok(_) => self.cleanup_completed_work(session_id, work_run).await,
      Err(StoreError::Conflict(blockers)) => {
        tracing::info!(target: "charliebot_tasks", session_id, run_id = %work_run.id, blockers = ?blockers, "conditions_check_completion_blocked");
        Ok(())
      }
      Err(error) => Err(error.into()),
    }
  }

  /// Removes the worktree of a checked work run whose task is completed (`cleanup_worktree_if_delivered`). A task in
  /// any other state keeps its worktree as it is: that call detaches a kept worktree whatever the task's state.
  async fn cleanup_completed_work(
    &self,
    session_id: &str,
    work_run: &RunRecord,
  ) -> anyhow::Result<()> {
    if self.features.store.task_state(session_id)? != "completed" {
      return Ok(());
    }
    if let Some(path) = work_run.worktree_path.as_deref()
      && self.worktree_has_live_run(session_id, work_run, path)?
    {
      return Ok(());
    }
    self.cleanup_worktree_if_delivered(session_id, work_run).await
  }

  fn work_run_of_check(
    &self,
    session_id: &str,
    check_run: &RunRecord,
  ) -> anyhow::Result<RunRecord> {
    let work_id = check_run.review_of_run_id.as_deref().unwrap_or_default();
    self
      .features
      .store
      .read_run_sync(session_id, work_id)?
      .ok_or_else(|| anyhow!("conditions check {} names no recorded work Run", check_run.id))
  }
}

/// Whether `run` is the conditions check of the work run `work_id`.
fn is_check_of(run: &RunRecord, work_id: &str) -> bool {
  run.kind == RunKind::ConditionsCheck && run.review_of_run_id.as_deref() == Some(work_id)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_check_is_recognized_by_its_kind_and_its_work_run() {
    let check = RunRecord {
      kind: RunKind::ConditionsCheck,
      review_of_run_id: Some("w1".into()),
      ..manager_run_record("s", "c", "", None)
    };
    assert!(is_check_of(&check, "w1"));
    assert!(!is_check_of(&check, "w2"));
    let review =
      RunRecord { kind: RunKind::Review, review_of_run_id: Some("w1".into()), ..check.clone() };
    assert!(!is_check_of(&review, "w1"));
  }
}
