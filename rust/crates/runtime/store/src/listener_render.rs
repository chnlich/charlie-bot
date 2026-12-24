//! The transcript message of a listener event. A `listener` system event (`render_listener(event, false)`) names the
//! place attaching to its session, and a `listener_moved` record (`departure`) names the place leaving it. Each message
//! carries the kind, the place label and scope, the count of waiting messages, and the session the place went to or came
//! from; the page draws from these fields, and the content names the same move for a reader that takes text.

use charliebot_core::event_types::{self, EventFields};
use serde_json::{Value, json};

use crate::event_text::event_str;
use crate::{StoreError, StoreResult};

/// The role of a listener event's transcript message. The For-you layer shows it (`FOR_YOU_ROLES`).
pub const LISTENER_ROLE: &str = "listener";

/// A listener's message. A `listener_moved` record (`departure`) names the place leaving this session, and a listener
/// `system` event names the place attaching here. Either way the message carries the kind, the place label and scope,
/// the count of waiting messages, and the session the place went to or came from, which the page draws from these
/// fields. The content names the same move for a reader that takes text.
pub(crate) fn render_listener<E: EventFields>(event: &E, departure: bool) -> StoreResult<Value> {
  let kind = event.field(event_types::LISTENER_KIND).map(event_str).unwrap_or_default();
  let label = event.field(event_types::LISTENER_LABEL).map(event_str).unwrap_or_default();
  let scope = event.field(event_types::LISTENER_SCOPE).map(event_str).unwrap_or_default();
  let (count, other_id, other_name) = if departure {
    let count = event.field(event_types::INPUT_IDS).and_then(E::array_items).map_or(0, <[E]>::len);
    let to_id = event.field(event_types::TO_SESSION_ID).and_then(E::as_str_field);
    let to_name = event.field(event_types::LISTENER_TO_SESSION_NAME).and_then(E::as_str_field);
    (count, to_id, to_name)
  } else {
    let count = event.field(event_types::LISTENER_COUNT).and_then(E::as_u64_field).unwrap_or(0);
    let from_id = event.field(event_types::FROM_SESSION_ID).and_then(E::as_str_field);
    let from_name = event.field(event_types::LISTENER_FROM_SESSION_NAME).and_then(E::as_str_field);
    (usize::try_from(count).unwrap_or(usize::MAX), from_id, from_name)
  };
  let content = match kind.as_str() {
    event_types::LISTENER_ATTACHED => format!("Listening to {label}"),
    event_types::LISTENER_MOVED_HERE => {
      format!(
        "Listener moved here from {}: {label}; {count} waiting message(s) moved with it",
        other_name.unwrap_or_default()
      )
    }
    event_types::LISTENER_MOVED_AWAY => {
      format!(
        "Listener moved to {}: {label}; {count} waiting message(s) moved with it",
        other_name.unwrap_or_default()
      )
    }
    event_types::LISTENER_REMOVED => {
      format!("Listener removed from {label}; {count} waiting message(s) withdrawn")
    }
    event_types::LISTENER_NOT_FOUND => {
      format!("Listener removed from {label}; GitHub answers that it does not exist")
    }
    event_types::LISTENER_SWITCHED => {
      format!("Session switched away from {label}; {count} waiting message(s) withdrawn")
    }
    other => {
      return Err(StoreError::new(format!("a listener event names no kind it knows: {other:?}")));
    }
  };
  Ok(json!({
    "role": LISTENER_ROLE,
    "kind": kind,
    "label": label,
    "scope": scope,
    "count": count,
    "other_session_id": other_id,
    "other_session_name": other_name,
    "content": content,
  }))
}

#[cfg(test)]
mod tests {
  use charliebot_core::config::BackendsConfig;
  use serde_json::{Value, json};

  use crate::aggregator::MessageAggregator;

  fn frames_of(events: &[Value]) -> Vec<Value> {
    let mut aggregator = MessageAggregator::new(0, false, BackendsConfig::default());
    let mut frames = Vec::new();
    for event in events {
      frames.extend(aggregator.feed(event).unwrap());
    }
    frames.extend(aggregator.flush_pending());
    frames
  }

  #[test]
  fn a_listener_event_renders_the_fields_the_page_draws_from() {
    let events = [
      json!({"id": "e1", "type": "system", "subtype": "listener", "kind": "moved_here", "label": "Slack #alerts",
        "scope": "thread", "count": 3, "from_session_id": "s1", "from_session_name": "Synthetic session A"}),
      json!({"id": "e2", "type": "listener_moved", "platform": "slack", "place": "T1-C2-1", "label": "Slack #alerts",
        "scope": "channel", "kind": "moved_away", "to_session_id": "s2", "to_session_name": "Synthetic session B",
        "input_ids": ["a", "b"]}),
      json!({"id": "e3", "type": "listener_moved", "platform": "slack", "place": "T1-C2", "label": "Slack #alerts",
        "scope": "channel", "kind": "removed", "to_session_id": null, "to_session_name": null, "input_ids": []}),
    ];
    let listeners: Vec<Value> = frames_of(&events)
      .into_iter()
      .map(|frame| frame["message"].clone())
      .filter(|message| message["role"] == "listener")
      .collect();
    assert_eq!(listeners.len(), 3);
    assert_eq!(listeners[0]["kind"], "moved_here");
    assert_eq!(listeners[0]["count"], 3);
    assert_eq!(listeners[0]["other_session_id"], "s1");
    assert_eq!(listeners[0]["other_session_name"], "Synthetic session A");
    assert_eq!(listeners[1]["kind"], "moved_away");
    assert_eq!(listeners[1]["count"], 2, "a departure counts the ids it carried");
    assert_eq!(listeners[1]["other_session_name"], "Synthetic session B");
    assert_eq!(listeners[2]["kind"], "removed");
    assert_eq!(listeners[2]["count"], 0);
    assert_eq!(listeners[2]["other_session_id"], Value::Null);
    assert_eq!(listeners[2]["scope"], "channel");
  }
}
