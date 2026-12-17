//! The review that a moved head queues. A repo review's landing records `review-needed` when the head holds a change that
//! the review did not read (`land/review_rebase.rs`). The server then queues a new independent review of that head: it
//! records the head as its review start, so the landing accepts the head once that review is clean. That review starts
//! fresh: it carries no earlier review's conversation, and its prompt names the head (`queued_moved_head`). The landing's
//! fix-round limit bounds the chain of such reviews, so this module keeps no count of its own.

use super::model::*;
use super::support::*;
use crate::land::{LandingRecord, is_moved_head_state, read_landing_record};
use crate::review::{self, ReviewScope, ReviewerBackendDecision};
use charliebot_agents::backend_pool::BackendRoute;
use charliebot_store::ControlGuard;
use charliebot_store::control_events;
use charliebot_store::run_records::{RunKind, RunRecord};
use std::collections::HashSet;

impl TaskExecutionAdapter {
  /// Queues the review of the head that a finished review's landing recorded as `review-needed`, when no review of
  /// `work_run` reads that head yet. Returns whether the run's follow-up ends here: `false` lets the caller go on with
  /// the landing of the work.
  pub(super) async fn spawn_moved_head_review(
    &self,
    session_id: &str,
    work_run: &RunRecord,
    run: &RunRecord,
  ) -> anyhow::Result<bool> {
    let store = &self.features.store;
    let Some(record) = read_landing_record(&store.session_dir(session_id))? else {
      return Ok(false);
    };
    if !is_moved_head_state(&record.state) || run.review_start_sha.as_deref() == Some(record.sha.as_str()) {
      return Ok(false);
    }
    let guard = store.control_lock().await;
    let runs = store.list_run_records_sync(session_id)?;
    let existing = reviews_of(&runs, work_run);
    // A replayed follow-up finds the review that an earlier call queued for this head.
    if existing.iter().any(|review_run| review_run.review_start_sha.as_deref() == Some(record.sha.as_str())) {
      return Ok(true);
    }
    match self.spawn_review_attempt(session_id, guard, work_run, &runs, &existing, Some(&record.sha)).await? {
      ReviewSpawnOutcome::Pending(_) => Ok(true),
      ReviewSpawnOutcome::NoReviewer(reason) => {
        let summary = format!(
          "the head {} moved to a change that its review did not read, and no reviewer backend is selectable; {reason}",
          record.sha
        );
        self.report_failure_to_parent_with_decider(session_id, work_run, "blocked", Some(&summary), Some(run)).await?;
        Ok(true)
      }
      ReviewSpawnOutcome::NotEligible => {
        anyhow::bail!(
          "the review attempt for moved head {} reported NotEligible, which a moved head's attempt never does",
          record.sha
        )
      }
    }
  }

  /// Starts the one retry of a moved-head review that ended without a verdict: `run` failed or was interrupted while it
  /// read the head that the landing records as `review-needed`, and no other review of `work_run` reads that head yet.
  /// Returns whether the run's follow-up ends here. `false` leaves the failure to the caller, which reports it to the
  /// parent as it does for every review: the retry has already run, the task is closed, or no reviewer is selectable.
  pub(super) async fn retry_moved_head_review(
    &self,
    session_id: &str,
    work_run: &RunRecord,
    run: &RunRecord,
  ) -> anyhow::Result<bool> {
    let store = &self.features.store;
    let Some(record) = read_landing_record(&store.session_dir(session_id))? else {
      return Ok(false);
    };
    if !starts_at_moved_head(&record, run) {
      return Ok(false);
    }
    let guard = store.control_lock().await;
    if store.task_state(session_id)? != "open" {
      return Ok(false);
    }
    let runs = store.list_run_records_sync(session_id)?;
    let existing = reviews_of(&runs, work_run);
    // The run itself is the one review that reads the head until its retry registers.
    let reading =
      existing.iter().filter(|review_run| review_run.review_start_sha.as_deref() == Some(record.sha.as_str()));
    if reading.count() > 1 {
      return Ok(false);
    }
    match self.spawn_review_attempt(session_id, guard, work_run, &runs, &existing, Some(&record.sha)).await? {
      ReviewSpawnOutcome::Pending(_) => Ok(true),
      ReviewSpawnOutcome::NoReviewer(_) => Ok(false),
      ReviewSpawnOutcome::NotEligible => {
        anyhow::bail!(
          "the retry of moved head {} reported NotEligible, which a moved head's attempt never does",
          record.sha
        )
      }
    }
  }

