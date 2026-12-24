//! The sender's own record of a `session send`: one `message_sent` event in the sending session's log, which tells a
//! reader of that log whom the session wrote to.

use charliebot_core::event_types;
use charliebot_store::{StoreResult, control_events};
use serde_json::json;

use crate::dispatch::Dispatcher;

impl Dispatcher {
  /// Record in the sender's log that it sent `text` to `target_session_id`. A replay of the same `request_id` records
  /// nothing more.
  pub(crate) async fn record_message_sent(
    &self,
    sender_id: &str,
    target_session_id: &str,
    target_name: &str,
    text: &str,
    request_id: Option<&str>,
  ) -> StoreResult<()> {
    let mut event = json!({
      "type": event_types::MESSAGE_SENT,
      (event_types::TO_SESSION): target_session_id,
      (event_types::TO_SESSION_NAME): target_name,
      "text": text,
    });
    if let Some(request_id) = request_id {
      let id = control_events::stable_request_event_id(
        sender_id,
        &format!("{}:{request_id}", event_types::MESSAGE_SENT),
      );
      if self.store.stored_event_sync(sender_id, &id)?.is_some() {
        return Ok(());
      }
      event["id"] = json!(id);
    }
    self.store.append_chat_event(sender_id, event).await?;
    Ok(())
  }
}
