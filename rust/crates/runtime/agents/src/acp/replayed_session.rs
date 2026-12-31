//! The session of a codec rebuilt for a taken-over run, read from the output the run already logged.

use std::sync::Mutex;

use serde_json::Value;

/// Holds in `session`, while it holds none, the session the replayed output's `session/update` lines name as
/// `params.sessionId`. A codec rebuilt for a taken-over run has no launch session — the restarted server built the
/// backend without the resume id — and a `session/load` answer need not repeat the id, so the output's updates
/// stand for the session the codec's prompts go to.
pub(super) fn hold(session: &Mutex<Option<String>>, output: &[Value]) {
  let mut session = session.lock().expect("ACP session mutex is not poisoned");
  if session.is_some() {
    return;
  }
  let Some(session_id) = output
    .iter()
    .filter(|raw| raw.get("method").and_then(Value::as_str) == Some("session/update"))
    .find_map(|raw| raw.pointer("/params/sessionId").and_then(Value::as_str))
  else {
    return;
  };
  *session = Some(session_id.to_string());
}

#[cfg(test)]
mod tests {
  use std::sync::{Arc, Mutex};

  use charliebot_services::midturn_delivery::MidturnCodec;
  use charliebot_store::run_records::RAW_LOG_NAME;
  use serde_json::{Value, json};

  use super::super::codec::{AcpCodec, SESSION_ID, SharedSession};

  /// A codec rebuilt for a taken-over run holds no launch session, and a `session/load` answer names none: the
  /// raw log's `session/update` lines carry `params.sessionId`, which the codec holds for the prompts it writes.
  #[test]
  fn a_resumed_codec_holds_the_session_its_output_names() {
    let dir = tempfile::tempdir().unwrap();
    let before = [
      json!({"jsonrpc": "2.0", "id": SESSION_ID, "result": {"modes": {}}}),
      json!({"jsonrpc": "2.0", "method": "session/update",
        "params": {"sessionId": "session-1", "update": {"sessionUpdate": "agent_message_chunk",
          "content": {"type": "text", "text": "replayed history"}}}}),
    ]
    .iter()
    .map(|line| format!("{line}\n"))
    .collect::<String>();
    std::fs::write(dir.path().join(RAW_LOG_NAME), &before).unwrap();

    let session: SharedSession = Arc::new(Mutex::new(None));
    let mut codec = AcpCodec::new(session);
    codec.resume(&["4".to_string()], dir.path(), before.len() as u64).unwrap();
    let written = codec.encode_input("m1", "also this").unwrap().expect("the turn takes input");
    let line: Value = serde_json::from_slice(&written.line).unwrap();
    assert_eq!(line["params"]["sessionId"], "session-1");
  }
}