  /// The head that `run` is a queued review of: the head that the landing record names as `review-needed`, when `run`
  /// starts at it. `None` for every other run. Such a review's prompt names the head, and it carries no earlier review's
  /// conversation (`run_continuation`).
  pub(super) fn queued_moved_head(&self, session_id: &str, run: &RunRecord) -> anyhow::Result<Option<String>> {
    let Some(record) = read_landing_record(&self.features.store.session_dir(session_id))? else {
      return Ok(None);
    };
    Ok(starts_at_moved_head(&record, run).then_some(record.sha))
  }

  /// Registers and launches the next review attempt of `work_run`. `existing` lists the reviews that the work run already
  /// has. `moved_head` is the head that a review of a moved head records as its start; `None` records the start of the
  /// first review, which every later attempt keeps. The caller holds `guard`, which this call releases once the attempt
  /// is registered.
  pub(super) async fn spawn_review_attempt(
    &self,
    session_id: &str,
    guard: ControlGuard,
    work_run: &RunRecord,
    runs: &[RunRecord],
    existing: &[RunRecord],
    moved_head: Option<&str>,
  ) -> anyhow::Result<ReviewSpawnOutcome> {
    let store = &self.features.store;
    let first_review_id = crate::work_commits::first_review_run_id(session_id, &work_run.id);
    let first_review = existing.iter().find(|review_run| review_run.id == first_review_id);
    anyhow::ensure!(
      existing.is_empty() || first_review.is_some(),
      "review history for work run {} has no first attempt {}",
      work_run.id,
      first_review_id
    );
    let tried_backends = existing.iter().filter_map(|run| run.backend.clone()).collect::<Vec<_>>();
    let used_backends = runs.iter().filter_map(|run| run.backend.clone()).collect::<HashSet<_>>();
    let cfg = self.features.config.get()?;
    let selector = self.pool.selector(&cfg);
    let meta = store.load_meta(session_id).await?;
    let route = meta
      .as_ref()
      .and_then(|meta| meta.extra("route"))
      .filter(|value| !value.is_null())
      .map(|value| serde_json::from_value::<BackendRoute>(value.clone()))
      .transpose()?;
    let (backend, model, _tried) = match review::select_reviewer_backend(
      &cfg,
      &selector,
      ReviewScope {
        route: route.as_ref(),
        worker_backend: work_run.backend.as_deref().unwrap_or_default(),
        worker_model: work_run.model.as_deref(),
        tried_backends: &tried_backends,
        used_backends: &used_backends,
      },
    )? {
      ReviewerBackendDecision::Selected(selection) => selection,
      ReviewerBackendDecision::Unavailable { reason } => {
        tracing::warn!(target: "charliebot_tasks", session_id, work_run = %work_run.id, "reviewer_backends_exhausted");
        return Ok(ReviewSpawnOutcome::NoReviewer(reason));
      }
    };
    let attempt = existing.len() + 1;
    let run_id = control_events::stable_run_id(session_id, &format!("review:{}:{attempt}", work_run.id));
    let review_start_sha = match moved_head {
      Some(head) => Some(head.to_string()),
      None => crate::work_commits::review_start_sha_for_review(work_run, first_review).await?,
    };
    let record = RunRecord {
      kind: RunKind::Review,
      review_of_run_id: Some(work_run.id.clone()),
      backend: Some(backend),
      model,
      repo_path: work_run.repo_path.clone(),
      base_branch: work_run.base_branch.clone(),
      branch_name: work_run.branch_name.clone(),
      worktree_path: work_run.worktree_path.clone(),
      work_commits: crate::work_commits::work_commits_for_review(work_run, first_review).await?,
      review_start_sha,
      ..worker_run_record(session_id, &run_id, "", None)
    };
    store.register_run_locked(&guard, session_id, record, Some(&format!("review of work run {}", work_run.id))).await?;
    drop(guard);
    self.launch(session_id, &run_id)?;
    Ok(ReviewSpawnOutcome::Pending(run_id))
  }
}

/// Whether `run` starts at the head that `record` names as a moved head (`review-needed` or `final-review-needed`): the
/// review that the server queued for it.
fn starts_at_moved_head(record: &LandingRecord, run: &RunRecord) -> bool {
  is_moved_head_state(&record.state) && run.review_start_sha.as_deref() == Some(record.sha.as_str())
}

/// The review runs of `work_run`, in the order the run listing gives them.
fn reviews_of(runs: &[RunRecord], work_run: &RunRecord) -> Vec<RunRecord> {
  runs
    .iter()
    .filter(|candidate| {
      candidate.kind == RunKind::Review && candidate.review_of_run_id.as_deref() == Some(work_run.id.as_str())
    })
    .cloned()
    .collect()
}
