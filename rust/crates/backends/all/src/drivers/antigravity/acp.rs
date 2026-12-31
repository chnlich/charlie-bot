//! The Antigravity ACP dialect: agy's own reading of its `session/update` notifications. When the AI credits run out
//! mid-turn, `agy acp` reports no JSON-RPC error and exits 0: it streams the refusal as an `agent_message_chunk` whose
//! text opens with the `⚠` warning banner, then answers the prompt `end_turn`. The dialect turns that chunk into the
//! turn's error event and marks the prompt failed, so the run ends as a quota failure and the pool fails over.

use charliebot_agents::acp::codec::{AcpDialect, DialectOutput};
use charliebot_agents::event_builders::make_error_event;
use charliebot_agents::provider_refusal::bare_answer_refusal;
use charliebot_services::acp_update::{AGENT_MESSAGE_CHUNK, chunk_text, update_kind};
use charliebot_services::acp_usage::Usage;
use serde_json::Value;

/// The Antigravity reading of `session/update`: a `⚠`-bannered provider refusal chunk fails its prompt.
pub struct AntigravityDialect;

impl AcpDialect for AntigravityDialect {
  fn update(&mut self, update: &Value) -> Option<DialectOutput> {
    if update_kind(update) != Some(AGENT_MESSAGE_CHUNK) {
      return None;
    }
    let text = chunk_text(update)?;
    let trimmed = text.trim();
    if !trimmed.starts_with('⚠') || bare_answer_refusal(trimmed).is_none() {
      return None;
    }
    Some(DialectOutput {
      events: vec![make_error_event(trimmed)],
      usage: Usage::default(),
      failed: true,
    })
  }
}

#[cfg(test)]
mod tests {
  use charliebot_agents::acp::codec::{AcpCodec, SESSION_ID, SharedSession};
  use charliebot_agents::event_builders::make_error_event;
  use charliebot_core::event_types;
  use charliebot_services::midturn_delivery::{MidturnCodec, MidturnSignal, Observed};
  use charliebot_store::run_records::RAW_LOG_NAME;
  use serde_json::json;
  use std::sync::{Arc, Mutex};

  use super::*;

  const WARNING: &str = "\n⚠ Your AI credits balance is too low to continue.\n";

  fn codec() -> AcpCodec {
    let session: SharedSession = Arc::new(Mutex::new(Some("session-1".to_string())));
    let mut codec = AcpCodec::with_dialect(session, Some(Box::new(AntigravityDialect)));
    codec
      .observe(&json!({"jsonrpc": "2.0", "id": SESSION_ID, "result": {"sessionId": "session-1"}}))
      .unwrap();
    codec
  }

  fn observe(codec: &mut AcpCodec, raw: &Value) -> Observed {
    codec.observe(raw).unwrap()
  }

