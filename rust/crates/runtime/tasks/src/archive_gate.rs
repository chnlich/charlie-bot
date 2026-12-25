//! The TTL commit gate: the checks the archive runs under its control lock before it appends a close fact.
//!
//! The gate depends on the dispatcher's pending-input reads, so it lives apart from `session_archive`, which the
//! dispatcher calls through its test seam. `completion` calls it at both archive commits.

use std::sync::Arc;

use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_services::FeatureContext;
use charliebot_store::metadata::SessionMetadata;
use charliebot_store::{Store, StoreError, StoreResult, layout};

use crate::dispatch::{self, Dispatcher};
use crate::listener_hold;
use crate::plan_close_gate;
use crate::session_archive::{ArchiveMode, deadline_after, latest_activity, mode_of};

/// The unfinished-work blockers of one subtree: a pending trigger, queued input, running run, or open child task.
///
/// The caller holds the control lock, so the facts this reads cannot change before its close.
pub fn unfinished_work_blockers(
  store: &Store,
  dispatcher: &Dispatcher,
  subtree: &[String],
) -> StoreResult<Vec<String>> {
  let mut blockers = Vec::new();
  for session_id in subtree {
    let triggers_dir = layout::triggers_dir(&store.session_dir(session_id));
    let (pending_count, _) = charliebot_store::trigger_files::pending_trigger_state(triggers_dir);
    if pending_count > 0 {
      blockers.push(format!("task {session_id} has a pending trigger"));
    }
    let pending = dispatcher.pending_inputs(session_id)?;
    if !pending.is_empty() {
      blockers.push(dispatch::unprocessed_input_blocker(&pending));
    }
    blockers.extend(store.run_blockers(session_id)?.into_iter().map(|blocker| blocker.reason));
  }
  if subtree.len() > 1 {
    let descendants = subtree.iter().skip(1);
    for descendant in descendants {
      if store.task_state(descendant)? == "open" {
        blockers.push(format!("has open descendant task {descendant}"));
      }
    }
  }
  Ok(blockers)
}

/// One refusal line per approved open plan of an open subtree session. A plan holds the idle close whatever the date
/// of its takeoff; `plan_close_gate::COVERED_SINCE` belongs to the agent archive and the plan close. The scanner wakes
/// a session whose conflict holds these lines alone, so the line of one plan is the same here and there.
pub fn plan_holds(features: &FeatureContext, session_id: &str) -> StoreResult<Vec<String>> {
  let plans = plan_close_gate::session_plans(features, session_id)?;
  Ok(
    plans
      .iter()
      .filter(|plan| plan_close_gate::approved_open(plan))
      .map(|plan| format!("{session_id}: {}", plan_close_gate::settle_blocker(plan)))
      .collect(),
  )
}

/// What waits for the user or for a plan in the open sessions of the subtree: a stored Waiting on you item of any
/// kind, and each approved open plan. An archived member holds nothing. A stored status or plan registry that cannot
/// be read holds the close, named with its session, so one broken session never stops the scanner round.
async fn open_holds(features: &FeatureContext, subtree: &[String]) -> StoreResult<Vec<String>> {
  let read_waiting =
    features.hooks.waiting_list_reader().map_err(|error| StoreError::new(format!("{error:#}")))?;
  let mut holds = Vec::new();
  for session_id in subtree {
    if features.store.task_state(session_id)? != "open" {
      continue;
    }
    let meta = features.store.load_task_meta(session_id).await?;
    match read_waiting(&meta) {
      Ok(true) => holds.push(format!("task {session_id} waits on the user")),
      Ok(false) => {}
      Err(error) => {
        tracing::warn!(session_id = %session_id, error = %format!("{error:#}"), "ttl_archive_status_unreadable");
        holds.push(format!("task {session_id} holds an unreadable status: {error:#}"));
      }
    }
    match plan_holds(features, session_id) {
      Ok(lines) => holds.extend(lines),
      Err(error) => {
        tracing::warn!(session_id = %session_id, error = %error, "ttl_archive_plans_unreadable");
        holds.push(format!("task {session_id} holds an unreadable plan registry: {error}"));
      }
    }
  }
  Ok(holds)
}

/// Refuse the TTL close unless the target still names `ttl` and its deadline has passed. A due close returns what holds
/// it: unfinished subtree work, a pull-request listener, a Waiting on you item and an approved open plan. The caller
/// holds the tree-wide control lock through the close.
pub async fn commit_gate(
  store: &Store,
  dispatcher: &Dispatcher,
  target: &SessionMetadata,
  subtree: &[String],
  ttl_minutes: u64,
) -> StoreResult<Vec<String>> {
  if mode_of(target)? != ArchiveMode::Ttl {
    return Err(StoreError::conflict(vec![format!(
      "task {} no longer archives by ttl",
      target.id
    )]));
  }
  let Some(activity) = latest_activity(store, subtree).await? else {
    return Err(StoreError::new(format!(
      "ttl task {} has no run end or inbound activity",
      target.id
    )));
  };
  let deadline = deadline_after(activity, ttl_minutes)?;
  if UtcDateTime::now() <= deadline {
    return Err(StoreError::conflict(vec![format!(
      "task {} has not reached its ttl archive deadline",
      target.id
    )]));
  }
  let mut blockers = unfinished_work_blockers(store, dispatcher, subtree)?;
  for session_id in subtree {
    blockers.extend(listener_hold::reason(dispatcher.features(), session_id)?);
  }
  blockers.extend(open_holds(dispatcher.features(), subtree).await?);
  Ok(blockers)
}

/// Apply the TTL commit gate when `ttl_minutes` names one and return its blockers; other authorities have none.
pub async fn commit_gate_for(
  store: &Store,
  dispatcher: &Arc<Dispatcher>,
  target: &SessionMetadata,
  subtree: &[String],
  ttl_minutes: Option<u64>,
) -> StoreResult<Vec<String>> {
  let Some(ttl_minutes) = ttl_minutes else {
    return Ok(Vec::new());
  };
  commit_gate(store, dispatcher.as_ref(), target, subtree, ttl_minutes).await
}
