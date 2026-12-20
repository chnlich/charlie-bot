//! The async handoffs that cover a user message its turn leaves without a web reply. A turn that delegates work, arms a
//! delayed trigger or opens a child session after the message was received has handed the message off: the answer comes
//! from that work, and the session status holds what it waits on. A handoff that started before the receipt covers
//! nothing, so a trigger or child that already existed when the message arrived does not exempt it.

use std::sync::Arc;

use anyhow::Context;
use charliebot_core::event_types::TASK_DELEGATED;
use charliebot_services::FeatureContext;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::trigger_files::TriggerStatus;
use charliebot_triggers::triggers::list_session_triggers;
use serde_json::Value;

/// The task state of a session that is still open.
pub(crate) const OPEN: &str = "open";

/// Whether the session started an async handoff strictly after `receipt_ts`: a `task_delegated` event of the turn
/// (`charliebot delegate`), a pending trigger of the session (`charliebot session trigger`), or an open direct child
/// session (`charliebot improve start` or a child manager). Every instant is compared as a parsed `UtcDateTime`.
pub(crate) async fn has_async_handoff_after(
  features: &Arc<FeatureContext>,
  session_id: &str,
  turn: &[Value],
  receipt_ts: UtcDateTime,
) -> anyhow::Result<bool> {
  if delegated_after(turn, receipt_ts)? {
    return Ok(true);
  }
  if trigger_created_after(features, session_id, receipt_ts).await? {
    return Ok(true);
  }
  child_created_after(features, session_id, receipt_ts)
}

/// Whether the turn holds a `task_delegated` event stamped after `receipt_ts`.
fn delegated_after(turn: &[Value], receipt_ts: UtcDateTime) -> anyhow::Result<bool> {
  for event in turn.iter().filter(|event| event["type"] == TASK_DELEGATED) {
    let stamped = event["timestamp"].as_str().context("a task_delegated event has no timestamp")?;
    let at = UtcDateTime::parse(stamped)
      .with_context(|| format!("parse task_delegated timestamp {stamped}"))?;
    if at > receipt_ts {
      return Ok(true);
    }
  }
  Ok(false)
}

/// Whether the session holds a pending trigger created strictly after `receipt_ts`.
async fn trigger_created_after(
  features: &Arc<FeatureContext>,
  session_id: &str,
  receipt_ts: UtcDateTime,
) -> anyhow::Result<bool> {
  let triggers = list_session_triggers(features, session_id).await?;
  Ok(
    triggers
      .iter()
      .any(|trigger| trigger.status == TriggerStatus::Pending && trigger.created_at > receipt_ts),
  )
}

/// Whether an open direct child of the session was created strictly after `receipt_ts`.
fn child_created_after(
  features: &Arc<FeatureContext>,
  session_id: &str,
  receipt_ts: UtcDateTime,
) -> anyhow::Result<bool> {
  let snapshot = features.store.task_tree_snapshot()?;
  for child_id in snapshot.child_ids(Some(session_id)) {
    if features.store.task_state_fast(child_id)? != OPEN {
      continue;
    }
    if snapshot.meta(child_id)?.created_at > receipt_ts {
      return Ok(true);
    }
  }
  Ok(false)
}