  fn notification(update: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": "session/update",
      "params": {"sessionId": "session-1", "update": update}})
  }

  fn chunk(text: &str) -> Value {
    notification(json!({"sessionUpdate": "agent_message_chunk",
      "content": {"type": "text", "text": text}}))
  }

  fn warning_chunk() -> Value {
    chunk(WARNING)
  }

  fn tool_call(id: &str) -> Value {
    notification(json!({"sessionUpdate": "tool_call", "toolCallId": id, "name": "exec",
      "rawInput": {}}))
  }

  fn response(id: u64) -> Value {
    json!({"jsonrpc": "2.0", "result": {"stopReason": "end_turn",
      "usage": {"inputTokens": 10, "outputTokens": 5, "cachedReadTokens": 0,
        "cachedWriteTokens": 0, "thoughtTokens": 0, "totalTokens": 15}}, "id": id})
  }

  fn result_event(events: &[Value]) -> &Value {
    events.iter().find(|event| event["type"] == event_types::RESULT).expect("a result event")
  }

  #[test]
  fn the_credits_warning_chunk_fails_the_turn_at_its_start() {
    let mut codec = codec();
    codec.encode_prompt("Run the steps").unwrap();

    let warned = observe(&mut codec, &warning_chunk());
    assert_eq!(
      warned.events,
      vec![make_error_event("⚠ Your AI credits balance is too low to continue.")]
    );

    let ended = observe(&mut codec, &response(4));
    assert_eq!(ended.signals, vec![MidturnSignal::TurnEnded { succeeded: false }]);
    assert_eq!(result_event(&ended.events)[event_types::IS_ERROR], json!(true));
  }

  #[test]
  fn the_credits_warning_chunk_fails_the_turn_mid_turn() {
    let mut codec = codec();
    codec.encode_prompt("Run the steps").unwrap();
    observe(&mut codec, &chunk("Working on it, "));
    observe(&mut codec, &tool_call("call-1"));

    let warned = observe(&mut codec, &warning_chunk());
    assert_eq!(warned.events.len(), 1, "{:?}", warned.events);
    assert_eq!(warned.events[0]["type"], event_types::ERROR);
    assert_eq!(warned.events[0]["message"], "⚠ Your AI credits balance is too low to continue.");

    let ended = observe(&mut codec, &response(4));
    assert_eq!(ended.signals, vec![MidturnSignal::TurnEnded { succeeded: false }]);
    assert_eq!(result_event(&ended.events)[event_types::IS_ERROR], json!(true));
  }

  /// agy answers its prompts in order, so a warning streamed while a later message is queued is the running prompt's.
  #[test]
  fn the_credits_warning_fails_the_running_prompt_when_a_message_is_queued() {
    let mut codec = codec();
    codec.encode_prompt("Run the steps").unwrap();
    codec.encode_input("input-1", "also check the logs").unwrap().expect("the turn is open");

    observe(&mut codec, &warning_chunk());
    observe(&mut codec, &response(4));
    let ended = observe(&mut codec, &response(5));
    assert_eq!(ended.signals.last(), Some(&MidturnSignal::TurnEnded { succeeded: false }));
    assert_eq!(result_event(&ended.events)[event_types::IS_ERROR], json!(true));
  }

  #[test]
  fn prose_mentioning_the_credits_phrase_without_the_banner_stays_text() {
    let mut codec = codec();
    codec.encode_prompt("Run the steps").unwrap();

    observe(&mut codec, &chunk("the credits balance is too low, the docs say, "));
    let ended = observe(&mut codec, &response(4));
    assert_eq!(ended.signals, vec![MidturnSignal::TurnEnded { succeeded: true }]);
    assert!(
      ended.events.iter().all(|event| event["type"] != event_types::ERROR),
      "no error event: {:?}",
      ended.events
    );
    assert!(result_event(&ended.events).get(event_types::IS_ERROR).is_none());
  }

  #[test]
  fn a_warning_banner_without_a_refusal_stays_text() {
    let mut dialect = AntigravityDialect;
    let update = json!({"sessionUpdate": "agent_message_chunk",
      "content": {"type": "text", "text": "⚠ remember to water the plants"}});
    assert!(dialect.update(&update).is_none());
    // A non-message update kind is never claimed either.
    let tool = json!({"sessionUpdate": "tool_call", "toolCallId": "call-1"});
    assert!(dialect.update(&tool).is_none());
  }

  #[test]
  fn resume_replays_the_failed_turn_status() {
    let dir = tempfile::tempdir().unwrap();
    let session_answer =
      json!({"jsonrpc": "2.0", "id": SESSION_ID, "result": {"sessionId": "session-1"}});
    let before = format!("{session_answer}\n{}\n", warning_chunk());
    std::fs::write(dir.path().join(RAW_LOG_NAME), format!("{before}{}\n", response(4))).unwrap();

    let session: SharedSession = Arc::new(Mutex::new(Some("session-1".to_string())));
    let mut codec = AcpCodec::with_dialect(session, Some(Box::new(AntigravityDialect)));
    codec.resume(&["4".to_string()], dir.path(), before.len() as u64).unwrap();

    // The warning chunk replayed before the cursor marked prompt 4 failed; its response, still live,
    // ends the turn as a failure.
    let ended = codec.observe(&response(4)).unwrap();
    assert_eq!(ended.signals, vec![MidturnSignal::TurnEnded { succeeded: false }]);
    assert_eq!(result_event(&ended.events)[event_types::IS_ERROR], json!(true));
  }

  /// A codec rebuilt for a taken-over run holds no launch session: the raw log's `session/update` lines carry
  /// `params.sessionId`, which the codec holds for the prompts it writes.
  #[test]
  fn a_taken_over_codec_takes_a_mid_turn_message_on_the_session_its_log_names() {
    let dir = tempfile::tempdir().unwrap();
    let session_update = json!({"jsonrpc": "2.0", "method": "session/update",
      "params": {"sessionId": "agy-sess", "update": {"sessionUpdate": "agent_message_chunk",
        "content": {"type": "text", "text": "working"}}}});
    let load_answer = json!({"jsonrpc": "2.0", "id": SESSION_ID, "result": {"modes": {}}});
    let before = format!("{load_answer}\n{session_update}\n");
    std::fs::write(dir.path().join(RAW_LOG_NAME), &before).unwrap();

    let session: SharedSession = Arc::new(Mutex::new(None));
    let mut codec = AcpCodec::with_dialect(session, Some(Box::new(AntigravityDialect)));
    codec.resume(&["4".to_string()], dir.path(), before.len() as u64).unwrap();
    let written = codec.encode_input("m1", "also this").unwrap().expect("the turn takes input");
    let line: Value = serde_json::from_slice(&written.line).unwrap();
    assert_eq!(line["params"]["sessionId"], "agy-sess");
  }
}
