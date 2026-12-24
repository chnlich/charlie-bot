//! The one-event read the thread helpers share: an event's `Value` form, whether the event is an owned value or a
//! shared entry of the chat log's cache. A leaf module, so the listener and the thread helpers both name it without a
//! cycle.

use charliebot_store::{ChatEvent, SharedChatEvent};
use serde_json::Value;

/// The field of a reply event's platform block that names the thread the reply posted into.
pub(crate) const REPLY_THREAD: &str = "thread";

/// Read one event as the `Value` form these helpers check, from either an owned value or the
/// shared event cache.
pub trait ThreadEventData {
  fn event_value(&self) -> Value;
}

impl ThreadEventData for Value {
  fn event_value(&self) -> Value {
    self.clone()
  }
}

impl ThreadEventData for ChatEvent {
  fn event_value(&self) -> Value {
    self.to_value()
  }
}

impl ThreadEventData for SharedChatEvent {
  fn event_value(&self) -> Value {
    self.as_ref().to_value()
  }
}
