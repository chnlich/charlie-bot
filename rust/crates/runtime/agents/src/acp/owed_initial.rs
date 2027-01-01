//! The writes a taken-over run's agent never received: the session's setup request and the initial prompt.

use std::io::ErrorKind;
use std::path::Path;
use std::sync::Mutex;

use anyhow::Context;
use charliebot_services::midturn_delivery::OwedInitial;
use charliebot_store::run_records::MIDTURN_INITIAL_PROMPT_NAME;
use serde_json::Value;

use super::request::{SESSION_ID, SESSION_SETUP_ID, SessionSetup, setup_request_line};

/// What a codec holds of the owed writes.
#[derive(Default)]
pub(super) struct Owed {
  /// The session's setup request the driver names.
  pub(super) setup: Option<SessionSetup>,
  /// The writes found owed, sent on the next stdin attach.
  pub(super) pending: Option<OwedInitial>,
}

impl Owed {
  /// A restarted codec whose input log holds no writes learns what the agent never received. The log records every
  /// codec write before it happens, so an empty log means the initial prompt was never sent; the session's setup went
  /// unanswered when the output holds no answer to it. The prompt file the launch kept lets the delivery state write
  /// both again on the next attach.
  pub(super) fn find(
    &mut self,
    transport_dir: &Path,
    output: &[Value],
    session: &Mutex<Option<String>>,
  ) -> anyhow::Result<()> {
    {
      let mut held = session.lock().expect("ACP session mutex is not poisoned");
      if held.is_none() {
        // A `session/new` answer names the session even when no `session/update` line ever arrived.
        *held = output
          .iter()
          .find(|raw| raw.get("id").and_then(Value::as_u64) == Some(SESSION_ID))
          .and_then(|raw| raw.pointer("/result/sessionId").and_then(Value::as_str))
          .map(str::to_string);
      }
      if held.is_none() {
        return Ok(());
      }
    }
    let path = transport_dir.join(MIDTURN_INITIAL_PROMPT_NAME);
    let prompt = match std::fs::read_to_string(&path) {
      Ok(prompt) => prompt,
      Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
      Err(error) => {
        return Err(error)
          .with_context(|| format!("reading the initial prompt record {}", path.display()));
      }
    };
    let setup_answered = output.iter().any(|raw| {
      raw.get("id").and_then(Value::as_u64) == Some(SESSION_SETUP_ID) && raw.get("method").is_none()
    });
    let setup = match (&self.setup, setup_answered) {
      (Some(setup), false) => {
        let session = session.lock().expect("ACP session mutex is not poisoned");
        let session_id = session.as_deref().expect("the session was checked above");
        Some(setup_request_line(setup, session_id, SESSION_SETUP_ID))
      }
      _ => None,
    };
    self.pending = Some(OwedInitial { setup, prompt });
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use std::sync::{Arc, Mutex};

  use charliebot_core::event_types;
  use charliebot_services::midturn_delivery::MidturnCodec;
  use charliebot_store::run_records::{MIDTURN_INITIAL_PROMPT_NAME, RAW_LOG_NAME};
  use serde_json::{Value, json};

  use super::super::codec::{AcpCodec, SESSION_SETUP_ID, SharedSession};
  use super::super::handshake::SessionSetup;

  /// A run directory whose raw log holds `lines` and whose initial-prompt record holds `prompt`, when given.
  fn owed_dir(lines: &[&str], prompt: Option<&str>) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let raw = lines.iter().map(|line| format!("{line}\n")).collect::<String>();
    std::fs::write(dir.path().join(RAW_LOG_NAME), raw).unwrap();
    if let Some(prompt) = prompt {
      std::fs::write(dir.path().join(MIDTURN_INITIAL_PROMPT_NAME), prompt).unwrap();
    }
    dir
  }

  fn owed_codec(session: SharedSession) -> AcpCodec {
    let mut codec = AcpCodec::new(session);
    codec.set_session_setup(SessionSetup::SetConfigOption {
      config_id: "mode".to_string(),
      value: json!("bypass"),
    });
    codec
  }

