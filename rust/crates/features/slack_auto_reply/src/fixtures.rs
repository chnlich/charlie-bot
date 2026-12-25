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

/// A draft registration of a burst inside the thread `parent`: the record's `ts` is the parent's time, `covered` the
/// burst's own messages, and the target names the thread the draft's reply posts into.
pub(crate) fn thread_registered(
  draft_id: &str,
  parent: &str,
  covered: &[&str],
  kind: &str,
  body: &str,
) -> Value {
  registered_to(
    draft_id,
    json!({
      "channel": "D1", "ts": parent, "asker": "Colleague", "text": "a question",
      "place": "dm", "kind": kind, "sources": [], "covered": covered,
    }),
    body,
    json!({"channel": "D1", "thread": parent}),
  )
}

pub(crate) fn sent(draft_id: &str) -> Value {
  json!({"type": event_types::DRAFT_SENT, "draft_id": draft_id})
}

/// A send of `draft_id` that failed with `outcome`, `rejected` or `unknown`.
pub(crate) fn failed(draft_id: &str, outcome: &str) -> Value {
  json!({
    "type": event_types::DRAFT_FAILED, "draft_id": draft_id, "error": "timed out",
    "outcome": outcome,
  })
}

pub(crate) fn skipped(ts: &str, reason: &str) -> Value {
  json!({
    "type": event_types::AUTO_REPLY_SKIPPED, "channel": "D1", "ts": ts, "asker": "Colleague",
    "text": "a question", "place": "dm", "reason": reason, "covered": [ts],
  })
}

/// A skipped row of a burst inside the thread `parent`: `ts` is the parent's time, `covered` the burst's messages.
pub(crate) fn thread_skipped(parent: &str, covered: &[&str], reason: &str) -> Value {
  json!({
    "type": event_types::AUTO_REPLY_SKIPPED, "channel": "D1", "ts": parent, "asker": "Colleague",
    "text": "a question", "place": "dm", "reason": reason, "covered": covered,
  })
}

pub(crate) fn seen(ts: &str) -> Value {
  json!({"type": event_types::AUTO_REPLY_SEEN, "channel": "D1", "ts": ts})
}
