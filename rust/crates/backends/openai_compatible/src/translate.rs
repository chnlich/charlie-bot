//! The proxy's translations: an Anthropic Messages request to an OpenAI chat completions request, an OpenAI answer
//! to an Anthropic message, and the OpenAI chat stream to Anthropic's events. Each keeps the golden fixture's
//! operation order, so a request raises the first failure it records.

use charliebot_core::event_types;
use charliebot_core::providers;
use charliebot_core::text_repr::{self, is_truthy, type_name};
use reqwest::Url;
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::value_ops::{
  COMPACT_ASCII_JSON, ValueResult, first_item, get, get_or_empty, iterate, iterate_member, loads_text, raised,
  require_dict, value_error,
};

/// One Anthropic stream event: its name, and the data object the SSE frame carries after `type`.
pub type Event = (&'static str, Value);

/// The rules an upstream's chat stream follows.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StreamRules {
  /// The Google Gemini endpoint's rules.
  Gemini,
  /// An OpenAI-compatible endpoint's rules.
  OpenAi,
}

/// The stream rules `api_base` uses: the Gemini rules for Google's Gemini endpoint, the OpenAI rules otherwise.
pub fn stream_rules(api_base: &str) -> Result<StreamRules, String> {
  let url = Url::parse(api_base).map_err(|error| error.to_string())?;
  Ok(if url.host_str() == Some(providers::GEMINI_HOST) { StreamRules::Gemini } else { StreamRules::OpenAi })
}

/// The OpenAI chat completions body for an Anthropic Messages request, with the model set to `upstream_model`.
pub fn anthropic_to_openai_chat_request(payload: &Value, upstream_model: &str) -> ValueResult<Value> {
  let messages = match get(payload, "messages")? {
    Some(Value::Array(messages)) => messages,
    _ => return value_error("messages must be a list"),
  };
  let mut system_parts = Vec::new();
  if let Some(system) = get(payload, "system")?.filter(|system| is_truthy(system)) {
    system_parts.push(blocks_to_text(system, "system")?);
  }
  let mut converted_messages = Vec::new();
  for raw in messages {
    let message = require_dict(raw, "message")?;
    match message.get("role").and_then(Value::as_str) {
      Some("system") => {
        let content = message.get("content").cloned().unwrap_or_else(|| json!(""));
        system_parts.push(blocks_to_text(&content, "system message")?);
      }
      Some("user") => converted_messages.extend(convert_user_message(message)?),
      Some("assistant") => converted_messages.push(convert_assistant_message(message)?),
      _ => return value_error(format!("unsupported message role: {}", value_str(message.get("role"), "None"))),
    }
  }
  if !system_parts.is_empty() {
    converted_messages.insert(0, json!({"role": "system", "content": system_parts.join("\n\n")}));
  }

  let stream = get(payload, "stream")?.is_some_and(is_truthy);
  let mut converted = Map::new();
  converted.insert("model".to_string(), json!(upstream_model));
  converted.insert("messages".to_string(), Value::Array(converted_messages));
  converted.insert("stream".to_string(), json!(stream));
  for (source, target) in
    [("max_tokens", "max_tokens"), ("temperature", "temperature"), ("top_p", "top_p"), ("stop_sequences", "stop")]
  {
    if let Some(value) = get(payload, source)?.filter(|value| !value.is_null()) {
      converted.insert(target.to_string(), value.clone());
    }
  }
  if let Some(tools) = get(payload, "tools")?.filter(|tools| !tools.is_null()) {
    converted.insert("tools".to_string(), Value::Array(convert_tools(tools)?));
  }
  if let Some(choice) = get(payload, "tool_choice")?.filter(|choice| !choice.is_null()) {
    let choice = require_dict(choice, "tool_choice")?;
    converted.insert("tool_choice".to_string(), convert_tool_choice(choice)?);
    if let Some(disable) = choice.get("disable_parallel_tool_use").filter(|disable| !disable.is_null()) {
      converted.insert("parallel_tool_calls".to_string(), json!(!is_truthy(disable)));
    }
  }
  if stream {
    converted.insert("stream_options".to_string(), json!({"include_usage": true}));
  }
  if get(payload, "top_k")?.is_some_and(|top_k| !top_k.is_null()) {
    return value_error("OpenAI-compatible proxy does not support Anthropic top_k");
  }
  Ok(Value::Object(converted))
}

/// The text of a member that may be absent: `missing` when it is absent, else the member's text.
fn value_str(value: Option<&Value>, missing: &str) -> String {
  value.map_or_else(|| missing.to_string(), text_repr::value_str)
}

/// The text of a string as it is, or of a list of text blocks. `label` names the content in an error.
fn blocks_to_text(content: &Value, label: &str) -> ValueResult<String> {
  match content {
    Value::String(text) => Ok(text.clone()),
    Value::Array(blocks) => {
      let mut text = String::new();
      for raw in blocks {
        let block = require_dict(raw, &format!("{label} block"))?;
        if block.get("type").and_then(Value::as_str) != Some("text") {
          return value_error(format!("unsupported {label} block type: {}", value_str(block.get("type"), "None")));
        }
        text.push_str(&value_str(block.get("text"), ""));
      }
      Ok(text)
    }
    _ => value_error(format!("{label} must be a string or content block list")),
  }
}

