//! The JSON-RPC request lines that both the handshake and the codec write.

use serde_json::{Value, json};

/// The request id of `initialize`, the first line the handshake writes.
pub const INITIALIZE_ID: u64 = 1;
/// The request id of `session/load` or `session/new`.
pub const SESSION_ID: u64 = 2;
/// The request id of the session's setup request (`session/set_model` or an agent-specific option), written when the
/// handshake selects it.
pub const SESSION_SETUP_ID: u64 = 3;

/// One JSON-RPC line, newline terminated.
pub fn line_bytes(value: &Value) -> Vec<u8> {
  let mut line = value.to_string().into_bytes();
  line.push(b'\n');
  line
}

/// The request the handshake writes after the session answers, when the session needs one set up.
pub enum SessionSetup {
  /// `session/set_model` with `modelId`, for an agent that selects its model per session.
  SetModel { model: String },
  /// `session/set_config_option` with `configId` and `value`, for an agent that exposes session options instead.
  SetConfigOption { config_id: String, value: Value },
}

impl SessionSetup {
  /// The request's method and params, once the session id is known.
  pub(super) fn request(&self, session_id: &str) -> (&'static str, Value) {
    match self {
      Self::SetModel { model } => {
        ("session/set_model", json!({"sessionId": session_id, "modelId": model}))
      }
      Self::SetConfigOption { config_id, value } => (
        "session/set_config_option",
        json!({"sessionId": session_id, "configId": config_id, "value": value}),
      ),
    }
  }
}

/// The encoded request line of one JSON-RPC request.
pub(super) fn request_line(id: u64, method: &str, params: Value) -> Vec<u8> {
  line_bytes(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
}

/// The encoded setup request for `session_id` at request id `id`: the same line `run` writes, for a codec that must
/// send the setup again when a restart finds its answer never came.
pub fn setup_request_line(setup: &SessionSetup, session_id: &str, id: u64) -> Vec<u8> {
  let (method, params) = setup.request(session_id);
  request_line(id, method, params)
}
