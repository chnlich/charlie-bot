//! The rule for an ended run's failure report that a later run of its task outlives. A later run that is queued or
//! live holds the report: its end owns the task's next report. A later run that ended with a failure or an
//! interruption, or that reported to the parent, supersedes the older failure: its own report stands for the task, so
//! the older one never follows it as a second report. A successful run's no-reviewer report is held only by a later run
//! that is queued or live (`success_report_held`): a later run that already ended does not supersede it, since its
//! failure says nothing about the success's review.

use charliebot_core::event_types;
use charliebot_store::compact::CompactValue;
use charliebot_store::metadata::SessionMetadata;
use charliebot_store::run_records::{RunKind, RunOutcomeKind, RunRecord};
use charliebot_store::{Store, StoreResult};

use crate::completion_evidence::{REVIEW_REF_PREFIX, RUN_REF_PREFIX};
use crate::review_supersession::{replayed_failure_superseded, review_superseded};

/// How a worker run's end was settled. A `Recovered` end is one the server settles without observing the run's process:
/// a drain (a process that ended unseen), a resume the server refuses, or a launch the server refuses, before or after
/// readiness. It sends no report while a later run claims the task's next report. An `Observed` end is the server's own
/// observation of the run's process after its launch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EndSource {
  Observed,
  Recovered,
}

/// Whether a later run of `run`'s task claims the task's next report, so a `Recovered` end of `run` sends no failure
/// report. A later run that is queued or live holds the report. A later run that ended with a failure or an
/// interruption supersedes it, and so does a later run that already reported to the parent: that run's report stands
/// for the task.
pub(crate) fn later_run_claims_report_in_store(
  store: &Store,
  meta: &SessionMetadata,
  run: &RunRecord,
) -> StoreResult<bool> {
  if later_run_pending_in_store(store, meta, run)? {
    return Ok(true);
  }
  let runs = store.list_run_records_sync(&meta.id)?;
  let node = store.node_facts(&meta.id)?;
  let task = node.task()?;
  let later = later_runs(run, &runs, &[RunKind::Work, RunKind::Review]);
  for other in &later {
    let outcome = task.terminal_run_outcome(&other.id)?;
    if matches!(outcome, Some(RunOutcomeKind::Failed | RunOutcomeKind::Interrupted)) {
      return Ok(true);
    }
  }
  if later.is_empty() {
    return Ok(false);
  }
  let later_ids = later.iter().map(|other| other.id.as_str()).collect::<Vec<_>>();
  parent_needs_no_report(store, meta, &later_ids)
}

/// Whether the parent needs no report about `run`: it holds one that names `run` itself, as a failed run's own report
/// does, or the task is not open. A replay of such a failed run owes the parent nothing more.
pub(crate) fn run_reported_in_store(
  store: &Store,
  meta: &SessionMetadata,
  run: &RunRecord,
) -> StoreResult<bool> {
  parent_needs_no_report(store, meta, &[run.id.as_str()])
}

/// Whether the task of `meta` owes its parent no further report: the task is not open, or the parent holds a report of
/// it that names one of `run_ids`. The state is read first, because the parent's history can be large.
fn parent_needs_no_report(
  store: &Store,
  meta: &SessionMetadata,
  run_ids: &[&str],
) -> StoreResult<bool> {
  let Some(parent_id) = meta.task_parent_id.as_deref() else { return Ok(false) };
  if store.task_state(&meta.id)? != "open" {
    return Ok(true);
  }
  let parent_facts = store.load_all_facts_view_sync(parent_id)?;
  Ok(parent_facts.iter().any(|event| child_report_names_run(event, &meta.id, run_ids)))
}

/// Whether a later run of `run`'s task is queued or live, read from the store. A recovered end of a failed or
/// interrupted run waits for it, as the startup replay does: that later run's end owns the task's next step.
pub(crate) fn later_run_pending_in_store(
  store: &Store,
  meta: &SessionMetadata,
  run: &RunRecord,
) -> StoreResult<bool> {
  let runs = store.list_run_records_sync(&meta.id)?;
  let node = store.node_facts(&meta.id)?;
  let task = node.task()?;
  let run_facts = store.run_facts(&meta.id)?;
  later_run_pending(
    run,
    &runs,
    |id| task.terminal_run_outcome(id),
    |id| run_facts.stop_requested(id, None),
  )
}

/// Whether the parent report of a successful run's no-reviewer result stays unsent. A recovered end holds it only while a
/// later run of its task is queued or live (`later_run_pending_in_store`). A later run that already ended does not hold
/// it, and a later run's failure report does not supersede it: neither says anything about this run's review.
pub(crate) async fn success_report_held(
  store: &Store,
  session_id: &str,
  run: &RunRecord,
  source: EndSource,
) -> anyhow::Result<bool> {
  if source != EndSource::Recovered {
    return Ok(false);
  }
  let meta = recovered_end_meta(store, session_id, run).await?;
  Ok(later_run_pending_in_store(store, &meta, run)?)
}

async fn recovered_end_meta(
  store: &Store,
  session_id: &str,
  run: &RunRecord,
) -> anyhow::Result<SessionMetadata> {
  store
    .load_meta(session_id)
    .await?
    .ok_or_else(|| anyhow::anyhow!("session {session_id} has no metadata for run {}", run.id))
}