  #[test]
  fn a_restart_with_an_empty_input_log_owes_the_setup_and_the_prompt() {
    let dir = owed_dir(
      &[
        r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#,
        r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"session-1"}}"#,
        r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"session-1","update":{"sessionUpdate":"config_option_update"}}}"#,
      ],
      Some("the framed prompt"),
    );
    let session: SharedSession = Arc::new(Mutex::new(None));
    let mut codec = owed_codec(session);
    codec.resume(&[], dir.path(), 0).unwrap();

    let owed = codec.take_owed_initial().expect("the agent never got the prompt");
    assert_eq!(owed.prompt, "the framed prompt");
    let setup: Value =
      serde_json::from_slice(&owed.setup.expect("the setup went unanswered")).unwrap();
    assert_eq!(setup["id"], SESSION_SETUP_ID);
    assert_eq!(setup["method"], "session/set_config_option");
    assert_eq!(setup["params"]["sessionId"], "session-1");
    assert_eq!(setup["params"]["configId"], "mode");
    assert_eq!(setup["params"]["value"], "bypass");
    assert!(codec.take_owed_initial().is_none(), "the owed writes are taken once");
  }

  #[test]
  fn the_resent_prompts_output_is_heard_after_the_handshake_was_already_read() {
    let dir = owed_dir(
      &[r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"session-1"}}"#],
      Some("the framed prompt"),
    );
    let cursor = std::fs::metadata(dir.path().join(RAW_LOG_NAME)).unwrap().len();
    let mut codec = owed_codec(Arc::new(Mutex::new(None)));
    codec.resume(&[], dir.path(), cursor).unwrap();
    let prompt = codec.take_owed_initial().unwrap().prompt;
    codec.encode_prompt(&prompt).unwrap();
    let chunk = json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "session-1",
      "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Done."}}}});
    codec.observe(&chunk).unwrap();
    let answer = json!({"jsonrpc": "2.0", "id": 4, "result": {"stopReason": "end_turn"}});
    let ended = codec.observe(&answer).unwrap();
    let result = ended.events.iter().find(|event| event["type"] == event_types::RESULT).unwrap();
    assert_eq!(result["result"], "Done.");
  }

  #[test]
  fn a_restart_owes_only_the_prompt_when_the_setup_was_answered() {
    for answer in [
      r#"{"jsonrpc":"2.0","id":3,"result":{"configOptions":[]}}"#,
      r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32602,"message":"refused"}}"#,
    ] {
      let dir = owed_dir(
        &[
          r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}"#,
          r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"session-1"}}"#,
          answer,
        ],
        Some("the framed prompt"),
      );
      let session: SharedSession = Arc::new(Mutex::new(None));
      let mut codec = owed_codec(session);
      codec.resume(&[], dir.path(), 0).unwrap();
      let owed = codec.take_owed_initial().expect("the prompt is still owed");
      assert!(owed.setup.is_none(), "{answer}");
      assert_eq!(owed.prompt, "the framed prompt");
    }
  }

  #[test]
  fn a_restart_that_cannot_name_the_session_owes_nothing() {
    let dir = owed_dir(&[], Some("the framed prompt"));
    let session: SharedSession = Arc::new(Mutex::new(None));
    let mut codec = owed_codec(session);
    codec.resume(&[], dir.path(), 0).unwrap();
    assert!(codec.take_owed_initial().is_none());
  }

  #[test]
  fn a_restart_with_a_logged_prompt_owes_nothing() {
    let dir = owed_dir(&[r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"session-1"}}"#], None);
    let session: SharedSession = Arc::new(Mutex::new(Some("session-1".to_string())));
    let mut codec = owed_codec(session);
    codec.resume(&["4".to_string()], dir.path(), 0).unwrap();
    assert!(codec.take_owed_initial().is_none());
  }

  #[test]
  fn a_resumed_session_owes_the_prompt_from_its_recorded_id() {
    let dir = owed_dir(&[], Some("the framed prompt"));
    let session: SharedSession = Arc::new(Mutex::new(Some("session-9".to_string())));
    let mut codec = owed_codec(session);
    codec.resume(&[], dir.path(), 0).unwrap();
    let owed = codec.take_owed_initial().expect("the agent never got the prompt");
    let setup: Value = serde_json::from_slice(&owed.setup.unwrap()).unwrap();
    assert_eq!(setup["params"]["sessionId"], "session-9");
  }
}