fn image_block_to_openai_part(block: &Map<String, Value>, label: &str) -> ValueResult<Value> {
  let source_value = block.get("source").cloned().unwrap_or(Value::Null);
  let source = require_dict(&source_value, &format!("{label} source"))?;
  if source.get("type").and_then(Value::as_str) != Some("base64") {
    return value_error(format!("unsupported {label} source type: {}", value_str(source.get("type"), "None")));
  }
  let media_type = source.get("media_type").filter(|media_type| is_truthy(media_type));
  let data = source.get("data").and_then(Value::as_str);
  let (Some(media_type), Some(data)) = (media_type, data) else {
    return value_error(format!("{label} source missing media_type or data"));
  };
  Ok(json!({
    "type": "image_url",
    "image_url": {"url": format!("data:{};base64,{data}", text_repr::value_str(media_type))},
  }))
}

fn tool_result_to_openai_content(content: &Value) -> ValueResult<(String, Vec<Value>)> {
  match content {
    Value::String(text) => Ok((text.clone(), Vec::new())),
    Value::Array(blocks) => {
      let mut text = String::new();
      let mut images = Vec::new();
      for raw in blocks {
        let block = require_dict(raw, "tool_result content block")?;
        match block.get("type").and_then(Value::as_str) {
          Some("text") => text.push_str(&value_str(block.get("text"), "")),
          Some("image") => images.push(image_block_to_openai_part(block, "tool_result image")?),
          _ => {
            return value_error(format!(
              "unsupported tool_result content block type: {}",
              value_str(block.get("type"), "None")
            ));
          }
        }
      }
      Ok((text, images))
    }
    _ => value_error("tool_result content must be a string or content block list"),
  }
}

fn flush_user_parts(converted: &mut Vec<Value>, parts: &mut Vec<Value>) {
  if !parts.is_empty() {
    let content = if parts.iter().all(|part| part["type"] == "text") {
      Value::String(parts.iter().map(|part| text_repr::value_str(&part["text"])).collect())
    } else {
      Value::Array(parts.clone())
    };
    converted.push(json!({"role": "user", "content": content}));
    parts.clear();
  }
}

/// The OpenAI chat messages for a user message: a string stays one message, and blocks split at each tool result.
fn convert_user_message(message: &Map<String, Value>) -> ValueResult<Vec<Value>> {
  let blocks = match message.get("content") {
    None => return Ok(vec![json!({"role": "user", "content": ""})]),
    Some(Value::String(text)) => return Ok(vec![json!({"role": "user", "content": text})]),
    Some(Value::Array(blocks)) => blocks,
    Some(_) => return value_error("user message content must be a string or content block list"),
  };
  let mut converted = Vec::new();
  let mut user_parts = Vec::new();
  let mut tool_result_images = Vec::new();
  for raw in blocks {
    let block = require_dict(raw, "user content block")?;
    match block.get("type").and_then(Value::as_str) {
      Some("text") => user_parts.push(json!({"type": "text", "text": value_str(block.get("text"), "")})),
      Some("image") => user_parts.push(image_block_to_openai_part(block, "user image")?),
      Some(event_types::TOOL_RESULT) => {
        flush_user_parts(&mut converted, &mut user_parts);
        let Some(tool_use_id) = block.get(event_types::TOOL_USE_ID).filter(|id| is_truthy(id)) else {
          return value_error("tool_result block missing tool_use_id");
        };
        let content = block.get("content").cloned().unwrap_or_else(|| json!(""));
        let (result_text, result_images) = tool_result_to_openai_content(&content)?;
        converted.push(json!({"role": "tool", "tool_call_id": tool_use_id, "content": result_text}));
        tool_result_images.extend(result_images);
      }
      _ => {
        return value_error(format!("unsupported user content block type: {}", value_str(block.get("type"), "None")));
      }
    }
  }
  flush_user_parts(&mut converted, &mut user_parts);
  if !tool_result_images.is_empty() {
    converted.push(json!({"role": "user", "content": tool_result_images}));
  }
  Ok(converted)
}

/// The OpenAI chat message for an assistant message: the text blocks join into `content`, which is null when a
/// block list has no text. A string content passes through unchanged, and an absent one becomes an empty string.
fn convert_assistant_message(message: &Map<String, Value>) -> ValueResult<Value> {
  let blocks = match message.get("content") {
    None => return Ok(json!({"role": "assistant", "content": ""})),
    Some(Value::String(text)) => return Ok(json!({"role": "assistant", "content": text})),
    Some(Value::Array(blocks)) => blocks,
    Some(_) => return value_error("assistant message content must be a string or content block list"),
  };
  let mut text = String::new();
  let mut tool_calls = Vec::new();
  for raw in blocks {
    let block = require_dict(raw, "assistant content block")?;
    match block.get("type").and_then(Value::as_str) {
      Some("text") => text.push_str(&value_str(block.get("text"), "")),
      Some(event_types::TOOL_USE) => {
        let id = block.get("id").filter(|id| is_truthy(id));
        let name = block.get("name").filter(|name| is_truthy(name));
        let (Some(id), Some(name)) = (id, name) else {
          return value_error("tool_use block missing id or name");
        };
        let input = block.get("input").cloned().unwrap_or_else(|| json!({}));
        let mut tool_call = json!({
          "id": id,
          "type": "function",
          "function": {"name": name, "arguments": text_repr::json_dumps(&input, &COMPACT_ASCII_JSON)},
        });
        if let Some(extra_content) = block.get("extra_content").filter(|extra_content| !extra_content.is_null()) {
          tool_call["extra_content"] = extra_content.clone();
        }
        tool_calls.push(tool_call);
      }
      _ => {
        return value_error(format!(
          "unsupported assistant content block type: {}",
          value_str(block.get("type"), "None")
        ));
      }
    }
  }
  let mut converted = Map::new();
  converted.insert("role".to_string(), json!("assistant"));
  converted.insert("content".to_string(), if text.is_empty() { Value::Null } else { Value::String(text) });
  if !tool_calls.is_empty() {
    converted.insert("tool_calls".to_string(), Value::Array(tool_calls));
  }
  Ok(Value::Object(converted))
}

