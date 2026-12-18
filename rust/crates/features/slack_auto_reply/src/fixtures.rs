//! The log events the derivation and the reminder read, as tests write them into a session's log.

use charliebot_core::event_types;
use serde_json::{Value, json};

pub(crate) fn registered(draft_id: &str, reply_to: Value, body: &str) -> Value {
  registered_to(draft_id, reply_to, body, json!({"users": ["U1"]}))
}

/// A registration whose draft targets `target`, the shape the draft route writes.
pub(crate) fn registered_to(draft_id: &str, reply_to: Value, body: &str, target: Value) -> Value {
  json!({
    "type": event_types::DRAFT_REGISTERED,
    "draft_id": draft_id,
    "target": target,
    "body": body,
    "reply_to": reply_to,
  })
}

pub(crate) fn reply_to(ts: &str, kind: &str) -> Value {
  json!({
    "channel": "D1", "ts": ts, "asker": "Colleague", "text": "a question",
    "place": "dm", "kind": kind, "sources": ["https://example.test/doc"], "covered": [ts],
  })
}

pub(crate) fn sent(draft_id: &str) -> Value {
  json!({"type": event_types::DRAFT_SENT, "draft_id": draft_id})
}

pub(crate) fn skipped(ts: &str, reason: &str) -> Value {
  json!({
    "type": event_types::AUTO_REPLY_SKIPPED, "channel": "D1", "ts": ts, "asker": "Colleague",
    "text": "a question", "place": "dm", "reason": reason, "covered": [ts],
  })
}

pub(crate) fn seen(ts: &str) -> Value {
  json!({"type": event_types::AUTO_REPLY_SEEN, "channel": "D1", "ts": ts})
}
