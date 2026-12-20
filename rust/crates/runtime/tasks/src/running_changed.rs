//! The running interval's sidebar notification.

use charliebot_core::event_types;
use charliebot_store::metadata::{HAS_RUNNING_TASKS, THINKING_SINCE, UtcDateTime};
use charliebot_store::{Store, StoreResult};
use serde_json::{Map, Value, json};

/// Broadcast the sidebar's activity verdict for a session's busy interval.
pub(crate) async fn broadcast_running_changed(
  store: &Store,
  session_id: &str,
  has_running_tasks: bool,
  thinking_since: Option<UtcDateTime>,
) -> StoreResult<()> {
  let mut fields = Map::new();
  fields.insert(HAS_RUNNING_TASKS.to_string(), json!(has_running_tasks));
  fields.insert(
    THINKING_SINCE.to_string(),
    thinking_since.map(|value| json!(value.to_isoformat_text())).unwrap_or(Value::Null),
  );
  store.broadcast_sidebar(session_id, event_types::RUNNING_CHANGED, fields).await
}