/// The OpenAI function declarations for Anthropic tools: each custom tool becomes a function, and a built-in tool
/// type is refused.
fn convert_tools(tools: &Value) -> ValueResult<Vec<Value>> {
  let mut converted = Vec::new();
  for raw in iterate(tools)? {
    let tool = require_dict(&raw, "tool")?;
    if let Some(kind) = tool.get("type").filter(|kind| is_truthy(kind)) {
      return value_error(format!("unsupported Anthropic built-in tool type: {}", text_repr::value_str(kind)));
    }
    let name = tool.get("name").filter(|name| is_truthy(name));
    let input_schema = tool.get("input_schema").filter(|schema| !schema.is_null());
    let (Some(name), Some(input_schema)) = (name, input_schema) else {
      return value_error("tool missing name or input_schema");
    };
    converted.push(json!({
      "type": "function",
      "function": {
        "name": name,
        "description": tool.get("description").cloned().unwrap_or_else(|| json!("")),
        "parameters": input_schema.clone(),
      },
    }));
  }
  Ok(converted)
}

/// The OpenAI `tool_choice` for an Anthropic one: `auto`, `any` (required), `tool` (a named function) and `none`.
/// Any other type is an error.
fn convert_tool_choice(choice: &Map<String, Value>) -> ValueResult<Value> {
  match choice.get("type").and_then(Value::as_str) {
    Some("auto") => Ok(json!("auto")),
    Some("any") => Ok(json!("required")),
    Some("tool") => match choice.get("name").filter(|name| is_truthy(name)) {
      Some(name) => Ok(json!({"type": "function", "function": {"name": name}})),
      None => value_error("tool_choice type 'tool' missing name"),
    },
    Some("none") => Ok(json!("none")),
    _ => value_error(format!("unsupported tool_choice type: {}", value_str(choice.get("type"), "None"))),
  }
}

/// The Anthropic stop reason for an OpenAI `finish_reason`. Any other value passes through as it is.
fn stop_reason(finish_reason: Option<&Value>) -> Value {
  match finish_reason {
    None | Some(Value::Null) => json!("end_turn"),
    Some(Value::String(reason)) if reason == "tool_calls" => json!("tool_use"),
    Some(Value::String(reason)) if reason == "length" => json!("max_tokens"),
    Some(Value::String(reason)) if reason == "stop" => json!("end_turn"),
    Some(other) => other.clone(),
  }
}

/// The Anthropic usage for an OpenAI usage object: the prompt and completion counts, and zero cache counts. The
/// field names are the event usage fields that `charliebot_core::event_types` owns.
pub fn usage_from_openai(usage: Option<&Value>) -> ValueResult<Value> {
  let usage = usage.filter(|usage| is_truthy(usage)).cloned().unwrap_or_else(|| json!({}));
  Ok(json!({
    (event_types::USAGE_INPUT_TOKENS): get(&usage, "prompt_tokens")?.cloned().unwrap_or_else(|| json!(0)),
    (event_types::USAGE_OUTPUT_TOKENS): get(&usage, "completion_tokens")?.cloned().unwrap_or_else(|| json!(0)),
    (event_types::USAGE_CACHE_CREATION_INPUT_TOKENS): 0,
    (event_types::USAGE_CACHE_READ_INPUT_TOKENS): 0,
  }))
}

/// The id of a message the upstream did not name: `msg_` and a random UUID in simple (hex) form.
pub fn new_message_id() -> String {
  format!("msg_{}", Uuid::new_v4().simple())
}

/// The Anthropic message for a non-streaming OpenAI chat `response`, with `requested_model` as the model when the
/// response names none.
pub fn openai_chat_response_to_anthropic(response: &Value, requested_model: &str) -> ValueResult<Value> {
  let choices = match get(response, "choices")?.filter(|choices| is_truthy(choices)) {
    Some(choices) => choices,
    None => return value_error("OpenAI response missing choices"),
  };
  let choice = first_item(choices)?;
  let message = get_or_empty(&choice, "message")?;
  let mut content_blocks = Vec::new();
  if let Some(content) = get(&message, "content")?.filter(|content| is_truthy(content)) {
    content_blocks.push(json!({"type": "text", "text": content}));
  }
  for tool_call in iterate_member(get(&message, "tool_calls")?)? {
    let function = get_or_empty(&tool_call, "function")?;
    let tool_id = get(&tool_call, "id")?.filter(|id| is_truthy(id));
    let name = get(&function, "name")?.filter(|name| is_truthy(name));
    let (Some(tool_id), Some(name)) = (tool_id, name) else {
      return value_error("OpenAI tool_call missing id or function.name");
    };
    let arguments = get(&function, "arguments")?.filter(|arguments| is_truthy(arguments)).cloned();
    let input = match arguments.unwrap_or_else(|| json!("{}")) {
      Value::String(text) => loads_text(&text)?,
      other => {
        return raised(
          "TypeError",
          format!("the JSON object must be str, bytes or bytearray, not {}", type_name(&other)),
        );
      }
    };
    let mut tool_use = json!({"type": event_types::TOOL_USE, "id": tool_id, "name": name, "input": input});
    if let Some(extra_content) = get(&tool_call, "extra_content")?.filter(|extra_content| !extra_content.is_null()) {
      tool_use["extra_content"] = extra_content.clone();
    }
    content_blocks.push(tool_use);
  }

  let id = get(response, "id")?.filter(|id| is_truthy(id)).cloned().unwrap_or_else(|| json!(new_message_id()));
  let model =
    get(response, "model")?.filter(|model| is_truthy(model)).cloned().unwrap_or_else(|| json!(requested_model));
  let reason = stop_reason(get(&choice, "finish_reason")?);
  let usage = usage_from_openai(get(response, "usage")?)?;
  Ok(json!({
    "id": id,
    "type": "message",
    "role": "assistant",
    "model": model,
    "content": content_blocks,
    "stop_reason": reason,
    "stop_sequence": null,
    "usage": usage,
  }))
}

