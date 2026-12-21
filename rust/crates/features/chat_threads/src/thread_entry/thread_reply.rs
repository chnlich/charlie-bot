//! The current-turn check for a command-side thread reply.

use std::sync::Arc;

use charliebot_core::event_types::COLD_READ_CHECK;
use charliebot_core::reply::{OVER_BUDGET_FIELD, is_over_budget};
use charliebot_core::text_repr::sha256_bytes_hex;
use charliebot_services::FeatureContext;
use charliebot_session_api::Handles;
use charliebot_store::CompactValue;
use charliebot_tasks::cold_read::THREAD_REPLY;
use charliebot_tasks::reply_rounds::{self, CheckRecord, Round};
use charliebot_tasks::session_turn;
use serde_json::{Value, json};

use crate::listener::reply::{self, stored_message_id};
use crate::listener::sender_role::{SENDER_ROLE, SenderRole};
use crate::thread_base::{ThreadAdapter, ThreadPlatform, ThreadReplyError, load_chat_events};
use crate::thread_entry::file_links::{application_route_links, operator_only_note};
use crate::thread_event::ThreadEventData;

/// Whether a command-side reply needs a cold read and, when it does, the turn record the reader receives.
pub(crate) async fn check_reply_to_thread(
  adapter: &Arc<dyn ThreadAdapter>,
  handles: &Arc<Handles>,
  session_id: &str,
  text: &str,
  thread: Option<&str>,
  request_id: Option<&str>,
) -> Result<Value, ThreadReplyError> {
  let features = &handles.features;
  let platform = adapter.platform();
  let target = reply::reply_target(features, platform, session_id, thread).await?;
  let key = target_key(platform, &target.origin)?;
  let config = features.config.get().map_err(ThreadReplyError::failure)?;
  let operator_only_links = application_route_links(text, config.server.port);
  if let Some(request_id) = request_id {
    let event_id =
      charliebot_store::control_events::stable_request_event_id(session_id, request_id);
    let events = features.store.load_all_facts_view_sync(session_id)?;
    if let Some(existing) = charliebot_store::control_events::replay_request_event(
      events.iter(),
      &event_id,
      request_id,
      platform.reply_event_type,
      text,
      None,
    )? {
      return Ok(reply_receipt(&existing, &operator_only_links, platform));
    }
  }

  let thread_id =
    (platform.listener.thread_of)(&target.origin).expect("target_key validated a thread id");
  let events = load_chat_events(features, session_id).await?;
  let has_other = events.iter().any(|event| {
    let value = event.event_value();
    stored_message_id(platform, event, &thread_id).is_some()
      && value.get(platform.name).and_then(|block| block.get(SENDER_ROLE)).and_then(Value::as_str)
        == Some(SenderRole::Other.as_str())
  });
  if !has_other {
    return Ok(json!({"read_required": false, "findings": [], "target": key}));
  }

  let digest = sha256_bytes_hex(text.as_bytes());
  let records = check_records(features, session_id, &digest, &key)?;
  match reply_rounds::round_of(&records) {
    Round::Post { findings } => Ok(json!({
      "read_required": false,
      "findings": findings,
      "target": key,
    })),
    Round::Read { round } => {
      let turn =
        session_turn::current_turn(features, session_id).map_err(ThreadReplyError::failure)?;
      Ok(json!({
        "read_required": true,
        "round": round,
        "turn_text": session_turn::thread_reply_turn_text(&turn),
        "target": key,
      }))
    }
  }
}

/// The target key that scopes one reply's recorded reads to its platform thread.
pub(crate) fn target_key(
  platform: &crate::thread_base::ThreadPlatform,
  origin: &Value,
) -> Result<String, ThreadReplyError> {
  let thread_id = (platform.listener.thread_of)(origin).ok_or_else(|| {
    ThreadReplyError::failure(format!("the {} reply target names no thread", platform.name))
  })?;
  Ok(format!("{}:{thread_id}", platform.name))
}

/// The recorded findings of this text in this platform thread, in log order.
pub(crate) fn recorded_findings_for(
  features: &FeatureContext,
  session_id: &str,
  text: &str,
  target: &str,
) -> Result<Vec<String>, ThreadReplyError> {
  let digest = sha256_bytes_hex(text.as_bytes());
  Ok(reply_rounds::recorded_findings(&check_records(features, session_id, &digest, target)?))
}

fn check_records(
  features: &FeatureContext,
  session_id: &str,
  digest: &str,
  target: &str,
) -> Result<Vec<CheckRecord>, ThreadReplyError> {
  let events = features.store.load_all_facts_view_sync(session_id)?;
  Ok(
    events
      .iter()
      .filter(|event| {
        event.get("type").and_then(CompactValue::as_str) == Some(COLD_READ_CHECK)
          && event.get("name").and_then(CompactValue::as_str) == Some(THREAD_REPLY)
          && event.get("reply_sha256").and_then(CompactValue::as_str) == Some(digest)
          && event.get("target").and_then(CompactValue::as_str) == Some(target)
      })
      .map(|event| CheckRecord {
        findings: event
          .get("findings")
          .and_then(CompactValue::as_array)
          .map(|findings| {
            findings.iter().filter_map(CompactValue::as_str).map(str::to_string).collect()
          })
          .unwrap_or_default(),
      })
      .collect(),
  )
}

pub(super) fn reply_receipt(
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
