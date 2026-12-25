//! The one-event read the thread helpers share, over an owned `Value` or an entry of the chat log's cache.
//!
//! A session's log runs to hundreds of megabytes, and a cached event's `Value` form is a deep copy of it. A helper that
//! scans the log therefore tests an event with `text_field` or `field_value`, and copies only the events it keeps. A leaf module, so the listener and the thread helpers both name it without a
//! cycle.

use charliebot_store::{ChatEvent, CompactValue, SharedChatEvent};
use serde_json::Value;

/// The field of a reply event's platform block that names the thread the reply posted into.
pub(crate) const REPLY_THREAD: &str = "thread";

/// Read one event of either an owned value or the shared event cache.
pub trait ThreadEventData {
  /// The whole event, copied.
  fn event_value(&self) -> Value;

  /// The top-level string field `name`, borrowed.
  fn text_field(&self, name: &str) -> Option<&str>;

  /// The top-level field `name`, copied alone.
  fn field_value(&self, name: &str) -> Option<Value>;
}

impl ThreadEventData for Value {
  fn event_value(&self) -> Value {
    self.clone()
  }

  fn text_field(&self, name: &str) -> Option<&str> {
    self.get(name).and_then(Value::as_str)
  }

  fn field_value(&self, name: &str) -> Option<Value> {
    self.get(name).cloned()
  }
}

impl ThreadEventData for ChatEvent {
  fn event_value(&self) -> Value {
    self.to_value()
  }

  fn text_field(&self, name: &str) -> Option<&str> {
    self.get(name).and_then(CompactValue::as_str)
  }

  fn field_value(&self, name: &str) -> Option<Value> {
    self.get(name).map(CompactValue::to_value)
  }
}

impl ThreadEventData for SharedChatEvent {
  fn event_value(&self) -> Value {
    self.as_ref().to_value()
  }

  fn text_field(&self, name: &str) -> Option<&str> {
    self.as_ref().text_field(name)
  }

  fn field_value(&self, name: &str) -> Option<Value> {
    self.as_ref().field_value(name)
  }
}
