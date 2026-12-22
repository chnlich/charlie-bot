//! The review that a moved head queues. A repo review's landing records `review-needed` when the head holds a change that
//! the review did not read (`land/review_rebase.rs`). The server then queues a new independent review of that head: it
//! records the head as its review start, so the landing accepts the head once that review is clean. That review starts
//! fresh: it carries no earlier review's conversation, and its prompt names the head (`queued_moved_head`). The landing's
//! fix-round limit bounds the chain of such reviews, so this module keeps no count of its own. A review that ends with
//! no verdict and no landing gets one fresh retry (`retry_unanswered_moved_head_review`). When every review of the head
//! has ended without landing, the parent gets one report that carries their verdicts.

use super::model::*;
use super::support::*;
use crate::land::{LandingRecord, STATE_REVIEW_NEEDED, read_landing_record};
use crate::later_run::{EndSource, success_report_held};
use crate::review::{self, ReviewScope, ReviewerBackendDecision};
use charliebot_agents::backend_pool::BackendRoute;
use charliebot_store::ControlGuard;
use charliebot_store::control_events;
use charliebot_store::run_records::{self, RUN_EVENTS_NAME, RunKind, RunRecord};
use std::collections::HashSet;

impl TaskExecutionAdapter {
  /// Queues the review of the head that a finished review's landing recorded as `review-needed`, when no review of
  /// `work_run` reads that head yet. When reviews of that head exist, a live one ends the follow-up here; once they have
  /// all ended, the head's verdicts go to the parent as the report (`report_head_reviews`). `run` is the review that has
  /// just ended and is counted as ended. Returns whether the run's follow-up ends here: `false` lets the caller go on
  /// with the landing of the work.
  pub(super) async fn spawn_moved_head_review(
    &self,
    session_id: &str,
    work_run: &RunRecord,
    run: &RunRecord,
    source: EndSource,
  ) -> anyhow::Result<bool> {
    let store = &self.features.store;
    let Some(record) = read_landing_record(&store.session_dir(session_id))? else {
      return Ok(false);
    };
    if record.state != STATE_REVIEW_NEEDED {
      return Ok(false);
    }
    let guard = store.control_lock().await;
    let runs = store.list_run_records_sync(session_id)?;
    let existing = reviews_of(&runs, work_run);
    let reading = existing
      .iter()
      .filter(|review_run| review_run.review_start_sha.as_deref() == Some(record.sha.as_str()))
      .cloned()
      .collect::<Vec<_>>();
    if !reading.is_empty() {
      let events = store.load_all_facts(session_id)?;
      for review_run in &reading {
        if review_run.id != run.id
          && run_records::terminal_outcome(&events, &review_run.id)?.is_none()
        {
          return Ok(true);
        }
      }
      drop(guard);
      self.report_head_reviews(session_id, work_run, run, &record.sha, &reading).await?;
      return Ok(true);
    }
    match self
      .spawn_review_attempt(session_id, guard, work_run, &runs, &existing, Some(&record.sha))
      .await?
    {
      ReviewSpawnOutcome::Pending(_) => Ok(true),
      ReviewSpawnOutcome::NoReviewer(reason) => {
        if !success_report_held(store, session_id, run, source).await? {
          let summary = format!(
            "the head {} moved to a change that its review did not read, and no reviewer backend is selectable; {reason}",
            record.sha
          );
          self
            .report_failure_to_parent_with_decider(
              session_id,
              work_run,
              "blocked",
              Some(&summary),
              Some(run),
            )
            .await?;
        }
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

  /// Reports to the parent that the reviews of `head` ended without landing `work_run`, with their verdicts. The report
  /// is sent once per work run: its source is the work run's end (`report_failure_to_parent_with_decider`).
  async fn report_head_reviews(
    &self,
    session_id: &str,
    work_run: &RunRecord,
    run: &RunRecord,
    head: &str,
    reading: &[RunRecord],
  ) -> anyhow::Result<()> {
    let verdict = match self.head_verdict(session_id, reading).await? {
      Some(verdict) => verdict,
      None => {
        let ids =
          reading.iter().map(|review_run| review_run.id.as_str()).collect::<Vec<_>>().join(", ");
        format!("no review of this head stated a verdict (reviews: {ids})")
      }
    };
    let base = work_run.base_branch.as_deref().unwrap_or("the requested base");
    let head_line = format!(
      "head {head}: the reviews of this head ended without landing work run {} on {base}",
      work_run.id
    );
    self.report_blocked_review(session_id, run, work_run, &head_line, &verdict).await
  }

  /// The verdict that the reviews of one head state, read from each review's events log. One review's verdict goes as
  /// it stands; several are labelled with their run and joined in the order of `reviews`. `None` when no review states
  /// a verdict.
  async fn head_verdict(
    &self,
    session_id: &str,
    reviews: &[RunRecord],
  ) -> anyhow::Result<Option<String>> {
    let mut verdicts = Vec::new();
    for review_run in reviews {
      let events_log =
        self.features.store.run_dir(session_id, &review_run.id).join(RUN_EVENTS_NAME);
      if let Some(verdict) = read_worker_summary_file(&events_log).await? {
        verdicts.push((review_run.id.as_str(), verdict));
      }
    }
    Ok(match verdicts.as_slice() {
      [] => None,
      [(_, verdict)] => Some(verdict.clone()),
      several => Some(
        several
          .iter()
          .map(|(id, verdict)| format!("Review run {id}:\n{verdict}"))
          .collect::<Vec<_>>()
          .join("\n\n"),
      ),
    })
  }

  /// The reviewer backend that a review of `work_run`, or its conditions check, runs on: a backend other than the work
  /// run's when one is selectable, else the work run's own (`review::select_reviewer_backend`).
  pub(super) async fn select_reviewer(
    &self,
    session_id: &str,
    work_run: &RunRecord,
    tried_backends: &[String],
    used_backends: &HashSet<String>,
  ) -> anyhow::Result<ReviewerBackendDecision> {
    let cfg = self.features.config.get()?;
    let selector = self.pool.selector(&cfg);
    let meta = self.features.store.load_meta(session_id).await?;
    let route = meta
      .as_ref()
      .and_then(|meta| meta.extra("route"))
      .filter(|value| !value.is_null())
      .map(|value| serde_json::from_value::<BackendRoute>(value.clone()))
      .transpose()?;
    review::select_reviewer_backend(
      &cfg,
      &selector,
      ReviewScope {
        route: route.as_ref(),
        worker_backend: work_run.backend.as_deref().unwrap_or_default(),
        worker_model: work_run.model.as_deref(),
        tried_backends,
        used_backends,
      },
    )
  }

  /// Starts the one retry of a moved-head review that `run` ended without a verdict, while it read the head that the
  /// landing records as `review-needed`, and no other review of `work_run` reads that head yet. Returns whether the
  /// run's follow-up ends here. `false` leaves the end to the caller, which reports it to the parent as it does for
  /// every review: the retry has already run, the task is closed, or no reviewer is selectable.
  pub(super) async fn retry_unanswered_moved_head_review(
    &self,
    session_id: &str,
    work_run: &RunRecord,
    run: &RunRecord,
  ) -> anyhow::Result<bool> {
    let events_log = self.features.store.run_dir(session_id, &run.id).join(RUN_EVENTS_NAME);
    if read_worker_summary_file(&events_log).await?.is_some() {
      return Ok(false);
    }
    self.retry_moved_head_review(session_id, work_run, run).await
  }

  /// Starts the one retry of a moved-head review that failed or was interrupted while it read the head that the landing
  /// records as `review-needed`. The caller has checked the run's outcome and verdict.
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
    let reading = existing
      .iter()
      .filter(|review_run| review_run.review_start_sha.as_deref() == Some(record.sha.as_str()));
    if reading.count() > 1 {
      return Ok(false);
    }
    match self
      .spawn_review_attempt(session_id, guard, work_run, &runs, &existing, Some(&record.sha))
      .await?
    {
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

  /// The head that the landing record names as `review-needed`, when `run` starts at it. `None` for every other run.
  pub(super) fn review_needed_head_read_by(
    &self,
    session_id: &str,
    run: &RunRecord,
  ) -> anyhow::Result<Option<String>> {
    let Some(record) = read_landing_record(&self.features.store.session_dir(session_id))? else {
      return Ok(None);
    };
    Ok(starts_at_moved_head(&record, run).then_some(record.sha))
  }

  /// The head that `run` is a queued review of: a review the server spawned (no claimed input) that starts at the
  /// `review-needed` head, its first attempt or a retry. Its prompt names the head, because the landing record there
  /// belongs to the earlier review. A trigger wake that continues such a review has claimed input and is not queued:
  /// it keeps the conversation it follows.
  pub(super) fn queued_moved_head(
    &self,
    session_id: &str,
    run: &RunRecord,
  ) -> anyhow::Result<Option<String>> {
    if !run.input_event_ids.is_empty() {
      return Ok(None);
    }
    self.review_needed_head_read_by(session_id, run)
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
    let (backend, model, _tried) = match self
      .select_reviewer(session_id, work_run, &tried_backends, &used_backends)
      .await?
    {
      ReviewerBackendDecision::Selected(selection) => selection,
      ReviewerBackendDecision::Unavailable { reason } => {
        tracing::warn!(target: "charliebot_tasks", session_id, work_run = %work_run.id, "reviewer_backends_exhausted");
        return Ok(ReviewSpawnOutcome::NoReviewer(reason));
      }
    };
    let attempt = existing.len() + 1;
    let run_id =
      control_events::stable_run_id(session_id, &format!("review:{}:{attempt}", work_run.id));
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
    store
      .register_run_locked(
        &guard,
        session_id,
        record,
        Some(&format!("review of work run {}", work_run.id)),
      )
      .await?;
    drop(guard);
    self.launch(session_id, &run_id)?;
    Ok(ReviewSpawnOutcome::Pending(run_id))
  }
}

/// Whether `run` starts at the head that `record` names as a moved head (`review-needed`): the review that the server
/// queued for it.
fn starts_at_moved_head(record: &LandingRecord, run: &RunRecord) -> bool {
  record.state == STATE_REVIEW_NEEDED
    && run.review_start_sha.as_deref() == Some(record.sha.as_str())
}

/// The review runs of `work_run`, in the order the run listing gives them.
fn reviews_of(runs: &[RunRecord], work_run: &RunRecord) -> Vec<RunRecord> {
  runs
    .iter()
    .filter(|candidate| {
      candidate.kind == RunKind::Review
        && candidate.review_of_run_id.as_deref() == Some(work_run.id.as_str())
    })
    .cloned()
    .collect()
}
