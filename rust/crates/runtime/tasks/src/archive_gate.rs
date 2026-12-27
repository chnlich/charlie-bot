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
    blockers.extend(input_and_run_blockers(store, dispatcher, session_id)?);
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

/// One session's queued input and running runs.
fn input_and_run_blockers(
  store: &Store,
  dispatcher: &Dispatcher,
  session_id: &str,
) -> StoreResult<Vec<String>> {
  let mut blockers = Vec::new();
  let pending = dispatcher.pending_inputs(session_id)?;
  if !pending.is_empty() {
    blockers.push(dispatch::unprocessed_input_blocker(&pending));
  }
  blockers.extend(store.run_blockers(session_id)?.into_iter().map(|blocker| blocker.reason));
  Ok(blockers)
}

/// What one session's plan registry and stored status hold its idle close with. The lines the session settles itself
/// stand apart, so the scanner tells a close that waits for that work alone from one that also waits for something else.
pub struct SessionHolds {
  /// One refusal line per approved open plan. A plan holds the idle close whatever the date of its takeoff;
  /// `plan_close_gate::COVERED_SINCE` belongs to the agent archive and the plan close.
  pub plans: Vec<String>,
  /// The texts of the stored Remaining items.
  pub remaining: Vec<String>,
  /// The refusal lines the session cannot settle: a stored Waiting on you item of any kind, and a stored status or
  /// plan registry that cannot be read.
  others: Vec<String>,
}

impl SessionHolds {
  /// The refusal lines of the work the session settles itself: its plans and its Remaining items.
  pub fn settle_lines(&self, session_id: &str) -> Vec<String> {
    let remaining =
      self.remaining.iter().map(|item| format!("{session_id}: Remaining item: {item}"));
    self.plans.iter().cloned().chain(remaining).collect()
  }
}

/// Read one session's holds. An unreadable status or plan registry is a hold that names the session, so one broken
/// session never stops the scanner round.
pub async fn session_holds(
  features: &FeatureContext,
  session_id: &str,
) -> StoreResult<SessionHolds> {
  let read_status =
    features.hooks.status_holds_reader().map_err(|error| StoreError::new(format!("{error:#}")))?;
  let mut holds = SessionHolds { plans: Vec::new(), remaining: Vec::new(), others: Vec::new() };
  let meta = features.store.load_task_meta(session_id).await?;
  match read_status(&meta) {
    Ok(status) => {
      if status.waiting {
        holds.others.push(format!("task {session_id} waits on the user"));
      }
      holds.remaining = status.remaining;
    }
    Err(error) => {
      tracing::warn!(session_id = %session_id, error = %format!("{error:#}"), "ttl_archive_status_unreadable");
      holds.others.push(format!("task {session_id} holds an unreadable status: {error:#}"));
    }
  }
  match plan_close_gate::session_plans(features, session_id) {
    Ok(plans) => {
      holds.plans = plans
        .iter()
        .filter(|plan| plan_close_gate::approved_open(plan))
        .map(|plan| format!("{session_id}: {}", plan_close_gate::settle_blocker(plan)))
        .collect();
    }
    Err(error) => {
      tracing::warn!(session_id = %session_id, error = %error, "ttl_archive_plans_unreadable");
      holds.others.push(format!("task {session_id} holds an unreadable plan registry: {error}"));
    }
  }
  Ok(holds)
}

/// The hold lines of the open sessions of the subtree. An archived member holds nothing.
async fn open_holds(features: &FeatureContext, subtree: &[String]) -> StoreResult<Vec<String>> {
  let mut lines = Vec::new();
  for session_id in subtree {
    if features.store.task_state(session_id)? != "open" {
      continue;
    }
    let holds = session_holds(features, session_id).await?;
    lines.extend(holds.settle_lines(session_id));
    lines.extend(holds.others);
  }
  Ok(lines)
}

/// Refuse the TTL close unless the target still names `ttl` and its deadline has passed. A due close returns what holds
/// it: unfinished subtree work, a pull-request listener, a Waiting on you item, a Remaining item, an approved open plan,
/// and a stored status or plan registry that cannot be read. The caller holds the tree-wide control lock through the
/// close.
pub async fn commit_gate(
  store: &Store,
  dispatcher: &Dispatcher,
  target: &SessionMetadata,
  subtree: &[String],
  ttl_minutes: u64,
) -> StoreResult<Vec<String>> {
  if mode_of(store, target)? != ArchiveMode::Ttl {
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

/// The blockers of one archive commit, by who asks for it. The idle close takes the TTL commit gate, which reads
/// `ttl_minutes`. An archive by another agent (`by_agent`) holds on the queued input and running runs of each open
/// session of the subtree, so a close drops no waiting message. A pending trigger does not hold it, since the parent
/// cannot cancel a child's trigger and the closed session's trigger never fires; nor does an open descendant, which the
/// close takes along. The user's archive has no blockers here.
pub async fn commit_gate_for(
  store: &Store,
  dispatcher: &Arc<Dispatcher>,
  target: &SessionMetadata,
  subtree: &[String],
  by_agent: bool,
  ttl_minutes: Option<u64>,
) -> StoreResult<Vec<String>> {
  if let Some(ttl_minutes) = ttl_minutes {
    return commit_gate(store, dispatcher.as_ref(), target, subtree, ttl_minutes).await;
  }
  let mut blockers = Vec::new();
  if by_agent {
    for session_id in subtree {
      if store.task_state(session_id)? != "open" {
        continue;
      }
      let own = input_and_run_blockers(store, dispatcher, session_id)?;
      blockers.extend(own.into_iter().map(|blocker| format!("{session_id}: {blocker}")));
    }
  }
  Ok(blockers)
}
