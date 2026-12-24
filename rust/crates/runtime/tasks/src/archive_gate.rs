//! The TTL commit gate: the checks the archive runs under its control lock before it appends a close fact.
//!
//! The gate depends on the dispatcher's pending-input reads, so it lives apart from `session_archive`, which the
//! dispatcher calls through its test seam. `completion` calls it at both archive commits.

use std::sync::Arc;

use charliebot_core::utc_datetime::UtcDateTime;
use charliebot_store::metadata::SessionMetadata;
use charliebot_store::{Store, StoreError, StoreResult, layout};

use crate::dispatch::{self, Dispatcher};
use crate::listener_hold;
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

/// Refuse the TTL close unless the target still names `ttl`, its deadline has passed, and the subtree has no
/// unfinished work. The caller holds the tree-wide control lock through the close.
pub async fn commit_gate(
  store: &Store,
  dispatcher: &Dispatcher,
  target: &SessionMetadata,
  subtree: &[String],
  ttl_minutes: u64,
) -> StoreResult<()> {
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
  if !blockers.is_empty() {
    return Err(StoreError::conflict(blockers));
  }
  Ok(())
}

/// Apply the TTL commit gate when `ttl_minutes` names one; other authorities pass through unchanged.
pub async fn commit_gate_for(
  store: &Store,
  dispatcher: &Arc<Dispatcher>,
  target: &SessionMetadata,
  subtree: &[String],
  ttl_minutes: Option<u64>,
) -> StoreResult<()> {
  let Some(ttl_minutes) = ttl_minutes else {
    return Ok(());
  };
  commit_gate(store, dispatcher.as_ref(), target, subtree, ttl_minutes).await
}
