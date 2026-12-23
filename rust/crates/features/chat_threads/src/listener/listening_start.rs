//! When a session began to listen to the place it holds, and the unread rule that rests on it. A channel listener holds
//! no read point for a thread it has stored nothing from, so such a thread counts only the messages posted from the
//! listening start on. The start is the time of the session's newest `listener` event that began a channel place; a
//! thread place's event, such as an operator direct message opened on another platform, does not move it. The catch-up
//! (`backfill`) and the reply judgment (`reply_list`) both read this rule.

use charliebot_core::event_types;
use charliebot_services::FeatureContext;
use charliebot_store::metadata::UtcDateTime;
use serde_json::Value;

use crate::thread_base::{ThreadPlatform, ThreadReplyError};
use crate::thread_event::ThreadEventData;

/// The listening start of `session_id` in epoch milliseconds. None when its log records no start, which bounds nothing.
pub fn listening_start_millis(
  features: &FeatureContext,
  session_id: &str,
) -> Result<Option<i64>, ThreadReplyError> {
  let events = features.store.load_all_facts_view_sync(session_id)?;
  let Some(event) = events.iter().rev().map(|event| event.event_value()).find(starts_listening)
  else {
    return Ok(None);
  };
  let timestamp = event.get("timestamp").and_then(Value::as_str).ok_or_else(|| {
    ThreadReplyError::failure(format!("a listener event of {session_id} carries no timestamp"))
  })?;
  let time = UtcDateTime::parse(timestamp).map_err(ThreadReplyError::failure)?;
  let millis = time.into_inner().unix_timestamp_nanos() / 1_000_000;
  Ok(Some(i64::try_from(millis).map_err(ThreadReplyError::failure)?))
}

/// Whether the message `id` was posted before the listening start `start`.
pub fn posted_before(platform: &ThreadPlatform, id: &str, start: Option<i64>) -> bool {
  start.zip(platform.id_key.epoch_millis(id)).is_some_and(|(start, posted)| posted < start)
}

fn starts_listening(event: &Value) -> bool {
  let field = |name: &str| event.get(name).and_then(Value::as_str);
  field("type") == Some(event_types::SYSTEM)
    && field("subtype") == Some(event_types::LISTENER_SUBTYPE)
    && field(event_types::LISTENER_SCOPE) == Some("channel")
    && matches!(
      field(event_types::LISTENER_KIND),
      Some(event_types::LISTENER_ATTACHED | event_types::LISTENER_MOVED_HERE)
    )
}