/// One tool call of the stream: the upstream call index, the Anthropic content block it fills, and the arguments
/// that arrived before that block opened.
struct StreamToolCall {
  call_index: Value,
  block_index: u64,
  id: Value,
  name: Value,
  extra_content: Option<Value>,
  pending_arguments: Vec<Value>,
  started: bool,
}

/// The stateful translation of the OpenAI chat stream's chunks into Anthropic's stream events.
pub struct OpenAiChatStream {
  message_id: String,
  model: String,
  rules: StreamRules,
  next_index: u64,
  text_index: Option<u64>,
  /// The open tool blocks in opening order, each with the call index the upstream gave it.
  tool_calls: Vec<StreamToolCall>,
  usage: Value,
  finish_reason: Option<Value>,
}

impl OpenAiChatStream {
  pub fn new(model: &str, rules: StreamRules) -> Self {
    Self {
      message_id: new_message_id(),
      model: model.to_string(),
      rules,
      next_index: 0,
      text_index: None,
      tool_calls: Vec::new(),
      usage: json!({}),
      finish_reason: None,
    }
  }

  pub fn start_events(&self) -> Vec<Event> {
    vec![(
      "message_start",
      json!({
        "message": {
          "id": self.message_id,
          "type": "message",
          "role": "assistant",
          "content": [],
          "model": self.model,
          "stop_reason": null,
          "stop_sequence": null,
          "usage": {
            (event_types::USAGE_INPUT_TOKENS): 0,
            (event_types::USAGE_OUTPUT_TOKENS): 0,
            (event_types::USAGE_CACHE_CREATION_INPUT_TOKENS): 0,
            (event_types::USAGE_CACHE_READ_INPUT_TOKENS): 0,
          },
        },
      }),
    )]
  }

  /// The Anthropic events one upstream chunk completes. The stream keeps the usage and finish reason that
  /// `finish_events` reports.
  pub fn events_for_chunk(&mut self, chunk: &Value) -> ValueResult<Vec<Event>> {
    let mut events = Vec::new();
    if let Some(usage) = get(chunk, "usage")?.filter(|usage| is_truthy(usage)) {
      self.usage = usage.clone();
    }
    for choice in iterate_member(get(chunk, "choices")?)? {
      let delta = get_or_empty(&choice, "delta")?;
      if let Some(content) = get(&delta, "content")?.filter(|content| is_truthy(content)).cloned() {
        let index = self.open_text_block(&mut events);
        events.push(("content_block_delta", json!({"index": index, "delta": {"type": "text_delta", "text": content}})));
      }
      for tool_call in iterate_member(get(&delta, "tool_calls")?)? {
        self.tool_delta(&tool_call, &mut events)?;
      }
      if let Some(reason) = get(&choice, "finish_reason")?.filter(|reason| is_truthy(reason)) {
        self.finish_reason = Some(reason.clone());
      }
    }
    Ok(events)
  }

  /// The events that close the stream: the open blocks, then the message's delta and its stop.
  pub fn finish_events(&mut self) -> ValueResult<Vec<Event>> {
    let mut events = Vec::new();
    self.close_text_block(&mut events);
    self.close_tool_blocks(&mut events);
    let usage = usage_from_openai(Some(&self.usage))?;
    events.push((
      "message_delta",
      json!({"delta": {"stop_reason": stop_reason(self.finish_reason.as_ref()), "stop_sequence": null}, "usage": usage}),
    ));
    events.push(("message_stop", json!({})));
    Ok(events)
  }

  fn take_index(&mut self) -> u64 {
    let index = self.next_index;
    self.next_index += 1;
    index
  }

  /// The index of the open text block, opening one and closing the tool blocks when none is open.
  fn open_text_block(&mut self, events: &mut Vec<Event>) -> u64 {
    if let Some(index) = self.text_index {
      return index;
    }
    self.close_tool_blocks(events);
    let index = self.take_index();
    self.text_index = Some(index);
    events.push(("content_block_start", json!({"index": index, "content_block": {"type": "text", "text": ""}})));
    index
  }

  fn close_text_block(&mut self, events: &mut Vec<Event>) {
    if let Some(index) = self.text_index.take() {
      events.push(("content_block_stop", json!({"index": index})));
    }
  }

  fn close_tool_blocks(&mut self, events: &mut Vec<Event>) {
    while !self.tool_calls.is_empty() {
      self.close_tool_block(0, events);
    }
  }

  fn start_tool_block(&mut self, position: usize, events: &mut Vec<Event>) {
    let (block_index, id, name, extra_content, pending_arguments) = {
      let call = &mut self.tool_calls[position];
      if call.started {
        return;
      }
      call.started = true;
      (
        call.block_index,
        call.id.clone(),
        call.name.clone(),
        call.extra_content.clone(),
        std::mem::take(&mut call.pending_arguments),
      )
    };
    let mut content_block = Map::new();
    content_block.insert("type".to_string(), json!(event_types::TOOL_USE));
    content_block.insert("id".to_string(), id);
    content_block.insert("name".to_string(), name);
    content_block.insert("input".to_string(), json!({}));
    if let Some(extra_content) = extra_content {
      content_block.insert("extra_content".to_string(), extra_content);
    }
    events.push(("content_block_start", json!({"index": block_index, "content_block": Value::Object(content_block)})));
    for arguments in pending_arguments {
      events.push((
        "content_block_delta",
        json!({"index": block_index, "delta": {"type": "input_json_delta", "partial_json": arguments}}),
      ));
    }
  }

