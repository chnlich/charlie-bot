//! The end of a review that left no closing words. The work run's first review starts one
//! retry of the same work run. A retry that also ends with no closing words reports the review
//! blocked, naming both runs.

use super::after_run::follower_of;
use super::model::*;
use charliebot_agents::slot_failure;
use charliebot_core::event_types;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::run_records::{self, RunKind, RunOutcomeKind, RunRecord};

use crate::later_run::{EndSource, success_report_held};
use crate::spawner_backends;

/// The verdict of a review run that left no closing words, which the blocked report quotes.
const NO_CLOSING_WORDS: &str = "The review run left no closing words, so its verdict is unknown.";

impl TaskExecutionAdapter {
  /// The end of a review that left no closing words and no landing. `head` states the run's
  /// landing state. A later review of the work run is this end's retry: it carries the outcome,
  /// so a replay of this end reports nothing.
  pub(super) async fn after_empty_review(
    &self,
    session_id: &str,
    run: &RunRecord,
    work_run: &RunRecord,
    head: &str,
    source: EndSource,
  ) -> anyhow::Result<()> {
    let store = &self.features.store;
    let reviews = store
      .list_run_records_sync(session_id)?
      .into_iter()
      .filter(|record| {
        record.kind == RunKind::Review
          && record.review_of_run_id.as_deref() == Some(work_run.id.as_str())
      })
      .collect::<Vec<_>>();
    if follower_of(run, &reviews).is_some() {
      return Ok(());
    }
    // An empty verdict is a backend fault: the member that produced it records an iteration failure, so a backend
    // that keeps answering with no closing words cools down instead of being picked again.
    self.record_empty_verdict_failure(session_id, run)?;
    let first_id = crate::work_commits::first_review_run_id(session_id, &work_run.id);
    if run.id != first_id {
      // A retry also follows a failed first review: only an empty first review makes both
      // runs empty.
      let events = store.load_all_facts(session_id)?;
      let verdict =
        if run_records::terminal_outcome(&events, &first_id)? == Some(RunOutcomeKind::Success) {
          format!(
            "The review was retried once, and both runs left no closing words: review runs \
           {first_id} and {}, so the verdict is unknown.",
            run.id
          )
        } else {
          NO_CLOSING_WORDS.to_string()
        };
      return self.report_blocked_review(session_id, run, work_run, head, &verdict).await;
    }
    match self.maybe_spawn_review(session_id, work_run, Some(run)).await? {
      // The retry carries the outcome from here. A task that closed meanwhile is owed no retry.
      ReviewSpawnOutcome::Pending(_) | ReviewSpawnOutcome::NotEligible => Ok(()),
      ReviewSpawnOutcome::NoReviewer(reason) => {
        // A drained first review's no-reviewer report waits only for a later run that is queued or live. The worktree
        // cleanup that the blocked report carries still runs.
        if success_report_held(&self.features.store, session_id, run, source).await? {
          return self.cleanup_worktree_if_delivered(session_id, work_run).await;
        }
        let verdict = format!(
          "{NO_CLOSING_WORDS} No reviewer backend is selectable for its one retry: {reason}"
        );
        self.report_blocked_review(session_id, run, work_run, head, &verdict).await
      }
    }
  }

  /// Record the empty verdict of `run` as an iteration failure of the member that produced it. A run with no recorded
  /// backend, or a session that no longer resolves, records nothing.
  fn record_empty_verdict_failure(&self, session_id: &str, run: &RunRecord) -> anyhow::Result<()> {
    let Some(backend) = run.backend.as_deref().filter(|backend| !backend.is_empty()) else {
      return Ok(());
    };
    let Some(meta) = self.features.store.get_session_cached_or_read_sync(session_id)? else {
      return Ok(());
    };
    let cfg = self.features.config.get()?;
    let selector = self.pool.selector(&cfg);
    let failed = spawner_backends::failed_run_backend_id(&cfg, &self.pool, &meta, run, backend)?;
    slot_failure::record_session_failure(
      &selector,
      &meta,
      &failed,
      None,
      event_types::QUOTA_REASON_ITERATION_FAILURE,
      &format!("review run {} left no closing words", run.id),
      None,
      UtcDateTime::now(),
    )?;
    Ok(())
  }
}
