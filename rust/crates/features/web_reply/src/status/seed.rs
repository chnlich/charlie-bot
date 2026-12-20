//! The provisional Goal a manager session's first instruction snapshot reads. A manager that stores no Goal gets one
//! written into `web_status.goal` before its snapshot assembles when its task text gives a Goal that passes the Goal
//! form; the manager replaces the provisional value with `web status set` in its first round. A session whose task
//! text gives no passing Goal keeps an unset Goal, and the turn-end goal check asks it to write one.

use charliebot_core::event_types::{WEB_STATUS, WEB_STATUS_CHANGED};
use charliebot_services::FeatureContext;
use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
use charliebot_store::task_goal;
use serde_json::{Map, json};

use super::stored::{OWNER, STATUS_FIELD, payload_of, stored_status};
use super::{label, status_failure};
use crate::status_record::{GOAL_FIELD, WebStatus};

/// Write the session's provisional Goal when it stores none and its task text gives a Goal that passes the Goal
/// form, and record one `web_status` event. A session that is not a manager, that already stores a Goal, or whose
/// task text gives no passing Goal keeps its status untouched.
pub async fn seed_goal(features: &FeatureContext, meta: &SessionMetadata) -> anyhow::Result<()> {
  if meta.profile != TaskProfile::Manager {
    return Ok(());
  }
  if stored_status(meta).map_err(status_failure)?.is_some_and(|status| status.goal.is_some()) {
    return Ok(());
  }
  let guard = features.store.control_lock().await;
  let fresh = features.store.load_task_meta(&meta.id).await?;
  if fresh.profile != TaskProfile::Manager {
    return Ok(());
  }
  let stored = stored_status(&fresh).map_err(status_failure)?;
  if stored.as_ref().is_some_and(|status| status.goal.is_some()) {
    return Ok(());
  }
  let goal = task_goal::goal_of_task(fresh.task.as_ref())
    .filter(|goal| task_goal::goal_form_breaks(goal).is_empty());
  let Some(goal) = goal.filter(|goal| !goal.trim().is_empty()) else {
    return Ok(());
  };
  let mut status = stored.unwrap_or_else(|| WebStatus {
    goal: None,
    now: None,
    waiting: Vec::new(),
    remaining: Vec::new(),
    updated_at: UtcDateTime::now(),
    confirmed_at: None,
  });
  status.goal = Some(goal);
  status.updated_at = UtcDateTime::now();
  let payload = payload_of(&status);
  let values = Map::from_iter([(STATUS_FIELD.to_string(), payload.clone())]);
  features.store.update_task_slot_fields_locked(&guard, &meta.id, OWNER, values).await?;
  drop(guard);
  features
    .store
    .persist_and_broadcast(
      &meta.id,
      json!({
        "type": WEB_STATUS,
        "content": format!("Status updated: {}", label(GOAL_FIELD)),
        WEB_STATUS: payload,
        WEB_STATUS_CHANGED: [GOAL_FIELD],
      }),
    )
    .await?;
  Ok(())
}
