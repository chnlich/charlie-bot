use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};

use anyhow::Context;
use charliebot_agents::event_builders;
use charliebot_core::event_types;
use charliebot_core::logging::AGENTS_LOG_TARGET;
use charliebot_core::text_repr::value_str;
use charliebot_services::backend::Translate;
use charliebot_services::usage::{
  SNAPSHOT_CACHE_READ_TOKENS, SNAPSHOT_CACHE_WRITE_TOKENS, SNAPSHOT_INPUT_TOKENS, SNAPSHOT_LIMIT,
  SNAPSHOT_MODEL, SNAPSHOT_OUTPUT_TOKENS, SNAPSHOT_REASONING_TOKENS, SNAPSHOT_TOKENS,
};

use serde_json::{Map, Value, json};

use crate::drivers::opencode::protocol::{
  self, error_text, object_or_empty, required_i64, required_string,
};

static UNHANDLED_TYPES: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

/// The event translator and usage accumulator for one turn.
pub struct OpenCodeTranslator {
  model: String,
  model_limit: Option<Map<String, Value>>,
  streamed_parts: HashSet<(String, i64)>,
  /// The text of each assistant message, its parts in order. The result event carries the last message's text.
  message_text: HashMap<String, String>,
  last_message_id: Option<String>,
  tool_names: HashMap<String, String>,
  usage_input: i64,
  usage_output: i64,
  usage_cache_read: i64,
  usage_cache_write: i64,
  usage_cost: f64,
  last_step_tokens: Option<Map<String, Value>>,
  pub model_request_started_ms: Option<i64>,
  terminal: Option<TurnTerminal>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TurnTerminal {
  Succeeded,
  Failed,
  Interrupted,
  RelayEnded,
}

impl OpenCodeTranslator {
  pub fn new(model: String) -> Self {
    Self::with_model_limit(model, None)
  }

  pub fn with_model_limit(model: String, model_limit: Option<Map<String, Value>>) -> Self {
    Self {
      model,
      model_limit,
      streamed_parts: HashSet::new(),
      message_text: HashMap::new(),
      last_message_id: None,
      tool_names: HashMap::new(),
      usage_input: 0,
      usage_output: 0,
      usage_cache_read: 0,
      usage_cache_write: 0,
      usage_cost: 0.0,
      last_step_tokens: None,
      model_request_started_ms: None,
      terminal: None,
    }
  }

