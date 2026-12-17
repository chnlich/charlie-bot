//! The gemini stream-json translator. Assistant text accumulates until a non-delta message, or a tool, error or result
//! event, flushes it as one text event.

use crate::shared::ndjson::NdjsonEvents;
use anyhow::bail;
use charliebot_core::event_types;
use charliebot_core::logging::AGENTS_LOG_TARGET;
use charliebot_core::text_repr::{is_truthy, value_str};
use serde_json::{Map, Value, json};

use charliebot_agents::cli_base::{int_field, str_field};
use charliebot_agents::event_builders::{
  make_error_event, make_result_event, make_text_event, make_tool_result_event, make_tool_use_event,
};

/// One gemini stream's translator. It holds the assistant text that the stream has not flushed yet, and the last
/// message it flushed, which the result event carries as the run's final answer.
pub struct GeminiTranslator {
  text_buffer: String,
  last_message: String,
}

impl GeminiTranslator {
  /// A translator for one stream, with no text buffered yet.
  pub fn new() -> Self {
    Self { text_buffer: String::new(), last_message: String::new() }
  }

  /// A user message is dropped without a flush. An assistant message joins the buffer, and a message without `delta`
  /// flushes it. A system message only flushes the buffer, and any other role is an error.
  fn message(&mut self, event: &Map<String, Value>) -> anyhow::Result<Vec<Value>> {
    match str_field(event, "role", "")? {
      "user" => Ok(Vec::new()),
      "assistant" => {
        self.text_buffer.push_str(str_field(event, "content", "")?);
        if event.get("delta").is_some_and(is_truthy) {
          return Ok(Vec::new());
        }
        Ok(self.flush())
      }
      "system" => Ok(self.flush()),
      other => {
        bail!("gemini message role must be \"user\", \"assistant\" or \"system\", got {other:?}")
      }
    }
  }

  fn flush(&mut self) -> Vec<Value> {
    if self.text_buffer.is_empty() {
      return Vec::new();
    }
    let text = std::mem::take(&mut self.text_buffer);
    self.last_message.clone_from(&text);
    vec![make_text_event(&text)]
  }
}

/// The text of a failed tool call: the `message` of an object that carries one, else `value_str`'s rendering of the error.
fn error_message(error: &Value) -> anyhow::Result<String> {
  match error {
    Value::Object(fields) => match fields.get("message") {
      None => Ok(value_str(error)),
      Some(Value::String(message)) => Ok(message.clone()),
      Some(other) => bail!("gemini tool error message must be a string, got {other}"),
    },
    other => Ok(value_str(other)),
  }
}

impl NdjsonEvents for GeminiTranslator {
  const DRIVER: &'static str = "gemini";

