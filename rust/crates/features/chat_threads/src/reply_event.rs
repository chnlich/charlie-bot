//! The chat line a channel package's reply event renders as.
//!
//! Every channel package renders its reply event as one `thread_reply` line that names the platform, so the line's shape
//! has one owner here. The platform's name comes from `thread_base::ThreadPlatform`. The reply receipt and the
//! operator-only note are here too: `thread_entry` posts them, the operator-DM flow reads the receipt back, and all
//! three live below the modules that would otherwise cycle.

use charliebot_core::event_types::THREAD_REPLY_ROLE;
use charliebot_core::reply::{OVER_BUDGET_FIELD, is_over_budget};
use charliebot_core::text_repr;
use serde_json::{Value, json};

use crate::thread_base::ThreadPlatform;
use crate::thread_event::REPLY_THREAD;

/// The chat line the platform's reply event renders as: its role `thread_reply`, the platform's name, the reply's
/// content and, when the event records it, the thread it went to. An event without content renders empty content.
pub fn reply_line(platform: &ThreadPlatform, event: &Value) -> Value {
  let content = event.get("content").map(text_repr::value_str).unwrap_or_default();
  let mut line = json!({"role": THREAD_REPLY_ROLE, "platform": platform.name, "content": content});
  if let Some(thread) = event.get(platform.reply_event_type).and_then(|sent| sent.get(REPLY_THREAD))
  {
    line[REPLY_THREAD] = thread.clone();
  }
  line
}

/// The reply receipt a stored thread reply answers with: the posted flag, the text, the operator-only note, the
/// character count and chunk count, and the over-budget flag. `thread_entry` builds it for a fresh post and a replay;
/// `listener::operator_dm` replays one for a retried operator-DM start.
pub(crate) fn reply_receipt(
  event: &Value,
  operator_only_links: &[String],
  platform: &ThreadPlatform,
) -> Value {
  let payload = event
    .get(platform.reply_event_type)
    .expect("a stored thread reply contains its platform payload");
  let chars = payload
    .get("chars")
    .and_then(Value::as_u64)
    .expect("a stored reply contains its character count");
  json!({
    "posted": true,
    "text": event["content"],
    "operator_only_note": operator_only_note(operator_only_links),
    "chars": chars,
    "chunks": payload["chunks"],
    (OVER_BUDGET_FIELD): is_over_budget(chars as usize),
  })
}

/// The readback field that names the message a new group message posted, which `--thread` takes afterwards.
pub(crate) const MESSAGE_ID: &str = "message_id";

/// The receipt of a stored reply (`reply_receipt`). With `names_message`, the reply was a new group message, and the
/// receipt also names that message: the thread its stored reply records.
pub(crate) fn stored_receipt(
  event: &Value,
  operator_only_links: &[String],
  platform: &ThreadPlatform,
  names_message: bool,
) -> Value {
  let mut receipt = reply_receipt(event, operator_only_links, platform);
  if names_message {
    receipt[MESSAGE_ID] = event[platform.reply_event_type][REPLY_THREAD].clone();
  }
  receipt
}

/// The readback's one line naming the application-route links that reach the operator alone (`operator_only_note`).
pub fn operator_only_note(links: &[String]) -> Option<String> {
  if links.is_empty() {
    return None;
  }
  Some(format!(
    "Application-route links stay as written; the operator alone can open them: {}",
    links.join(", ")
  ))
}

#[cfg(test)]
mod tests {
  use super::*;

  /// For you pairs a stale-thread refusal with the reply to the same thread, so the line names the thread.
  #[test]
  fn a_reply_line_names_the_thread_the_reply_went_to() {
    let platform = &crate::platforms::slack::thread_contract::SLACK;
    let event = json!({"content": "answer", "slack_reply": {"thread": "1700000000.000100"}});
    assert_eq!(reply_line(platform, &event)["thread"], "1700000000.000100");
  }
}
