//! The usage of each request in a gateway-routed Claude Code run.
//!
//! The gateway reports zero usage on every `assistant` event, and Claude Code writes the real usage of a request only
//! into the `message_delta` stream event that closes it. That event follows the request's `assistant` events. The
//! command asks for the stream events with [`INCLUDE_PARTIAL_MESSAGES_FLAG`]. This translator holds each main-chain
//! `assistant` event that reads no prompt tokens until its request's `message_delta` arrives, fills its usage from
//! that event, and passes it on. The stream events themselves are dropped, so the chat events keep their shape, and
//! the fold reads the last request's usage as it does for the Claude backends.

use anyhow::Context;
use charliebot_core::event_types::{
  ASSISTANT, MESSAGE_USAGE_POINTER, PARENT_TOOL_USE_ID, RESULT, USAGE_CACHE_CREATION_INPUT_TOKENS,
  USAGE_CACHE_READ_INPUT_TOKENS, USAGE_INPUT_TOKENS,
};
use charliebot_services::backend::Translate;
use serde_json::{Map, Value};

/// The command flag that makes Claude Code write its stream events, which carry each request's `message_delta` usage.
pub const INCLUDE_PARTIAL_MESSAGES_FLAG: &str = "--include-partial-messages";

/// The usage fields that count a request's prompt, the same fields the usage fold reads for its context size.
const PROMPT_USAGE_FIELDS: [&str; 3] =
  [USAGE_INPUT_TOKENS, USAGE_CACHE_CREATION_INPUT_TOKENS, USAGE_CACHE_READ_INPUT_TOKENS];

/// The translator of a gateway run. It wraps the run's own translator and fills the usage of each request.
pub struct RequestUsageTranslate {
  inner: Box<dyn Translate>,
  /// The usage of the request in flight: its `message_start` usage, overlaid with each `message_delta` usage.
  request_usage: Map<String, Value>,
  /// The main-chain `assistant` events of the request in flight that read no prompt tokens, in arrival order.
  held: Vec<Value>,
}

impl RequestUsageTranslate {
  pub fn new(inner: Box<dyn Translate>) -> Self {
    Self { inner, request_usage: Map::new(), held: Vec::new() }
  }

  /// Passes the held events on unfilled, for a request that ends without a `message_delta` reading.
  fn release(&mut self) -> anyhow::Result<Vec<Value>> {
    let mut out = Vec::new();
    for event in std::mem::take(&mut self.held) {
      out.extend(self.inner.translate(event)?);
    }
    Ok(out)
  }

  fn stream_event(&mut self, raw: &Value) -> anyhow::Result<Vec<Value>> {
    if !is_main_chain(raw) {
      return Ok(Vec::new());
    }
    let event = raw.get("event").context("stream_event carries no event")?;
    match event.get("type").and_then(Value::as_str) {
      Some("message_start") => {
        let out = self.release()?;
        self.request_usage = event
          .pointer(MESSAGE_USAGE_POINTER)
          .and_then(Value::as_object)
          .cloned()
          .unwrap_or_default();
        Ok(out)
      }
      Some("message_delta") => {
        if let Some(delta) = event.get("usage").and_then(Value::as_object) {
          for (key, value) in delta.iter().filter(|(_, value)| !value.is_null()) {
            self.request_usage.insert(key.clone(), value.clone());
          }
        }
        let usage = Value::Object(self.request_usage.clone());
        let mut out = Vec::new();
        for mut held in std::mem::take(&mut self.held) {
          held["message"]["usage"] = usage.clone();
          out.extend(self.inner.translate(held)?);
        }
        Ok(out)
      }
      _ => Ok(Vec::new()),
    }
  }
}

impl Translate for RequestUsageTranslate {
  fn translate(&mut self, raw: Value) -> anyhow::Result<Vec<Value>> {
    match raw.get("type").and_then(Value::as_str) {
      Some("stream_event") => self.stream_event(&raw),
      Some(ASSISTANT) if is_main_chain(&raw) && reads_no_prompt(&raw) => {
        self.held.push(raw);
        Ok(Vec::new())
      }
      Some(RESULT) => {
        let mut out = self.release()?;
        out.extend(self.inner.translate(raw)?);
        Ok(out)
      }
      _ => self.inner.translate(raw),
    }
  }
}

/// Whether the event belongs to the main conversation, not to a subagent's.
fn is_main_chain(raw: &Value) -> bool {
  raw.get(PARENT_TOOL_USE_ID).is_none_or(Value::is_null)
}

/// Whether an `assistant` event carries a message that reads no prompt tokens, so its request needs a reading.
fn reads_no_prompt(raw: &Value) -> bool {
  raw.get("message").is_some_and(Value::is_object)
    && prompt_tokens(raw.pointer(MESSAGE_USAGE_POINTER)) == 0
}

fn prompt_tokens(usage: Option<&Value>) -> u64 {
  PROMPT_USAGE_FIELDS.iter().filter_map(|field| usage?.get(*field)?.as_u64()).sum()
}
