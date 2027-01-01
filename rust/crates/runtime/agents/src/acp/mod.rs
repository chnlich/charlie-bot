//! A generic client for the Agent Client Protocol (ACP): JSON-RPC 2.0 lines over the agent process's stdio.
//!
//! The client writes the handshake (`handshake`) and each live message as one `session/prompt` on the same session
//! (`codec::AcpCodec`), and it reads the agent's output lines into CharlieBot events and the runtime's neutral mid-turn
//! signals. It names no CLI: a backend passes the session it resumes and the model it selects.

pub mod codec;
pub mod handshake;
mod owed_initial;
mod recovery;
mod replayed_session;
mod request;
mod sentence;

use serde_json::{Value, json};

/// The `update` object of a `session/update` notification. None for any other message, and for a notification that
/// carries no update.
pub fn session_update(raw: &Value) -> Option<&Value> {
  if raw.get("method").and_then(Value::as_str) != Some("session/update") {
    return None;
  }
  raw.pointer("/params/update")
}

/// The input of a `tool_call` update: its `rawInput`, else its `args`, else an empty object.
pub fn tool_call_input(update: &Value) -> Value {
  let input =
    update.get("rawInput").or_else(|| update.get("args")).filter(|input| !input.is_null());
  input.cloned().unwrap_or_else(|| json!({}))
}

/// The `rawOutput.output` string of a `tool_call_update`, empty when the update carries none.
pub fn tool_call_raw_output(update: &Value) -> &str {
  update.pointer("/rawOutput/output").and_then(Value::as_str).unwrap_or_default()
}

/// Whether an ACP session response contains a usable advertised model catalog.
pub fn session_loaded_models(result: &Value) -> bool {
  result
    .pointer("/models/availableModels")
    .and_then(Value::as_array)
    .is_some_and(|models| !models.is_empty())
}

/// Whether an ACP response refused a model because its identifier was unknown.
pub fn is_unknown_model_error(error: &Value) -> bool {
  error.get("code").and_then(Value::as_i64) == Some(-32602)
    && error
      .get("message")
      .and_then(Value::as_str)
      .is_some_and(|message| message.contains("Unknown model ID"))
}

/// The temporary error for a model refusal while the startup model catalog is unavailable.
pub fn model_catalog_unavailable_message(error: &Value) -> String {
  let message = error
    .get("message")
    .and_then(Value::as_str)
    .map(str::to_string)
    .unwrap_or_else(|| error.to_string());
  format!("ACP service unavailable: the startup model catalog did not load; agent error: {message}")
}

#[cfg(test)]
mod tests {
  use super::{is_unknown_model_error, model_catalog_unavailable_message, session_loaded_models};
  use crate::temporary_unavailable::is_temporary_unavailable_error;
  use serde_json::json;

  #[test]
  fn catalog_helpers_identify_only_an_unknown_model_refusal() {
    assert!(session_loaded_models(
      &json!({"models": {"availableModels": [{"modelId": "gemini"}]}})
    ));
    assert!(!session_loaded_models(&json!({"models": {"availableModels": []}})));
    assert!(!session_loaded_models(&json!({"models": {"availableModels": "gemini"}})));

    let error = json!({"code": -32602, "message": "Unknown model ID: gemini"});
    assert!(is_unknown_model_error(&error));
    assert!(!is_unknown_model_error(&json!({"code": -32000, "message": "Unknown model ID"})));
    assert!(!is_unknown_model_error(&json!({"code": -32602, "message": "Invalid model"})));

    let message = model_catalog_unavailable_message(&error);
    assert!(message.contains("service unavailable"));
    assert!(message.contains("startup model catalog did not load"));
    assert!(message.contains("Unknown model ID: gemini"));
    assert!(is_temporary_unavailable_error(&message));
    assert!(!message.to_lowercase().contains("quota"));
    assert!(!message.to_lowercase().contains("authentication required"));
  }
}