  fn close_tool_block(&mut self, position: usize, events: &mut Vec<Event>) {
    self.start_tool_block(position, events);
    let call = self.tool_calls.remove(position);
    events.push(("content_block_stop", json!({"index": call.block_index})));
  }

  /// One streaming tool-call delta applied: the first delta registers the call. The call's block opens at once
  /// unless Gemini stream rules defer the opening until `extra_content` arrives. Earlier arguments stay buffered.
  fn tool_delta(&mut self, tool_call: &Value, events: &mut Vec<Event>) -> ValueResult<()> {
    let call_index = match get(tool_call, "index")? {
      None | Some(Value::Null) if self.rules == StreamRules::Gemini => json!(0),
      None | Some(Value::Null) => return value_error("streaming tool_call missing index"),
      Some(index) => index.clone(),
    };
    let function = get_or_empty(tool_call, "function")?;
    if matches!(call_index, Value::Array(_) | Value::Object(_)) {
      return raised("TypeError", format!("unhashable type: '{}'", type_name(&call_index)));
    }
    let tool_id = get(tool_call, "id")?.filter(|id| is_truthy(id)).cloned();
    let mut position = self.tool_calls.iter().position(|call| call.call_index == call_index);
    if let Some(current_position) = position
      && tool_id.as_ref().is_some_and(|tool_id| tool_id != &self.tool_calls[current_position].id)
    {
      self.close_tool_block(current_position, events);
      position = None;
    }
    let position = match position {
      Some(position) => position,
      None => {
        let name = get(&function, "name")?.filter(|name| is_truthy(name)).cloned();
        let (Some(tool_id), Some(name)) = (tool_id, name) else {
          return value_error("first streaming tool_call delta missing id or function.name");
        };
        self.close_text_block(events);
        let block_index = self.take_index();
        self.tool_calls.push(StreamToolCall {
          call_index: call_index.clone(),
          block_index,
          id: tool_id,
          name,
          extra_content: None,
          pending_arguments: Vec::new(),
          started: false,
        });
        self.tool_calls.len() - 1
      }
    };
    let extra_content = get(tool_call, "extra_content")?.filter(|extra_content| !extra_content.is_null()).cloned();
    if let Some(extra_content) = extra_content.as_ref() {
      let call = &mut self.tool_calls[position];
      if call.started && call.extra_content.as_ref() != Some(extra_content) {
        return value_error("streaming tool_call extra_content changed after its content block started");
      }
      call.extra_content = Some(extra_content.clone());
    }
    if extra_content.is_some() || self.rules == StreamRules::OpenAi {
      self.start_tool_block(position, events);
    }
    if let Some(arguments) = get(&function, "arguments")?.filter(|arguments| !arguments.is_null()) {
      let call = &mut self.tool_calls[position];
      if call.started {
        events.push((
          "content_block_delta",
          json!({
            "index": call.block_index,
            "delta": {"type": "input_json_delta", "partial_json": arguments},
          }),
        ));
      } else {
        call.pending_arguments.push(arguments.clone());
      }
    }
    Ok(())
  }
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;
  use crate::value_ops::Fault;

  fn request(payload: Value) -> ValueResult<Value> {
    anthropic_to_openai_chat_request(&payload, "upstream-model")
  }

  #[test]
  fn a_non_object_payload_raises_an_attribute_error() {
    assert_eq!(
      request(json!([1])).unwrap_err(),
      Fault::Raised { kind: "AttributeError", message: "'list' object has no attribute 'get'".to_string() }
    );
  }

  #[test]
  fn an_unhashable_call_index_is_a_type_error() {
    let mut stream = OpenAiChatStream::new("model", StreamRules::OpenAi);
    let chunk = json!({"choices": [{"delta": {"tool_calls": [{"index": [0], "id": "c", "function": {"name": "n"}}]}}]});
    assert_eq!(
      stream.events_for_chunk(&chunk).unwrap_err(),
      Fault::Raised { kind: "TypeError", message: "unhashable type: 'list'".to_string() }
    );
  }

  #[test]
  fn a_missing_message_role_names_none() {
    assert_eq!(
      request(json!({"messages": [{"content": "x"}]})).unwrap_err(),
      Fault::Value("unsupported message role: None".to_string())
    );
  }

  #[test]
  fn a_request_maps_text_tools_and_tool_results_to_openai() {
    let payload = json!({
      "model": "synthetic-provider/synthetic-vendor/Synthetic-Pro",
      "system": [{"type": "text", "text": "Use tools carefully."}],
      "messages": [
        {"role": "user", "content": "List files."},
        {"role": "assistant", "content": [
          {"type": "text", "text": "I will inspect the directory."},
          {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"cmd": "ls"}},
        ]},
        {"role": "user", "content": [
          {"type": "tool_result", "tool_use_id": "toolu_1", "content": [{"type": "text", "text": "README.md"}]},
          {"type": "text", "text": "Summarize."},
        ]},
      ],
      "max_tokens": 1024,
      "temperature": 0.1,
      "stop_sequences": ["</stop>"],
      "tools": [{
        "name": "Bash",
        "description": "Run a shell command",
        "input_schema": {"type": "object", "properties": {"cmd": {"type": "string"}}, "required": ["cmd"]},
      }],
      "tool_choice": {"type": "any", "disable_parallel_tool_use": true},
      "stream": true,
    });

    let converted = anthropic_to_openai_chat_request(&payload, "deepseek-ai/DeepSeek-V4-Pro").unwrap();