  /// The translation of one opencode session event into zero or more CharlieBot events.
  /// The raw log is replayed from stored records during recovery, so a type that no arm names is logged and skipped.
  pub fn translate_event(&mut self, event: &Value) -> anyhow::Result<Vec<Value>> {
    let event_type = required_string(event, "type")?;
    let data = object_or_empty(event.get("data"))?;
    match event_type {
      protocol::EXECUTION_SUCCEEDED => {
        self.terminal = Some(TurnTerminal::Succeeded);
        Ok(vec![self.accumulated_result(self.model_limit.as_ref())])
      }
      protocol::EXECUTION_FAILED => {
        self.terminal = Some(TurnTerminal::Failed);
        Ok(vec![event_builders::make_error_event(&error_text(data.get("error")))])
      }
      protocol::EXECUTION_INTERRUPTED => {
        self.terminal = Some(TurnTerminal::Interrupted);
        let reason = data.get("reason").map(value_str).unwrap_or_else(|| "None".to_string());
        Ok(vec![event_builders::make_error_event(&format!(
          "OpenCode execution interrupted (reason: {reason})"
        ))])
      }
      protocol::RELAY_ENDED => {
        self.terminal = Some(TurnTerminal::RelayEnded);
        let reason = required_string(event, "reason")?;
        Ok(vec![event_builders::make_error_event(&format!("OpenCode backend failed: {reason}"))])
      }
      "session.step.started" => {
        if self.model_request_started_ms.is_none() {
          self.model_request_started_ms = Some(required_i64(data, "started")?);
        }
        Ok(Vec::new())
      }
      "session.text.delta" => {
        let message_id = required_string(data, "assistantMessageID")?.to_string();
        let delta = required_string(data, "delta")?;
        self.streamed_parts.insert((message_id.clone(), required_i64(data, "ordinal")?));
        self.message_text.entry(message_id.clone()).or_default().push_str(delta);
        self.last_message_id = Some(message_id);
        Ok(vec![event_builders::make_text_event(delta)])
      }
      "session.text.ended" => {
        let message_id = required_string(data, "assistantMessageID")?.to_string();
        let key = (message_id.clone(), required_i64(data, "ordinal")?);
        self.last_message_id = Some(message_id.clone());
        if self.streamed_parts.contains(&key) {
          return Ok(Vec::new());
        }
        let text = required_string(data, "text")?;
        self.message_text.entry(message_id).or_default().push_str(text);
        Ok(if text.is_empty() { Vec::new() } else { vec![event_builders::make_text_event(text)] })
      }
      "session.reasoning.delta" => {
        self.streamed_parts.insert((
          required_string(data, "assistantMessageID")?.to_string(),
          required_i64(data, "ordinal")?,
        ));
        Ok(vec![json!({"type": event_types::THINKING, "content": required_string(data, "delta")?})])
      }
      "session.reasoning.ended" => {
        let key = (
          required_string(data, "assistantMessageID")?.to_string(),
          required_i64(data, "ordinal")?,
        );
        if self.streamed_parts.contains(&key) {
          return Ok(Vec::new());
        }
        let text = required_string(data, "text")?;
        Ok(if text.is_empty() {
          Vec::new()
        } else {
          vec![json!({"type": event_types::THINKING, "content": text})]
        })
      }
      "session.tool.input.started" => {
        self.tool_names.insert(
          required_string(data, "id")?.to_string(),
          required_string(data, "name")?.to_string(),
        );
        Ok(Vec::new())
      }
      "session.tool.called" => {
        let id = required_string(data, "id")?;
        let name = self
          .tool_names
          .get(id)
          .context(format!("OpenCode tool call {id} arrived without a tool name"))?;
        Ok(vec![json!({
          "type": event_types::ASSISTANT,
          "message": {"content": [{
            "type": event_types::TOOL_USE,
            "name": name,
            "id": id,
            "input": data.get("input").context("OpenCode tool call has no input")?
          }]}
        })])
      }
      "session.tool.success" => {
        let id = required_string(data, "id")?;
        let parts = data
          .get("content")
          .and_then(Value::as_array)
          .context("OpenCode tool success has no content array")?;
        let mut content = Vec::new();
        for part in parts {
          if part.get("type").and_then(Value::as_str) == Some("text") {
            content.push(required_string(part, "text")?.to_string());
          } else {
            let mime = required_string(part, "mime")?;
            content.push(part.get("name").map(value_str).unwrap_or(mime.to_string()));
          }
        }
        Ok(vec![
          json!({"type": event_types::TOOL_RESULT, event_types::TOOL_USE_ID: id, "content": content.join("\n")}),
        ])
      }
      "session.tool.failed" => Ok(vec![json!({
        "type": event_types::TOOL_RESULT,
        event_types::TOOL_USE_ID: required_string(data, "id")?,
        "content": error_text(data.get("error"))
      })]),
      "session.step.ended" => {
        self.accumulate_usage(data)?;
        Ok(Vec::new())
      }
      "session.compaction.started" => {
        let pre_tokens = self
          .last_step_tokens
          .as_ref()
          .and_then(|tokens| tokens.get(SNAPSHOT_INPUT_TOKENS))
          .and_then(Value::as_i64);
        Ok(vec![event_builders::make_compact_boundary_event(
          required_string(data, "reason")?,
          pre_tokens,
        )])
      }
      "session.compaction.ended" => {
        self.accumulate_usage(data)?;
        Ok(Vec::new())
      }
      // permission.asked: reject_permission aborts the live run on this type before the translator reads it.
      "permission.asked" => Ok(Vec::new()),
      // The names below carry no CharlieBot event. Each has its own arm, so a type that no arm names reaches the
      // final arm.
      "permission.replied" => Ok(Vec::new()),
      "session.agent.selected" => Ok(Vec::new()),
      "session.archived" => Ok(Vec::new()),
      "session.compaction.delta" => Ok(Vec::new()),
      "session.compaction.failed" => Ok(Vec::new()),
      "session.created" => Ok(Vec::new()),
      "session.deleted" => Ok(Vec::new()),
      protocol::EXECUTION_STARTED => Ok(Vec::new()),
      "session.forked" => Ok(Vec::new()),
      "session.heartbeat" => Ok(Vec::new()),
      "session.inbox.cancelled" => Ok(Vec::new()),
      "session.inbox.delivered" => Ok(Vec::new()),
      "session.inbox.delivery.changed" => Ok(Vec::new()),
      "session.inbox.enqueued" => Ok(Vec::new()),
      "session.instructions.updated" => Ok(Vec::new()),
      "session.message.content.updated" => Ok(Vec::new()),
      "session.metadata.updated" => Ok(Vec::new()),
      "session.model.selected" => Ok(Vec::new()),
      "session.moved" => Ok(Vec::new()),
      "session.permissions" => Ok(Vec::new()),
      "session.permissions.updated" => Ok(Vec::new()),
      "session.reasoning.started" => Ok(Vec::new()),
      "session.renamed" => Ok(Vec::new()),
      "session.retry.scheduled" => Ok(Vec::new()),
      "session.revert.cleared" => Ok(Vec::new()),
      "session.revert.committed" => Ok(Vec::new()),
      "session.revert.staged" => Ok(Vec::new()),
      "session.shell.ended" => Ok(Vec::new()),
      "session.shell.started" => Ok(Vec::new()),
      "session.skill.activated" => Ok(Vec::new()),
      "session.step.failed" => Ok(Vec::new()),
      "session.step.first-token" => Ok(Vec::new()),
      "session.step.streamed" => Ok(Vec::new()),
      "session.synthetic" => Ok(Vec::new()),
      "session.text.started" => Ok(Vec::new()),
      "session.tool.input.delta" => Ok(Vec::new()),
      "session.tool.input.ended" => Ok(Vec::new()),
      "session.tool.progress" => Ok(Vec::new()),
      "session.unarchived" => Ok(Vec::new()),
      "session.usage.recorded" => Ok(Vec::new()),
      "session.usage.updated" => Ok(Vec::new()),
      "session.viewed" => Ok(Vec::new()),
      // The log names each unnamed type once per process, with the session it arrived on.
      _ => {
        let session_id = data.get("sessionID").map(value_str);
        let mut unhandled = UNHANDLED_TYPES
          .get_or_init(|| Mutex::new(HashSet::new()))
          .lock()
          .expect("opencode event registry is not poisoned");
        if unhandled.insert(event_type.to_string()) {
          tracing::error!(
            target: AGENTS_LOG_TARGET,
            event_type,
            session_id = ?session_id,
            "opencode_session_event_unhandled"
          );
        }
        Ok(Vec::new())
      }
    }
  }