  /// One stream-json event translated. A type this translator does not handle flushes the buffer.
  fn translate_object(&mut self, event: &Map<String, Value>) -> anyhow::Result<Vec<Value>> {
    match event.get("type").and_then(Value::as_str) {
      Some("init") => {
        let session_id = str_field(event, "session_id", "")?;
        Ok(vec![json!({"type": event_types::SESSION_ATTACHED, "session_id": session_id})])
      }
      Some("message") => self.message(event),
      Some("tool_use") => {
        let mut events = self.flush();
        let input = event.get("parameters").cloned().unwrap_or_else(|| json!({}));
        events.push(make_tool_use_event(str_field(event, event_types::TOOL_NAME, "")?, input));
        Ok(events)
      }
      Some("tool_result") => {
        let mut events = self.flush();
        let tool_id = str_field(event, "tool_id", "")?;
        match str_field(event, "status", "")? {
          "success" => {
            events.push(make_tool_result_event(tool_id, str_field(event, "output", "")?))
          }
          "error" => {
            let error = event.get("error").cloned().unwrap_or_else(|| json!({}));
            events.push(make_tool_result_event(tool_id, &error_message(&error)?));
          }
          // A pending tool call has no result yet, so it emits no event.
          "pending" => {}
          other => bail!(
            "gemini tool_result status must be \"success\", \"error\" or \"pending\", got {other:?}"
          ),
        }
        Ok(events)
      }
      Some("error") => {
        let mut events = self.flush();
        events.push(make_error_event(str_field(event, "message", "")?));
        Ok(events)
      }
      Some("result") => {
        let mut events = self.flush();
        let empty = Map::new();
        let stats = match event.get("stats") {
          None => &empty,
          Some(Value::Object(stats)) => stats,
          Some(other) => bail!("gemini result stats must be a JSON object, got {other}"),
        };
        let mut result = make_result_event(
          int_field(stats, "input_tokens")?,
          int_field(stats, "output_tokens")?,
          int_field(stats, "cached")?,
          0,
          json!(0),
          None,
        );
        // The stream's result carries no text, so the run's final answer is its last flushed assistant message.
        result["result"] = json!(self.last_message);
        events.push(result);
        Ok(events)
      }
      other => {
        tracing::debug!(target: AGENTS_LOG_TARGET, r#type = ?other, "gemini_event_unhandled");
        Ok(self.flush())
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn each_event_type_maps_to_the_translation() {
    let mut translator = GeminiTranslator::new();
    let mut translate = |event: Value| translator.translate_event(&event).unwrap();
    assert_eq!(
      translate(json!({"type": "init", "session_id": "sid"})),
      vec![json!({"type": "session_attached", "session_id": "sid"})]
    );
    assert!(translate(json!({"type": "message", "role": "user", "content": "ignored"})).is_empty());
    assert_eq!(
      translate(json!({"type": "message", "role": "assistant", "content": "hello"})),
      vec![
        json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "hello"}]}})
      ]
    );
    assert_eq!(
      translate(json!({"type": "tool_use", "tool_name": "Bash", "parameters": {"command": "pwd"}})),
      vec![json!({"type": "tool_use", "name": "Bash", "input": {"command": "pwd"}})]
    );
    assert_eq!(
      translate(
        json!({"type": "tool_result", "status": "success", "tool_id": "Bash", "output": "/tmp"})
      ),
      vec![json!({"type": "tool_result", "tool_name": "Bash", "content": "/tmp"})]
    );
    assert_eq!(
      translate(json!({"type": "error", "message": "boom"})),
      vec![json!({"type": "error", "message": "boom", "content": "boom"})]
    );
    assert_eq!(
      translate(
        json!({"type": "result", "stats": {"input_tokens": 10, "output_tokens": 5, "cached": 3}})
      ),
      vec![json!({
        "type": "result",
        "result": "hello",
        "usage": {
          "input_tokens": 10,
          "output_tokens": 5,
          "cache_read_input_tokens": 3,
          "cache_creation_input_tokens": 0
        },
        "total_cost_usd": 0
      })]
    );
  }

  #[test]
  fn delta_messages_join_the_buffer_until_a_flushing_event() {
    let mut translator = GeminiTranslator::new();
    assert!(
      translator
        .translate_event(
          &json!({"type": "message", "role": "assistant", "content": "Hel", "delta": true})
        )
        .unwrap()
        .is_empty()
    );
    let events = translator
      .translate_event(&json!({"type": "tool_use", "tool_name": "Read", "parameters": {}}))
      .unwrap();
    assert_eq!(
      events[0],
      json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "Hel"}]}})
    );
    assert_eq!(events[1]["name"], "Read");
  }

  #[test]
  fn a_tool_result_with_an_unknown_status_is_an_error() {
    let mut translator = GeminiTranslator::new();
    let error = translator
      .translate_event(&json!({"type": "tool_result", "status": "cancelled", "tool_id": "Bash"}))
      .unwrap_err();
    assert!(error.to_string().contains("cancelled"), "{error}");
  }

  #[test]
  fn a_message_with_an_unknown_role_is_an_error() {
    let mut translator = GeminiTranslator::new();
    let error = translator
      .translate_event(&json!({"type": "message", "role": "tool", "content": "ignored"}))
      .unwrap_err();
    assert!(error.to_string().contains("tool"), "{error}");
  }

  #[test]
  fn a_pending_tool_result_emits_no_event() {
    let mut translator = GeminiTranslator::new();
    let events = translator
      .translate_event(&json!({"type": "tool_result", "status": "pending", "tool_id": "Bash"}))
      .unwrap();
    assert!(events.is_empty());
  }

  #[test]
  fn a_system_message_flushes_the_buffer() {
    let mut translator = GeminiTranslator::new();
    translator
      .translate_event(
        &json!({"type": "message", "role": "assistant", "content": "Hel", "delta": true}),
      )
      .unwrap();
    let events = translator
      .translate_event(&json!({"type": "message", "role": "system", "content": "line"}))
      .unwrap();
    assert_eq!(
      events,
      vec![json!({"type": "assistant", "message": {"content": [{"type": "text", "text": "Hel"}]}})]
    );
  }

  #[test]
  fn a_failed_tool_without_a_message_reports_the_str_of_its_error() {
    let mut translator = GeminiTranslator::new();
    let events = translator
      .translate_event(
        &json!({"type": "tool_result", "status": "error", "tool_id": "Bash", "error": {"code": 7}}),
      )
      .unwrap();
    assert_eq!(
      events,
      vec![json!({"type": "tool_result", "tool_name": "Bash", "content": "{'code': 7}"})]
    );
  }
}