    assert_eq!(converted["model"], "deepseek-ai/DeepSeek-V4-Pro");
    assert_eq!(converted["stream"], true);
    assert_eq!(converted["stream_options"], json!({"include_usage": true}));
    assert_eq!(converted["max_tokens"], 1024);
    assert_eq!(converted["temperature"], 0.1);
    assert_eq!(converted["stop"], json!(["</stop>"]));
    assert_eq!(converted["tool_choice"], "required");
    assert_eq!(converted["parallel_tool_calls"], false);
    assert_eq!(
      converted["messages"],
      json!([
        {"role": "system", "content": "Use tools carefully."},
        {"role": "user", "content": "List files."},
        {
          "role": "assistant",
          "content": "I will inspect the directory.",
          "tool_calls": [{
            "id": "toolu_1",
            "type": "function",
            "function": {"name": "Bash", "arguments": "{\"cmd\":\"ls\"}"},
          }],
        },
        {"role": "tool", "tool_call_id": "toolu_1", "content": "README.md"},
        {"role": "user", "content": "Summarize."},
      ])
    );
    assert_eq!(
      converted["tools"],
      json!([{
        "type": "function",
        "function": {
          "name": "Bash",
          "description": "Run a shell command",
          "parameters": {"type": "object", "properties": {"cmd": {"type": "string"}}, "required": ["cmd"]},
        },
      }])
    );
  }

  #[test]
  fn the_stream_translator_emits_text_and_tool_events_with_the_stop_reason() {
    let mut stream = OpenAiChatStream::new("deepseek-v4-pro", StreamRules::OpenAi);
    let mut events = stream.start_events();
    events.extend(stream.events_for_chunk(&json!({"choices": [{"delta": {"content": "Checking"}}]})).unwrap());
    events.extend(
      stream
        .events_for_chunk(&json!({"choices": [{"delta": {"tool_calls": [{
          "index": 0,
          "id": "call_1",
          "type": "function",
          "function": {"name": "Bash", "arguments": "{\"cmd\""},
        }]}}]}))
        .unwrap(),
    );
    events.extend(
      stream
        .events_for_chunk(&json!({
          "choices": [{
            "delta": {"tool_calls": [{"index": 0, "function": {"arguments": ":\"pwd\"}"}}]},
            "finish_reason": "tool_calls",
          }],
          "usage": {"prompt_tokens": 8, "completion_tokens": 3},
        }))
        .unwrap(),
    );
    events.extend(stream.finish_events().unwrap());

    let names: Vec<&str> = events.iter().map(|(name, _)| *name).collect();
    assert_eq!(
      names,
      [
        "message_start",
        "content_block_start",
        "content_block_delta",
        "content_block_stop",
        "content_block_start",
        "content_block_delta",
        "content_block_delta",
        "content_block_stop",
        "message_delta",
        "message_stop",
      ]
    );
    assert_eq!(events[1].1["content_block"], json!({"type": "text", "text": ""}));
    assert_eq!(events[2].1["delta"], json!({"type": "text_delta", "text": "Checking"}));
    assert_eq!(events[4].1["content_block"], json!({"type": "tool_use", "id": "call_1", "name": "Bash", "input": {}}));
    assert_eq!(events[5].1["delta"], json!({"type": "input_json_delta", "partial_json": "{\"cmd\""}));
    assert_eq!(events[6].1["delta"], json!({"type": "input_json_delta", "partial_json": ":\"pwd\"}"}));
    assert_eq!(events[8].1["delta"]["stop_reason"], "tool_use");
    assert_eq!(events[8].1["usage"]["input_tokens"], 8);
    assert_eq!(events[8].1["usage"]["output_tokens"], 3);
  }

  #[test]
  fn test_stream_tool_call_without_index_is_rejected() {
    let mut stream = OpenAiChatStream::new("openai-model", StreamRules::OpenAi);
    let result = stream.events_for_chunk(&json!({
      "choices": [{"delta": {"tool_calls": [{"id": "call-1", "function": {"name": "Bash", "arguments": "{}"}}]}}],
    }));
    assert_eq!(result.unwrap_err(), Fault::Value("streaming tool_call missing index".to_string()));
  }

  #[test]
  fn test_stream_tool_call_without_index_uses_zero_for_idless_continuations() {
    let mut stream = OpenAiChatStream::new("gemini-model", StreamRules::Gemini);
    let mut events = Vec::new();
    let first = stream.events_for_chunk(&json!({
      "choices": [{"delta": {"tool_calls": [{"id": "call-1", "function": {"name": "Bash", "arguments": "{"}}]}}],
    }));
    assert!(first.is_ok(), "Gemini's index-less delta should be accepted: {first:?}");
    events.extend(first.unwrap());
    let continuation = stream.events_for_chunk(&json!({
      "choices": [{"delta": {"tool_calls": [{"function": {"arguments": "\"cmd\":\"pwd\"}"}}]}}],
    }));
    assert!(continuation.is_ok(), "an id-less delta should continue index 0: {continuation:?}");
    events.extend(continuation.unwrap());
    events.extend(stream.finish_events().unwrap());

    let tool_starts: Vec<Value> = events
      .iter()
      .filter(|(name, data)| *name == "content_block_start" && data["content_block"]["type"] == "tool_use")
      .map(|(_, data)| data["content_block"].clone())
      .collect();
    let arguments: Vec<Value> = events
      .iter()
      .filter(|(name, data)| *name == "content_block_delta" && data["delta"]["type"] == "input_json_delta")
      .map(|(_, data)| data["delta"]["partial_json"].clone())
      .collect();
    assert_eq!(tool_starts, vec![json!({"type": "tool_use", "id": "call-1", "name": "Bash", "input": {}})]);
    assert_eq!(arguments, vec![json!("{"), json!("\"cmd\":\"pwd\"}")]);
  }

  #[test]
  fn test_claude_code_request_shape_preserves_input_schema() {
    let payload = json!({
      "model": "gemini-model",
      "system": [{"type": "text", "text": "Use the available tools."}],
      "messages": [
        {"role": "user", "content": [
          {"type": "text", "text": "Attribution reminder."},
          {"type": "text", "text": "Run pwd with the Bash tool."},
        ]},
        {"role": "system", "content": [{"type": "text", "text": "# Environment\nPrimary working directory: /tmp/run"}]},
      ],
      "thinking": {"type": "adaptive"},
      "output_config": {"effort": "medium"},
      "tools": [{
        "name": "Bash",
        "description": "Run a shell command",
        "input_schema": {
          "$schema": "https://json-schema.org/draft/2020-12/schema",
          "type": "object",
          "additionalProperties": false,
          "properties": {
            "cmd": {"type": "string", "const": "pwd"},
            "count": {"type": "number", "exclusiveMinimum": 0},
            "choice": {"type": "string", "allOf": [{"type": "string"}]},
          },
          "required": ["cmd"],
        },
      }],
      "stream": true,
    });
    let converted = anthropic_to_openai_chat_request(&payload, "gemini-model");
    assert!(converted.is_ok(), "the Claude Code request should translate: {converted:?}");
    let converted = converted.unwrap();

    assert_eq!(
      converted["messages"][0],
      json!({
        "role": "system",
        "content": "Use the available tools.\n\n# Environment\nPrimary working directory: /tmp/run",
      })
    );
    assert_eq!(
      converted["messages"][1],
      json!({
        "role": "user",
        "content": "Attribution reminder.Run pwd with the Bash tool.",
      })
    );
    assert!(converted.get("thinking").is_none());
    assert!(converted.get("output_config").is_none());
    assert_eq!(converted["tools"][0]["function"]["parameters"], payload["tools"][0]["input_schema"]);
  }

  #[test]
  fn stream_rules_follow_the_google_gemini_host() {
    let gemini = format!("https://{}/v1beta/openai/", charliebot_core::providers::GEMINI_HOST);
    assert_eq!(stream_rules(&gemini).unwrap(), StreamRules::Gemini);
    assert_eq!(stream_rules("https://openai.example/v1").unwrap(), StreamRules::OpenAi);
  }

  #[test]
  fn test_stream_tool_signatures_round_trip_for_calls_sharing_an_index() {
    let mut stream = OpenAiChatStream::new("gemini-model", StreamRules::Gemini);
    let mut events = stream.start_events();
    events.extend(
      stream
        .events_for_chunk(&json!({
          "choices": [{"delta": {"tool_calls": [{
            "index": 0,
            "id": "call-a",
            "type": "function",
            "function": {"name": "Bash", "arguments": "{\"cmd\":"},
          }]}}],
        }))
        .unwrap(),
    );
    events.extend(
      stream
        .events_for_chunk(&json!({
          "choices": [{"delta": {"tool_calls": [
            {
              "index": 0,
              "extra_content": {"google": {"thought_signature": "SIG-A"}},
              "function": {"arguments": "\"pwd\"}"},
            },
            {
              "index": 0,
              "id": "call-b",
              "type": "function",
              "extra_content": {"google": {"thought_signature": "SIG-B"}},
              "function": {"name": "Read", "arguments": "{\"file_path\":\"image.png\"}"},
            },
          ]}}],
        }))
        .unwrap(),
    );
    events.extend(stream.finish_events().unwrap());

    let mut blocks: Vec<(u64, Value, String)> = Vec::new();
    for (name, data) in events {
      if name == "content_block_start" && data["content_block"]["type"] == "tool_use" {
        blocks.push((data["index"].as_u64().unwrap(), data["content_block"].clone(), String::new()));
      } else if name == "content_block_delta" && data["delta"]["type"] == "input_json_delta" {
        let block_index = data["index"].as_u64().unwrap();
        let (_, _, arguments) = blocks.iter_mut().find(|(index, _, _)| *index == block_index).unwrap();
        arguments.push_str(data["delta"]["partial_json"].as_str().unwrap());
      }
    }
    let ids: Vec<Value> = blocks.iter().map(|(_, block, _)| block["id"].clone()).collect();
    assert_eq!(ids, vec![json!("call-a"), json!("call-b")]);
    let tool_blocks: Vec<Value> = blocks
      .into_iter()
      .map(|(_, mut block, arguments)| {
        block["input"] = serde_json::from_str(&arguments).unwrap();
        block
      })
      .collect();
    let request = json!({"messages": [{"role": "assistant", "content": tool_blocks}]});
    let converted = anthropic_to_openai_chat_request(&request, "gemini-model").unwrap();
    let calls = &converted["messages"][0]["tool_calls"];
    assert_eq!(calls[0]["function"]["name"], "Bash");
    assert_eq!(calls[0]["function"]["arguments"], "{\"cmd\":\"pwd\"}");
    assert_eq!(calls[0]["extra_content"]["google"]["thought_signature"], "SIG-A");
    assert_eq!(calls[1]["function"]["name"], "Read");
    assert_eq!(calls[1]["function"]["arguments"], "{\"file_path\":\"image.png\"}");
    assert_eq!(calls[1]["extra_content"]["google"]["thought_signature"], "SIG-B");
  }

  #[test]
  fn test_non_stream_tool_signatures_round_trip_to_next_request() {
    let response = json!({
      "choices": [{"finish_reason": "tool_calls", "message": {"tool_calls": [{
        "id": "call-1",
        "type": "function",
        "function": {"name": "Bash", "arguments": "{\"cmd\":\"pwd\"}"},
        "extra_content": {"google": {"thought_signature": "SIG-1"}},
      }]}}],
    });
    let anthropic_response = openai_chat_response_to_anthropic(&response, "gemini-model").unwrap();
    let converted_request = request(json!({
      "messages": [{"role": "assistant", "content": anthropic_response["content"]}],
    }))
    .unwrap();
    assert_eq!(
      converted_request["messages"][0]["tool_calls"][0]["extra_content"],
      json!({"google": {"thought_signature": "SIG-1"}}),
    );
  }

  #[test]
  fn test_user_and_tool_result_images_convert_to_openai_image_url_parts() {
    let image_block = json!({
      "type": "image",
      "source": {"type": "base64", "media_type": "image/png", "data": "AQID"},
    });
    let image_part = json!({
      "type": "image_url",
      "image_url": {"url": "data:image/png;base64,AQID"},
    });
    let user_request = request(json!({
      "messages": [{"role": "user", "content": [
        {"type": "text", "text": "What is in this image?"},
        image_block.clone(),
      ]}],
    }));
    assert!(user_request.is_ok(), "user image should translate: {user_request:?}");
    assert_eq!(
      user_request.unwrap()["messages"][0]["content"],
      json!([
        {"type": "text", "text": "What is in this image?"},
        image_part.clone(),
      ])
    );

    let tool_result_request = request(json!({
      "messages": [{"role": "user", "content": [{
        "type": "tool_result",
        "tool_use_id": "call-1",
        "content": [{"type": "text", "text": "Image loaded."}, image_block],
      }]}],
    }));
    assert!(tool_result_request.is_ok(), "tool result image should translate: {tool_result_request:?}");
    let tool_result_request = tool_result_request.unwrap();
    assert_eq!(
      tool_result_request["messages"][0],
      json!({
        "role": "tool",
        "tool_call_id": "call-1",
        "content": "Image loaded.",
      })
    );
    assert_eq!(tool_result_request["messages"][1], json!({"role": "user", "content": [image_part]}));
  }

  #[test]
  fn test_gemini_stream_index_less_delta_with_signature_yields_one_tool_block() {
    let mut stream = OpenAiChatStream::new("gemini-model", StreamRules::Gemini);
    let result = stream.events_for_chunk(&json!({
      "choices": [{"delta": {"tool_calls": [{
        "extra_content": {"google": {"thought_signature": "EqMDCqAD..."}},
        "function": {
          "arguments": "{\"description\":\"Print working directory\",\"command\":\"pwd\"}",
          "name": "Bash",
        },
        "id": "call_371733",
        "type": "function",
      }]}}],
    }));
    assert!(result.is_ok(), "Gemini's index-less signed call should translate: {result:?}");
    let mut events = result.unwrap();
    events.extend(stream.finish_events().unwrap());
    let tool_starts: Vec<Value> = events
      .iter()
      .filter(|(name, data)| *name == "content_block_start" && data["content_block"]["type"] == "tool_use")
      .map(|(_, data)| data["content_block"].clone())
      .collect();
    let arguments: Vec<Value> = events
      .iter()
      .filter(|(name, data)| *name == "content_block_delta" && data["delta"]["type"] == "input_json_delta")
      .map(|(_, data)| data["delta"]["partial_json"].clone())
      .collect();
    assert_eq!(
      tool_starts,
      vec![json!({
        "type": "tool_use",
        "id": "call_371733",
        "name": "Bash",
        "input": {},
        "extra_content": {"google": {"thought_signature": "EqMDCqAD..."}},
      })]
    );
    assert_eq!(arguments, vec![json!("{\"description\":\"Print working directory\",\"command\":\"pwd\"}")]);
  }

  #[test]
  fn test_gemini_stream_two_index_less_calls_split_by_id() {
    let mut stream = OpenAiChatStream::new("gemini-model", StreamRules::Gemini);
    let chunks = [
      json!({"choices": [{"delta": {"tool_calls": [{
        "id": "call-a",
        "function": {"name": "Bash", "arguments": "{\"cmd\":"},
      }]}}]}),
      json!({"choices": [{"delta": {"tool_calls": [{"function": {"arguments": "\"pwd\"}"}}]}}]}),
      json!({"choices": [{"delta": {"tool_calls": [{
        "id": "call-b",
        "function": {"name": "Read", "arguments": "{\"file_path\":\"image.png\"}"},
      }]}}]}),
    ];
    let mut events = Vec::new();
    for chunk in chunks {
      let result = stream.events_for_chunk(&chunk);
      assert!(result.is_ok(), "Gemini's index-less tool delta should translate: {result:?}");
      events.extend(result.unwrap());
    }
    events.extend(stream.finish_events().unwrap());

    let tool_starts: Vec<Value> = events
      .iter()
      .filter(|(name, data)| *name == "content_block_start" && data["content_block"]["type"] == "tool_use")
      .map(|(_, data)| data["content_block"].clone())
      .collect();
    let arguments: Vec<Value> = events
      .iter()
      .filter(|(name, data)| *name == "content_block_delta" && data["delta"]["type"] == "input_json_delta")
      .map(|(_, data)| data["delta"]["partial_json"].clone())
      .collect();
    assert_eq!(
      tool_starts,
      vec![
        json!({"type": "tool_use", "id": "call-a", "name": "Bash", "input": {}}),
        json!({"type": "tool_use", "id": "call-b", "name": "Read", "input": {}}),
      ]
    );
    assert_eq!(arguments, vec![json!("{\"cmd\":"), json!("\"pwd\"}"), json!("{\"file_path\":\"image.png\"}")]);
  }
}