  fn accumulate_usage(&mut self, data: &Map<String, Value>) -> anyhow::Result<()> {
    let tokens = data
      .get("tokens")
      .and_then(Value::as_object)
      .context("OpenCode usage event has no tokens object")?;
    let cache = tokens
      .get("cache")
      .and_then(Value::as_object)
      .context("OpenCode usage event has no cache object")?;
    let input = required_i64(tokens, "input")?;
    let output = required_i64(tokens, "output")?;
    let cache_read = required_i64(cache, "read")?;
    let cache_write = required_i64(cache, "write")?;
    let cost = data
      .get("cost")
      .and_then(Value::as_f64)
      .context("OpenCode usage event has no numeric cost")?;
    self.usage_input += input;
    self.usage_output += output;
    self.usage_cache_read += cache_read;
    self.usage_cache_write += cache_write;
    self.usage_cost += cost;
    self.last_step_tokens = Some(Map::from_iter([
      (SNAPSHOT_INPUT_TOKENS.to_string(), json!(input)),
      (SNAPSHOT_OUTPUT_TOKENS.to_string(), json!(output)),
      (SNAPSHOT_REASONING_TOKENS.to_string(), tokens.get("reasoning").cloned().unwrap_or(json!(0))),
      (SNAPSHOT_CACHE_READ_TOKENS.to_string(), json!(cache_read)),
      (SNAPSHOT_CACHE_WRITE_TOKENS.to_string(), json!(cache_write)),
    ]));
    Ok(())
  }

  pub(crate) fn accumulated_result(&self, model_limit: Option<&Map<String, Value>>) -> Value {
    let snapshot = self.last_step_tokens.as_ref().map(|tokens| {
      json!({
        (SNAPSHOT_MODEL): self.model,
        (SNAPSHOT_TOKENS): tokens,
        (SNAPSHOT_LIMIT): model_limit
      })
    });
    let mut result = event_builders::make_result_event(
      self.usage_input,
      self.usage_output,
      self.usage_cache_read,
      self.usage_cache_write,
      json!(self.usage_cost),
      snapshot,
    );
    // The run's final answer is the text of its last assistant message; null when the run had no text.
    result["result"] =
      json!(self.last_message_id.as_ref().and_then(|id| self.message_text.get(id)));
    result
  }

  pub(super) fn terminal_status(&self) -> Option<TurnTerminal> {
    self.terminal
  }
}

impl Translate for OpenCodeTranslator {
  fn translate(&mut self, raw: Value) -> anyhow::Result<Vec<Value>> {
    self.translate_event(&raw)
  }
}