/// Whether a parent fact is a child report from `child_id` that names one of `run_ids` as a run or review reference.
fn child_report_names_run(event: &CompactValue, child_id: &str, run_ids: &[&str]) -> bool {
  if event.get("type").and_then(CompactValue::as_str) != Some(event_types::CHILD_REPORT)
    || event.get(event_types::CHILD_SESSION_ID).and_then(CompactValue::as_str) != Some(child_id)
  {
    return false;
  }
  event.get(event_types::RESULT_REFS).and_then(CompactValue::as_array).is_some_and(|refs| {
    refs.iter().filter_map(CompactValue::as_str).any(|result_ref| {
      run_ids.iter().any(|id| {
        result_ref == format!("{RUN_REF_PREFIX}{id}")
          || result_ref == format!("{REVIEW_REF_PREFIX}{id}")
      })
    })
  })
}

/// Whether a later run of one of `kinds` follows `run` in its session: it is queued, live or ended. A run that a stop
/// kept from its start never runs, so it does not count.
pub(crate) fn later_run_follows_in_store(
  store: &Store,
  session_id: &str,
  run: &RunRecord,
  kinds: &[RunKind],
) -> StoreResult<bool> {
  let runs = store.list_run_records_sync(session_id)?;
  let node = store.node_facts(session_id)?;
  let task = node.task()?;
  let run_facts = store.run_facts(session_id)?;
  for other in later_runs(run, &runs, kinds) {
    if task.terminal_run_outcome(&other.id)?.is_some()
      || other.pid.is_some()
      || !run_facts.stop_requested(&other.id, None)
    {
      return Ok(true);
    }
  }
  Ok(false)
}

/// The runs of `kinds` that follow `run`: runs that started after it, or never started, as `follower_of` orders them.
/// An ended `run` that never started is placed at its end.
fn later_runs<'a>(
  run: &RunRecord,
  run_records: &'a [RunRecord],
  kinds: &[RunKind],
) -> Vec<&'a RunRecord> {
  let Some(position) = run.started_at.or(run.ended_at) else {
    return Vec::new();
  };
  run_records
    .iter()
    .filter(|other| {
      kinds.contains(&other.kind)
        && other.id != run.id
        && !other.started_at.is_some_and(|started| started <= position)
    })
    .collect()
}

/// Whether a later run of `run`'s task is live or waits to start, as the replay of an ended run reads it.
///
/// A live run has a process and no outcome. A run that waits to start has neither a process nor an outcome, and no
/// durable stop request: a held run is one of these, because low disk holds it before its launch, and a stopped or
/// withheld run never starts.
pub(crate) fn later_run_pending(
  run: &RunRecord,
  run_records: &[RunRecord],
  outcome_of: impl Fn(&str) -> StoreResult<Option<RunOutcomeKind>>,
  stop_requested: impl Fn(&str) -> bool,
) -> StoreResult<bool> {
  for other in later_runs(run, run_records, &[RunKind::Work, RunKind::Review]) {
    if outcome_of(&other.id)?.is_some() {
      continue;
    }
    if other.pid.is_some() || !stop_requested(&other.id) {
      return Ok(true);
    }
  }
  Ok(false)
}

/// Whether an ended run with `outcome` waits for a later run of its task. A review of any outcome waits, and so does a
/// failed or interrupted run. A work run's success does not: its delivery is the work's result, and the review it may
/// owe follows the run's own completion path. A blocker that the success declared waits in
/// `report_declared_blocker_to_parent`.
fn end_waits_for_later_run(run: &RunRecord, outcome: RunOutcomeKind) -> bool {
  run.kind == RunKind::Review || outcome != RunOutcomeKind::Success
}

/// Whether a `Recovered` end of `run` with `outcome` waits while a later run of its task is queued or live. That later
/// run's end owns the task's next step, as the startup replay waits (`replay_skips`).
pub(crate) fn recovered_end_waits_in_store(
  store: &Store,
  meta: &SessionMetadata,
  run: &RunRecord,
  outcome: RunOutcomeKind,
) -> StoreResult<bool> {
  if !end_waits_for_later_run(run, outcome) {
    return Ok(false);
  }
  later_run_pending_in_store(store, meta, run)
}

/// Whether the startup replay skips an ended `run` with `outcome`. It skips the end while a later run of its task is
/// queued or live (`end_waits_for_later_run`). It skips a review that a later review supersedes, and a failed review
/// that a later review outlives or whose own failure the parent already holds: that later run's end, or its replay,
/// carries the task's one report, so the replay sends no second one.
pub(crate) fn replay_skips(
  store: &Store,
  meta: &SessionMetadata,
  run: &RunRecord,
  run_records: &[RunRecord],
  outcome: RunOutcomeKind,
  outcome_of: impl Fn(&str) -> StoreResult<Option<RunOutcomeKind>> + Copy,
  stop_requested: impl Fn(&str) -> bool + Copy,
) -> StoreResult<bool> {
  if end_waits_for_later_run(run, outcome)
    && later_run_pending(run, run_records, outcome_of, stop_requested)?
  {
    return Ok(true);
  }
  if run.kind != RunKind::Review {
    return Ok(false);
  }
  if review_superseded(run, run_records, outcome_of)? {
    return Ok(true);
  }
  Ok(
    outcome == RunOutcomeKind::Failed
      && (replayed_failure_superseded(run, run_records, outcome_of, stop_requested)?
        || run_reported_in_store(store, meta, run)?),
  )
}

#[cfg(test)]
#[path = "later_run_tests.rs"]
mod tests;
