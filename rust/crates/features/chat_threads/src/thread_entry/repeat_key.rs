//! The repeat key of a thread reply: the caller's request id and the thread the reply resolves to, or for a new group
//! message the group it posts in. One run sends the
//! same text to two threads under one request id, so neither the stored event nor a post key the platform
//! deduplicates on may rest on the request id alone.

use charliebot_core::event_types;
use charliebot_services::FeatureContext;
use charliebot_store::control_events;
use serde_json::Value;

use crate::thread_base::{ThreadPlatform, ThreadReplyError};
use crate::thread_event::{REPLY_THREAD, ThreadEventData};

/// The request id as one thread sees it: the value the reply's event id, and a deduplicated post key, derive from.
pub(super) fn in_thread(request_id: &str, thread_id: &str) -> String {
  format!("{request_id}@{thread_id}")
}

/// The id of the event that records the reply of `request_id` in the thread `thread_id`.
pub(super) fn event_id(session_id: &str, request_id: &str, thread_id: &str) -> String {
  control_events::stable_request_event_id(session_id, &in_thread(request_id, thread_id))
}

/// The stored reply event of `request_id` in the thread `thread_id`, when the log holds it. A release that keyed the
/// event by the request id alone recorded the thread in the payload only, so such an event counts when its payload
/// names this thread.
pub(super) fn stored_reply(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  session_id: &str,
  request_id: &str,
  thread_id: &str,
  text: &str,
) -> Result<Option<Value>, ThreadReplyError> {
  let events = features.store.load_all_facts_view_sync(session_id)?;
  let lookup = |event_id: &str| {
    control_events::replay_request_event(
      events.iter(),
      event_id,
      request_id,
      platform.reply_event_type,
      text,
      None,
    )
  };
  if let Some(existing) = lookup(&event_id(session_id, request_id, thread_id))? {
    return Ok(Some(existing));
  }
  let unscoped = lookup(&control_events::stable_request_event_id(session_id, request_id))?;
  Ok(unscoped.filter(|event| event[platform.reply_event_type][REPLY_THREAD] == thread_id))
}

/// The stored reply event of `request_id` in whichever thread it went to. Only a session with no place and no origin
/// thread asks this: its reply names no thread until it opens one.
pub(crate) fn stored_reply_in_any_thread(
  features: &FeatureContext,
  platform: &ThreadPlatform,
  session_id: &str,
  request_id: &str,
  text: &str,
) -> Result<Option<Value>, ThreadReplyError> {
  let events = features.store.load_all_facts_view_sync(session_id)?;
  Ok(
    events
      .iter()
      .find(|event| {
        event.text_field("type") == Some(platform.reply_event_type)
          && event.text_field(event_types::REQUEST_ID) == Some(request_id)
          && event.text_field("content") == Some(text)
      })
      .map(ThreadEventData::event_value),
  )
}
