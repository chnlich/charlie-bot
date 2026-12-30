//! The seed of a manager session's Goal. A manager whose stored Goal is empty takes the Goal of its task text when that
//! Goal passes the Goal form: a passing task Goal is the manager's Goal. A session whose task text gives no passing
//! Goal keeps an unset Goal, and the turn-end goal check asks its manager to store one.

use charliebot_core::event_types::{WEB_STATUS, WEB_STATUS_CHANGED};
use charliebot_services::FeatureContext;
use charliebot_store::metadata::{SessionMetadata, TaskProfile, UtcDateTime};
use charliebot_store::{live_append, task_goal};
use serde_json::{Map, json};

use super::label;
use super::stored::failure;
use super::stored::{OWNER, STATUS_FIELD, payload_of, stored_status};
use crate::status_record::{GOAL_FIELD, WebStatus};

/// Write the task text's Goal as the session's Goal when it stores none and that Goal passes the Goal form, and record
/// one `web_status` event under the control lock. A session that is not a manager, that already stores a Goal, or
/// whose task text gives no passing Goal keeps its status untouched.
pub async fn seed_goal(features: &FeatureContext, meta: &SessionMetadata) -> anyhow::Result<()> {
  if meta.profile != TaskProfile::Manager {
    return Ok(());
  }
  if stored_status(meta).map_err(failure)?.is_some_and(|status| status.goal.is_some()) {
    return Ok(());
  }
  // The event's append under the lock stamps its index from the live log, which a cold cache would read whole.
  let _ = features.store.prime_aggregator(&meta.id).await;
  let _ = features.store.read_metadata_fresh(&meta.id);
  let guard = features.store.control_lock().await;
  let fresh = features.store.load_task_meta(&meta.id).await?;
  if fresh.profile != TaskProfile::Manager {
    return Ok(());
  }
  let stored = stored_status(&fresh).map_err(failure)?;
  if stored.as_ref().is_some_and(|status| status.goal.is_some()) {
    return Ok(());
  }
  let goal = task_goal::goal_of_task(fresh.task.as_ref())
    .filter(|goal| task_goal::goal_form_breaks(goal).is_empty());
  let Some(goal) = goal.filter(|goal| !goal.trim().is_empty()) else {
    return Ok(());
  };
  let mut status = stored.unwrap_or_else(|| WebStatus {
    keep_improving: false,
    quota_paced: false,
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
  let live_epoch = features.store.live_aggregator_epoch(&meta.id);
  let event = features.store.append_chat_event_locked(
    &guard,
    &meta.id,
    json!({
      "type": WEB_STATUS,
      "content": format!("Status updated: {}", label(GOAL_FIELD)),
      WEB_STATUS: payload,
      WEB_STATUS_CHANGED: [GOAL_FIELD],
    }),
  )?;
  guard.release().await?;
  live_append::announce_without_cold_build(&features.store, &meta.id, &event, live_epoch).await?;
  Ok(())
}
