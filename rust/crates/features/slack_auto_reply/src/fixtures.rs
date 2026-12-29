//! The log events the derivation and the reminder read, as tests write them into a session's log. Each burst is in the
//! direct message `D1`, and [`in_thread`] moves it into the thread `1000.0`.

use charliebot_core::event_types;
use serde_json::{Value, json};

/// A registered draft whose decision covered the messages `covered`. `kind` is `answer` or `needs_operator`.
pub(crate) fn draft(draft_id: &str, kind: &str, covered: &[&str]) -> Value {
  json!({
    "type": event_types::DRAFT_REGISTERED, "draft_id": draft_id, "target": {"users": ["U1"]},
    "body": "[AI auto reply] the reply",
    "reply_to": {
      "channel": "D1", "ts": covered.last(), "asker": "Colleague", "text": "a question",
      "place": "dm", "kind": kind, "sources": ["https://example.test/doc"], "covered": covered,
    },
  })
}

/// The row of a burst that got no draft.
pub(crate) fn skipped(reason: &str, covered: &[&str]) -> Value {
  json!({
    "type": event_types::AUTO_REPLY_SKIPPED, "channel": "D1", "ts": covered.last(),
    "asker": "Colleague", "text": "a question", "place": "dm", "reason": reason, "covered": covered,
  })
}

/// `event` for a burst inside a thread: its record is dated by the thread's parent, and a draft posts into the thread.
pub(crate) fn in_thread(mut event: Value) -> Value {
  if event["type"] == event_types::DRAFT_REGISTERED {
    event["reply_to"]["ts"] = json!("1000.0");
    event["target"] = json!({"channel": "D1", "thread": "1000.0"});
  } else {
    event["ts"] = json!("1000.0");
  }
  event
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

pub(crate) fn seen(ts: &str) -> Value {
  json!({"type": event_types::AUTO_REPLY_SEEN, "channel": "D1", "ts": ts})
}
