use charliebot_core::config::{BackendsConfig, LabelStyle};
use charliebot_core::continued_text::continues_text;
use charliebot_core::event_types::{self, EventFields};
use charliebot_core::int_text;
use charliebot_core::model_id;
use charliebot_core::text_repr::is_truthy;
use serde_json::{Value, json};

use crate::arrival_role::assign_sender_role;
use crate::chat_event_type::{ChatEventType, SystemSubtype, UnnamedPass};
use crate::event_text::event_str;
use crate::hooks::{EventRenderers, RuntimeEventHooks};
use crate::input_receipts::{self, HeldInputs};
use crate::listener_render::render_listener;
use crate::message_events::{self, Feed};
use crate::metadata::{
  BASE_BRANCH_FIELD, OBSERVATION_BRANCH_NAME, OBSERVATION_EVENTS_REF, OBSERVATION_RAW_LOG_REF,
  OBSERVATION_RESULT_REF, PARENT_SESSION_ID, REPO_PATH_FIELD, TASK_STATE,
};
use crate::run_display_state::RunDisplayState;
use crate::run_text::{assistant_row_text, extract_message_field};
use crate::streaming::{APPEND, LENGTH, THINKING_APPEND, THINKING_LENGTH};
use crate::tool_rows::{SubagentStatus, ToolRow, ToolRows, Usage, tool_preview};
use crate::undelivered::OpenTurn;
use crate::{StoreError, StoreResult};

pub use crate::run_text::run_last_assistant_text;
pub use crate::tool_rows::TOOL_PREVIEW_CHARS;
pub use quota_failover::is_model_switch;

mod answer;
mod continued;
mod deferred;
mod quota_failover;

/// The absolute event index an event carries in its `event_index` field, when a store read stamped one.
fn stamped_event_index<E: EventFields>(event: &E) -> Option<usize> {
  event
    .field(event_types::EVENT_INDEX)
    .and_then(EventFields::as_u64_field)
    .map(|index| index as usize)
}

// The kind of a handler result row, derived from the stored event at each read. The web draws the
// row's check or cross from it, so the content carries only the task and the message.
const HANDLER_OK_KIND: &str = "handler_ok";
const HANDLER_ERROR_KIND: &str = "handler_error";

/// Convert raw chat events into committed message and in-progress stream frames.
///
/// A `message_update` frame carries a committed message again, with the same id. A subagent event that arrives
/// after the commit changes that message's rows, so its consumers replace the message rather than append it.
pub struct MessageAggregator {
  event_index_offset: usize,
  processed: usize,
  assistant_buf: String,
  thinking_buf: String,
  last_assistant_timestamp: Option<Value>,
  last_event_index: usize,
  last_event_id: Option<String>,
  /// The last committed message that holds assistant text, which a continued row joins.
  text_message: Option<Value>,
  /// The `result` text of the answer the open draft closes: the next commit marks its message with it, so a reader
  /// can tell which assistant text ended an answer when one turn holds several.
  answer_mark: Option<String>,
  tool_rows: ToolRows,
  emit_stream_deltas: bool,
  omit_streamed_content: bool,
  /// The global index of the event being fed, which a stream frame carries so a page can place it in the replay.
  current_index: usize,
  /// What earlier stream frames carried: the assistant text's byte length, and the thinking text itself, which
  /// an assistant event may replace rather than extend. The UTF-16 lengths are the draft's lengths at that point.
  streamed_text_bytes: usize,
  streamed_text_utf16: usize,
  streamed_thinking: String,
  streamed_thinking_utf16: usize,
  /// The draft tool rows of the previous stream frame, so a frame repeats them only when they changed.
  streamed_tools: Option<Value>,
  event_renderers: EventRenderers,
  /// The pools the delegation message's member is checked against; see `render_builtin`.
  backends: BackendsConfig,
  /// The user messages that no turn has received yet, which a delivery row may still receive.
  held_inputs: HeldInputs,
  /// The attached-run interval the feed is reading, with the arrivals and deliveries it holds for its end.
  open_turn: OpenTurn,
}

impl MessageAggregator {
  /// Build an aggregator with a global index offset, a stream-delta policy and the configured backends.
  pub fn new(
    event_index_offset: usize,
    emit_stream_deltas: bool,
    backends: BackendsConfig,
  ) -> Self {
    Self::with_renderers(
      event_index_offset,
      emit_stream_deltas,
      EventRenderers::default(),
      backends,
    )
  }

  /// Build an aggregator with feature renderers supplied by the store.
  pub fn with_renderers(
    event_index_offset: usize,
    emit_stream_deltas: bool,
    event_renderers: EventRenderers,
    backends: BackendsConfig,
  ) -> Self {
    Self {
      event_index_offset,
      processed: 0,
      assistant_buf: String::new(),
      thinking_buf: String::new(),
      last_assistant_timestamp: None,
      last_event_index: 0,
      last_event_id: None,
      text_message: None,
      answer_mark: None,
      tool_rows: ToolRows::default(),
      emit_stream_deltas,
      omit_streamed_content: false,
      current_index: 0,
      streamed_text_bytes: 0,
      streamed_text_utf16: 0,
      streamed_thinking: String::new(),
      streamed_thinking_utf16: 0,
      streamed_tools: None,
      event_renderers,
      backends,
      held_inputs: HeldInputs::default(),
      open_turn: OpenTurn::default(),
    }
  }

  /// Process one persisted event and return its message or stream frames. An event stamped with `event_index` feeds at
  /// that absolute index; an unstamped one takes the fed position.
  pub fn feed<E: EventFields>(&mut self, event: &E) -> StoreResult<Vec<Value>> {
    let index = stamped_event_index(event).unwrap_or(self.event_index_offset + self.processed);
    self.feed_in_pass(event, index, &mut UnnamedPass::new("MessageAggregator::feed"))
  }

  /// [`Self::feed_at_absolute`] within the replay pass `unnamed`, which counts the stored names that the pass meets.
  pub fn feed_in_pass<E: EventFields>(
    &mut self,
    event: &E,
    index: usize,
    unnamed: &mut UnnamedPass,
  ) -> StoreResult<Vec<Value>> {
    self.processed += 1;
    self.feed_at(event, index, unnamed)
  }

  /// Process borrowed events whose source indexes are already known. An event stamped with `event_index` feeds at
  /// that absolute index; the tuple's index, offset by `event_index_offset`, numbers an unstamped one.
  pub fn feed_indexed<E: EventFields>(
    &mut self,
    events: &[(usize, &E, Feed)],
  ) -> StoreResult<Vec<Value>> {
    let mut unnamed = UnnamedPass::new("MessageAggregator::feed_indexed");
    let mut deltas = Vec::new();
    for &(index, event, feed) in events {
      let index = stamped_event_index(event).unwrap_or(self.event_index_offset + index);
      match feed {
        Feed::Whole => {
          self.processed += 1;
          deltas.extend(self.feed_at(event, index, &mut unnamed)?);
        }
        Feed::Hold => deltas.extend(self.hold_deferred_user(event, index)?),
        Feed::Emit => deltas.extend(self.emit_deferred_user(event, index)?),
      }
    }
    Ok(deltas)
  }

  /// Process an event at the absolute event index the store stamped on it, which is its position in the session's event
  /// log. The fed-event counter skips events that are appended without being fed, such as control facts. So a frame
  /// that used it could carry an index below the event's place in the log.
  pub fn feed_at_absolute<E: EventFields>(
    &mut self,
    event: &E,
    index: usize,
  ) -> StoreResult<Vec<Value>> {
    self.feed_in_pass(event, index, &mut UnnamedPass::new("MessageAggregator::feed_at_absolute"))
  }

  /// Return an independent copy that continues at the same event index.
  pub fn clone_state(&self) -> Self {
    Self {
      event_index_offset: self.event_index_offset,
      processed: self.processed,
      assistant_buf: self.assistant_buf.clone(),
      thinking_buf: self.thinking_buf.clone(),
      last_assistant_timestamp: self.last_assistant_timestamp.clone(),
      last_event_index: self.last_event_index,
      last_event_id: self.last_event_id.clone(),
      text_message: self.text_message.clone(),
      answer_mark: self.answer_mark.clone(),
      tool_rows: self.tool_rows.clone(),
      emit_stream_deltas: self.emit_stream_deltas,
      omit_streamed_content: self.omit_streamed_content,
      current_index: self.current_index,
      streamed_text_bytes: self.streamed_text_bytes,
      streamed_text_utf16: self.streamed_text_utf16,
      streamed_thinking: self.streamed_thinking.clone(),
      streamed_thinking_utf16: self.streamed_thinking_utf16,
      streamed_tools: self.streamed_tools.clone(),
      event_renderers: self.event_renderers.clone(),
      backends: self.backends.clone(),
      held_inputs: self.held_inputs.clone(),
      open_turn: self.open_turn.clone(),
    }
  }

  /// Commit a buffered draft at the end of a stable history.
  pub fn flush_pending(&mut self) -> Vec<Value> {
    self.flush_to_message_delta()
  }

  /// Return a copy of the current draft, or no value when the draft is empty.
  pub fn pending_draft_message(&self) -> Option<Value> {
    if self.assistant_buf.is_empty()
      && self.tool_rows.is_draft_empty()
      && self.thinking_buf.is_empty()
    {
      return None;
    }
    let mut message = json!({
      "role": "assistant",
      "content": self.assistant_buf.as_str(),
      (event_types::EVENT_INDEX): self.last_event_index,
      "id": self.last_event_id.clone().unwrap_or_else(|| format!("legacy:{}", self.last_event_index)),
      "timestamp": self.last_assistant_timestamp.clone().unwrap_or(Value::Null),
    });
    if let Some(tools) = self.tool_rows.draft_json() {
      message["tools"] = tools;
    }
    if !self.thinking_buf.is_empty() {
      message["thinking"] = json!(self.thinking_buf.as_str());
    }
    Some(message)
  }

  /// Set whether future feeds emit stream frames.
  pub fn set_emit_stream_deltas(&mut self, emit: bool) {
    self.emit_stream_deltas = emit;
  }

  /// Return whether stream frames are enabled.
  pub fn emits_stream_deltas(&self) -> bool {
    self.emit_stream_deltas
  }

  /// Set whether a committed draft leaves out the text already sent in stream frames. The live feed sets this,
  /// so a page that holds the draft is not sent it twice. A replay keeps the full text for a page that missed it.
  pub fn set_omit_streamed_content(&mut self, omit: bool) {
    self.omit_streamed_content = omit;
  }

  fn feed_at<E: EventFields>(
    &mut self,
    event: &E,
    index: usize,
    unnamed: &mut UnnamedPass,
  ) -> StoreResult<Vec<Value>> {
    self.current_index = index;
    if !event.is_object() {
      return Err(StoreError::new("chat event must be a JSON object"));
    }
    // The first copy of a returned input already drew its message.
    if event.field(event_types::RETURNED_INPUT).is_some_and(is_truthy) {
      return Ok(Vec::new());
    }
    let event_type = ChatEventType::of(event.field("type").and_then(EventFields::as_str_field));
    let event_id = message_events::event_id_of(event, index);
    self.open_turn.open(event);
    match event_type {
      ChatEventType::User => self.feed_user(event, index, &event_id),
      ChatEventType::Assistant => self.feed_assistant(event, index, &event_id),
      ChatEventType::InputDelivered => Ok(self.feed_input_delivered(event, index)),
      ChatEventType::MasterDone => {
        let mut deltas = self.feed_rendered(event, event_type, index, &event_id, unnamed)?;
        deltas.extend(self.open_turn.close(event));
        Ok(deltas)
      }
      ChatEventType::ToolUse => self.feed_tool_use(event, index, &event_id),
      ChatEventType::ToolResult => self.feed_tool_result(event, index),
      ChatEventType::Thinking => self.feed_thinking(event, index, &event_id),
      ChatEventType::Result => self.feed_result(event),
      ChatEventType::Untyped => Ok(Vec::new()),
      event_type => self.feed_rendered(event, event_type, index, &event_id, unnamed),
    }
  }

  fn feed_user<E: EventFields>(
    &mut self,
    event: &E,
    index: usize,
    event_id: &str,
  ) -> StoreResult<Vec<Value>> {
    if let Some(parent) = parent_tool_use_id(event)? {
      return self.feed_subagent_user(event, parent);
    }
    if event.field("message").is_some() && event.field("content").is_none() {
      let content = event.field("message").and_then(|message| message.field("content"));
      let mut deltas = Vec::new();
      for block in message_blocks(content, "user message content", false)? {
        if block.field("type").and_then(EventFields::as_str_field) != Some(event_types::TOOL_RESULT)
        {
          continue;
        }
        let tool_use_id = block.field(event_types::TOOL_USE_ID).and_then(EventFields::as_str_field);
        if !self.result_has_target(tool_use_id) {
          continue;
        }
        let output = extract_tool_result_text(block)?;
        let is_error = block.field(event_types::IS_ERROR).is_some_and(is_truthy);
        deltas.extend(self.attach_result(tool_use_id, output, is_error));
      }
      deltas.extend(self.stream_delta());
      return Ok(deltas);
    }

    let mut deltas = self.flush_to_message_delta();
    let message = message_events::user_message(event, index, event_id)?;
    input_receipts::hold_user_message(&mut self.held_inputs, event, &message);
    self.open_turn.hold_arrival(event, &message);
    deltas.push(json!({"type": "message", "message": message}));
    Ok(deltas)
  }

  fn feed_assistant<E: EventFields>(
    &mut self,
    event: &E,
    index: usize,
    event_id: &str,
  ) -> StoreResult<Vec<Value>> {
    if let Some(parent) = parent_tool_use_id(event)? {
      return self.feed_subagent_assistant(event, parent);
    }
    if let Some(frames) = self.join_committed_text(event)? {
      return Ok(frames);
    }
    if self.assistant_buf.is_empty() {
      self.last_assistant_timestamp = event.field("timestamp").map(EventFields::to_owned_value);
    }
    let message = event.field("message").filter(|value| is_truthy(*value));
    if message.is_some_and(|value| !value.is_object()) {
      return Err(StoreError::new("assistant event message must be an object"));
    }
    let content = message.and_then(|message| message.field("content"));
    let blocks = message_blocks(content, "assistant message content", true)?;
    let mut deltas = Vec::new();

    for block in &blocks {
      if block.field("type").and_then(EventFields::as_str_field) == Some(event_types::TOOL_USE)
        && block.field("name").and_then(EventFields::as_str_field) == Some("ExitPlanMode")
      {
        let plan = block
          .field("input")
          .and_then(|input| input.field("plan"))
          .map(EventFields::to_owned_value)
          .unwrap_or(Value::Null);
        if is_truthy(&plan) {
          deltas.extend(self.flush_to_message_delta());
          let mut plan_message = json!({
            "role": "plan",
            "content": plan,
            (event_types::EVENT_INDEX): index,
            "id": event_id,
            "timestamp": event.field("timestamp").map(EventFields::to_owned_value).unwrap_or(Value::Null),
          });
          add_message_metadata(&mut plan_message, event, index, event_id)?;
          deltas.push(json!({"type": "message", "message": plan_message}));
        } else if !self.assistant_buf.is_empty() {
          let plan_message = json!({
            "role": "plan",
            "content": self.assistant_buf,
            (event_types::EVENT_INDEX): index,
            "id": event_id,
            "timestamp": self.last_assistant_timestamp.clone().unwrap_or(Value::Null),
          });
          self.assistant_buf.clear();
          self.answer_mark = None;
          self.last_assistant_timestamp = None;
          self.last_event_id = None;
          self.reset_stream_positions();
          deltas.push(json!({"type": "message", "message": plan_message}));
        }
      }
    }

    for block in &blocks {
      if block.field("type").and_then(EventFields::as_str_field) == Some(event_types::TOOL_USE)
        && block.field("name").and_then(EventFields::as_str_field) != Some("ExitPlanMode")
      {
        self.tool_rows.push(tool_call_row(*block));
      }
    }
    let thinking = extract_message_field(&blocks, "thinking")?;
    if !thinking.is_empty() {
      self.thinking_buf = thinking;
    }
    let text = extract_message_field(&blocks, "text")?;
    if !text.is_empty() && !self.assistant_buf.is_empty() && !continues_text(event) {
      deltas.extend(self.flush_to_message_delta());
      self.last_assistant_timestamp = event.field("timestamp").map(EventFields::to_owned_value);
    }
    self.assistant_buf.push_str(&text);
    if !self.assistant_buf.is_empty()
      || !self.tool_rows.is_draft_empty()
      || !self.thinking_buf.is_empty()
    {
      // Set the index and id after the flushes above: a commit this event triggers takes both from the
      // draft it closes, not from this event.
      self.last_event_index = index;
      self.last_event_id = Some(event_id.to_string());
    }
    deltas.extend(self.stream_delta());
    Ok(deltas)
  }

  fn feed_tool_use<E: EventFields>(
    &mut self,
    event: &E,
    index: usize,
    event_id: &str,
  ) -> StoreResult<Vec<Value>> {
    self.tool_rows.push(ToolRow::new(
      event.field(event_types::TOOL_USE_ID).and_then(EventFields::as_str_field).map(str::to_string),
      event.field("name").map(EventFields::to_owned_value).unwrap_or_else(|| json!("")),
      event.field("input").map(EventFields::to_owned_value).unwrap_or_else(|| json!({})),
    ));
    self.last_event_index = index;
    self.last_event_id = Some(event_id.to_string());
    if self.last_assistant_timestamp.is_none() {
      self.last_assistant_timestamp = event.field("timestamp").map(EventFields::to_owned_value);
    }
    Ok(self.stream_delta())
  }

  fn feed_tool_result<E: EventFields>(
    &mut self,
    event: &E,
    index: usize,
  ) -> StoreResult<Vec<Value>> {
    let tool_use_id = event.field(event_types::TOOL_USE_ID).and_then(EventFields::as_str_field);
    if !self.result_has_target(tool_use_id) {
      return Ok(Vec::new());
    }
    let output =
      event.field("content").map(EventFields::to_owned_value).unwrap_or_else(|| json!(""));
    let is_error = event.field(event_types::IS_ERROR).is_some_and(is_truthy);
    let mut deltas = self.attach_result(tool_use_id, output, is_error);
    self.last_event_index = index;
    deltas.extend(self.stream_delta());
    Ok(deltas)
  }

  fn feed_thinking<E: EventFields>(
    &mut self,
    event: &E,
    index: usize,
    event_id: &str,
  ) -> StoreResult<Vec<Value>> {
    self.last_event_index = index;
    let content =
      event.field("content").map(EventFields::to_owned_value).unwrap_or_else(|| json!(""));
    self.thinking_buf.push_str(&event_str(&content));
    if self.last_assistant_timestamp.is_none() {
      self.last_assistant_timestamp = event.field("timestamp").map(EventFields::to_owned_value);
    }
    if !self.assistant_buf.is_empty()
      || !self.tool_rows.is_draft_empty()
      || !self.thinking_buf.is_empty()
    {
      self.last_event_id = Some(event_id.to_string());
    }
    Ok(self.stream_delta())
  }

  /// Renders a record that `feed_at` does not take. A built-in type renders through `render_builtin`. Any other type
  /// renders through the renderer registered under its name, and a type with none is not shown.
  fn feed_rendered<E: EventFields>(
    &mut self,
    event: &E,
    event_type: ChatEventType,
    index: usize,
    event_id: &str,
    unnamed: &mut UnnamedPass,
  ) -> StoreResult<Vec<Value>> {
    if event_type == ChatEventType::System {
      return self.feed_system(event, index, event_id, unnamed);
    }
    let renderer = event
      .field("type")
      .and_then(EventFields::as_str_field)
      .and_then(|name| self.event_renderers.by_type.get(name).cloned());
    if !event_type.is_builtin() && renderer.is_none() {
      if let ChatEventType::Unnamed(name) = &event_type {
        unnamed.note("event type", name, record_id(event));
      }
      return Ok(Vec::new());
    }
    // A run that ends leaves no subagent running: its cards show stopped, committed drafts included.
    let ends_run = matches!(
      event_type,
      ChatEventType::MasterDone | ChatEventType::RunEnd | ChatEventType::RunError
    );
    if ends_run {
      self.end_turn_holds(event);
    }
    let mut deltas = if ends_run { self.tool_rows.end_run() } else { Vec::new() };
    if ends_run {
      // The stop lands in the open draft's rows right before the commit closes it. The live commit leaves out the rows
      // a page holds. So the suffix frame is what tells that page its rows stopped.
      deltas.extend(self.stream_delta());
    }
    deltas.extend(self.flush_to_message_delta());
    if ends_run {
      self.tool_rows.forget_committed();
    }
    let rendered = match renderer {
      Some(renderer) => renderer.render(&event.to_owned_value())?,
      None => {
        render_builtin(&self.backends, self.event_renderers.hooks.as_ref(), &event_type, event)?
      }
    };
    let Some(mut message) = rendered else { return Ok(deltas) };
    add_message_metadata(&mut message, event, index, event_id)?;
    deltas.push(json!({"type": "message", "message": message}));
    Ok(deltas)
  }

  /// A `system` record, by its subtype. A subagent record updates its tool row, and command progress shows a system
  /// line. The other subtypes, and a record with no subtype, are not shown.
  fn feed_system<E: EventFields>(
    &mut self,
    event: &E,
    index: usize,
    event_id: &str,
    unnamed: &mut UnnamedPass,
  ) -> StoreResult<Vec<Value>> {
    let subtype = SystemSubtype::of(event.field("subtype").and_then(EventFields::as_str_field));
    match subtype {
      SystemSubtype::TaskStarted
      | SystemSubtype::TaskProgress
      | SystemSubtype::TaskNotification => self.feed_subagent_event(event, subtype),
      SystemSubtype::CommandProgress => {
        let mut message = render_command_progress(event);
        let mut deltas = self.flush_to_message_delta();
        add_message_metadata(&mut message, event, index, event_id)?;
        deltas.push(json!({"type": "message", "message": message}));
        Ok(deltas)
      }
      SystemSubtype::Listener => {
        let mut message = render_listener(event, false)?;
        let mut deltas = self.flush_to_message_delta();
        add_message_metadata(&mut message, event, index, event_id)?;
        deltas.push(json!({"type": "message", "message": message}));
        Ok(deltas)
      }
      SystemSubtype::Init
      | SystemSubtype::CompactBoundary
      | SystemSubtype::ContextReading
      | SystemSubtype::Status
      | SystemSubtype::HangDiagnostics
      | SystemSubtype::ThinkingTokens
      | SystemSubtype::Stderr
      | SystemSubtype::TaskUpdated
      | SystemSubtype::ApiRetry
      | SystemSubtype::CodeChangePublished
      | SystemSubtype::CommandsChanged
      | SystemSubtype::HookProgress
      | SystemSubtype::HookResponse
      | SystemSubtype::HookStarted
      | SystemSubtype::Informational
      | SystemSubtype::ModelConsentFallback
      | SystemSubtype::ModelRefusalFallback
      | SystemSubtype::ModelRefusalNoFallback
      | SystemSubtype::Notification
      | SystemSubtype::PerTurnEffortChanged
      | SystemSubtype::PermissionDenied
      | SystemSubtype::TuiMenuDismissed
      | SystemSubtype::TurnDuration
      | SystemSubtype::VcsStateChanged
      | SystemSubtype::Plain => Ok(Vec::new()),
      SystemSubtype::Unnamed(name) => {
        unnamed.note("system subtype", &name, record_id(event));
        Ok(Vec::new())
      }
    }
  }

  fn flush_to_message_delta(&mut self) -> Vec<Value> {
    self.reset_stream_positions();
    let Some(mut message) = self.pending_draft_message() else { return Vec::new() };
    self.mark_draft_answer(&mut message);
    self.tool_rows.commit_draft(&message);
    self.remember_text_message(&message);
    self.assistant_buf.clear();
    self.thinking_buf.clear();
    self.last_assistant_timestamp = None;
    self.last_event_id = None;
    vec![json!({"type": "message", "message": self.committed(message)})]
  }

  /// The committed message as the live feed sends it assumes a page that received the stream frames. Such a page holds
  /// the draft text, thinking and tool rows already, so the frame carries only what the page needs to commit them.
  fn committed(&self, mut message: Value) -> Value {
    if !self.omit_streamed_content || !self.emit_stream_deltas {
      return message;
    }
    let Some(object) = message.as_object_mut() else { return message };
    for streamed in ["content", "thinking", "tools"] {
      object.remove(streamed);
    }
    object.insert(event_types::MESSAGE_CONTENT_STREAMED.to_string(), json!(true));
    message
  }

  fn reset_stream_positions(&mut self) {
    self.streamed_text_bytes = 0;
    self.streamed_text_utf16 = 0;
    self.streamed_thinking.clear();
    self.streamed_thinking_utf16 = 0;
    self.streamed_tools = None;
  }

  /// Whether a tool result has a row to attach to is decided as follows. The row that its tool_use id names attaches it
  /// when that row has a subagent. Otherwise the newest plain row of the open draft takes it, as results have always
  /// attached.
  fn result_has_target(&self, tool_use_id: Option<&str>) -> bool {
    tool_use_id.is_some_and(|id| self.tool_rows.holds_subagent(id))
      || self.tool_rows.has_plain_row()
  }

  /// Attach a result that `result_has_target` accepted. Returns the update frames of a committed draft it changed.
  fn attach_result(
    &mut self,
    tool_use_id: Option<&str>,
    output: Value,
    is_error: bool,
  ) -> Vec<Value> {
    match tool_use_id {
      Some(id) if self.tool_rows.holds_subagent(id) => {
        self.tool_rows.update_row(id, |row| row.attach_output(output, is_error))
      }
      _ => {
        self.tool_rows.attach_plain(output, is_error);
        Vec::new()
      }
    }
  }

  /// A subagent's own assistant event. Its tool calls become rows under the subagent. Its text and thinking stay
  /// out of the draft, which belongs to the turn.
  fn feed_subagent_assistant<E: EventFields>(
    &mut self,
    event: &E,
    parent: &str,
  ) -> StoreResult<Vec<Value>> {
    let content = event.field("message").and_then(|message| message.field("content"));
    let rows: Vec<ToolRow> = message_blocks(content, "assistant message content", true)?
      .into_iter()
      .filter(|block| {
        block.field("type").and_then(EventFields::as_str_field) == Some(event_types::TOOL_USE)
      })
      .map(tool_call_row)
      .collect();
    let mut deltas = self.tool_rows.update_subagent(parent, |subagent| subagent.add_tools(rows));
    deltas.extend(self.stream_delta());
    Ok(deltas)
  }

  /// A subagent's own user event. It carries the subagent's prompt, when `task_started` gave none, and the
  /// results of the subagent's tools, which attach to their rows by id.
  fn feed_subagent_user<E: EventFields>(
    &mut self,
    event: &E,
    parent: &str,
  ) -> StoreResult<Vec<Value>> {
    let content = event.field("message").and_then(|message| message.field("content"));
    let blocks = message_blocks(content, "user message content", false)?;
    let prompt = match content.and_then(EventFields::as_str_field) {
      Some(text) => text.to_string(),
      None => extract_message_field(&blocks, "text")?,
    };
    let mut deltas = Vec::new();
    if !prompt.is_empty() {
      deltas.extend(self.tool_rows.update_row(parent, |row| {
        if let Some(subagent) = row.subagent_mut() {
          subagent.set_prompt_if_missing(&prompt);
        }
      }));
    }
    for block in blocks {
      if block.field("type").and_then(EventFields::as_str_field) != Some(event_types::TOOL_RESULT) {
        continue;
      }
      let tool_use_id = required_str(block, event_types::TOOL_USE_ID)?;
      let output = extract_tool_result_text(block)?;
      let is_error = block.field(event_types::IS_ERROR).is_some_and(is_truthy);
      deltas
        .extend(self.tool_rows.update_row(tool_use_id, |row| row.attach_output(output, is_error)));
    }
    deltas.extend(self.stream_delta());
    Ok(deltas)
  }

  /// A `task_started`, `task_progress` or `task_notification`: the row that the subagent hangs under takes the
  /// subagent's fields. The event names that row by its tool_use id.
  fn feed_subagent_event<E: EventFields>(
    &mut self,
    event: &E,
    subtype: SystemSubtype,
  ) -> StoreResult<Vec<Value>> {
    let tool_use_id = required_str(event, event_types::TOOL_USE_ID)?;
    let usage = subagent_usage(event);
    let mut deltas = match subtype {
      SystemSubtype::TaskStarted => {
        let kind = string_default(event, "subagent_type", "");
        let description = string_default(event, "description", "");
        let prompt = string_default(event, "prompt", "");
        self
          .tool_rows
          .update_subagent(tool_use_id, |subagent| subagent.start(&kind, &description, &prompt))
      }
      SystemSubtype::TaskProgress => {
        let description = event.field("description").and_then(EventFields::as_str_field);
        self
          .tool_rows
          .update_subagent(tool_use_id, |subagent| subagent.progress(description, usage))
      }
      SystemSubtype::TaskNotification => {
        let status = SubagentStatus::from_notification(&string_default(event, "status", ""))?;
        self.tool_rows.update_subagent(tool_use_id, |subagent| subagent.finish(status, usage))
      }
      other @ (SystemSubtype::Init
      | SystemSubtype::CompactBoundary
      | SystemSubtype::ContextReading
      | SystemSubtype::CommandProgress
      | SystemSubtype::Status
      | SystemSubtype::HangDiagnostics
      | SystemSubtype::ThinkingTokens
      | SystemSubtype::Stderr
      | SystemSubtype::TaskUpdated
      | SystemSubtype::ApiRetry
      | SystemSubtype::CodeChangePublished
      | SystemSubtype::CommandsChanged
      | SystemSubtype::HookProgress
      | SystemSubtype::HookResponse
      | SystemSubtype::HookStarted
      | SystemSubtype::Informational
      | SystemSubtype::ModelConsentFallback
      | SystemSubtype::ModelRefusalFallback
      | SystemSubtype::ModelRefusalNoFallback
      | SystemSubtype::Notification
      | SystemSubtype::PerTurnEffortChanged
      | SystemSubtype::PermissionDenied
      | SystemSubtype::TuiMenuDismissed
      | SystemSubtype::TurnDuration
      | SystemSubtype::VcsStateChanged
      | SystemSubtype::Listener
      | SystemSubtype::Plain
      | SystemSubtype::Unnamed(_)) => {
        return Err(StoreError::new(format!("{other:?} is not a subagent event")));
      }
    };
    deltas.extend(self.stream_delta());
    Ok(deltas)
  }

  /// The current draft as a stream frame: only the text, thinking and tool rows the page does not hold yet. The
  /// tool rows go out as a suffix: `tools_from` is the index of the frame's first row in the draft's rows, from 0.
  /// `length` and `thinking_length` are the draft's lengths after this frame, in UTF-16 code units, so the page
  /// can tell a replayed append from new text.
  fn stream_delta(&mut self) -> Vec<Value> {
    if !self.emit_stream_deltas {
      return Vec::new();
    }
    if self.assistant_buf.is_empty()
      && self.tool_rows.is_draft_empty()
      && self.thinking_buf.is_empty()
    {
      self.reset_stream_positions();
      return Vec::new();
    }
    let append = self.assistant_buf[self.streamed_text_bytes..].to_string();
    // An assistant event may replace the thinking instead of extending it. A replacement resends it whole.
    let thinking_extends = self.thinking_buf.starts_with(self.streamed_thinking.as_str());
    let thinking_append = if thinking_extends {
      self.thinking_buf[self.streamed_thinking.len()..].to_string()
    } else {
      self.thinking_buf.clone()
    };
    let tools = self.tool_rows.draft_json();
    // The frame carries the rows from the first one that differs from the rows the earlier frames streamed. So a
    // draft's row bytes grow with its row count, instead of with its row count squared.
    let tools_from = first_changed_row(self.streamed_tools.as_ref(), tools.as_ref());
    if append.is_empty() && thinking_append.is_empty() && tools_from.is_none() {
      return Vec::new();
    }
    let mut frame =
      json!({"type": event_types::STREAM_FRAME, (event_types::EVENT_INDEX): self.current_index});
    if !append.is_empty() {
      self.streamed_text_bytes = self.assistant_buf.len();
      self.streamed_text_utf16 += append.encode_utf16().count();
      frame[APPEND] = json!(append);
      frame[LENGTH] = json!(self.streamed_text_utf16);
    }
    if !thinking_append.is_empty() {
      self.streamed_thinking_utf16 = if thinking_extends {
        self.streamed_thinking_utf16 + thinking_append.encode_utf16().count()
      } else {
        self.thinking_buf.encode_utf16().count()
      };
      self.streamed_thinking.clone_from(&self.thinking_buf);
      frame[THINKING_APPEND] = json!(thinking_append);
      frame[THINKING_LENGTH] = json!(self.streamed_thinking_utf16);
    }
    if let Some(from) = tools_from {
      self.streamed_tools = tools.clone();
      if let Some(tools) = tools {
        let rows = tools.as_array().expect("draft_json renders an array");
        frame["tools_from"] = json!(from);
        frame["tools"] = json!(rows[from..]);
      }
    }
    vec![frame]
  }
}

/// The index of the first row of `current` that the rows streamed so far do not hold, when the rows changed. Rows
/// never streamed start the suffix at 0. A draft whose rows equal the streamed ones changed none. Rows only ever
/// grow or change in place between commits, so a suffix that would shrink has no case.
fn first_changed_row(streamed: Option<&Value>, current: Option<&Value>) -> Option<usize> {
  let Some(current_rows) = current.and_then(Value::as_array) else {
    return streamed.is_some().then_some(0);
  };
  let Some(streamed_rows) = streamed.and_then(Value::as_array) else { return Some(0) };
  let shared = streamed_rows.len().min(current_rows.len());
  match (0..shared).find(|&index| streamed_rows[index] != current_rows[index]) {
    Some(index) => Some(index),
    None if current_rows.len() > streamed_rows.len() => Some(streamed_rows.len()),
    None => None,
  }
}

/// The tool row of one tool_use block of an assistant message.
fn tool_call_row<E: EventFields>(block: &E) -> ToolRow {
  ToolRow::new(
    block.field("id").and_then(EventFields::as_str_field).map(str::to_string),
    block.field("name").map(EventFields::to_owned_value).unwrap_or_else(|| json!("")),
    block.field("input").map(EventFields::to_owned_value).unwrap_or_else(|| json!({})),
  )
}

/// The tool_use id that a subagent event names as its parent. An event without one belongs to the turn.
pub(crate) fn parent_tool_use_id<E: EventFields>(event: &E) -> StoreResult<Option<&str>> {
  match event.field(event_types::PARENT_TOOL_USE_ID).filter(|value| is_truthy(*value)) {
    None => Ok(None),
    Some(value) => value
      .as_str_field()
      .map(Some)
      .ok_or_else(|| StoreError::new("parent_tool_use_id must be a string")),
  }
}

fn required_str<'a, E: EventFields>(event: &'a E, key: &str) -> StoreResult<&'a str> {
  event
    .field(key)
    .and_then(EventFields::as_str_field)
    .ok_or_else(|| StoreError::new(format!("{key} must be a string")))
}

fn subagent_usage<E: EventFields>(event: &E) -> Usage {
  let count = |key: &str| {
    event.field("usage").and_then(|usage| usage.field(key)).and_then(EventFields::as_u64_field)
  };
  Usage {
    tool_uses: count("tool_uses"),
    duration_ms: count("duration_ms"),
    total_tokens: count("total_tokens"),
  }
}

/// The system line that a command-progress record shows.
fn render_command_progress<E: EventFields>(event: &E) -> Value {
  json!({"role": "system", "content": event.field("content").map(EventFields::to_owned_value).unwrap_or_else(|| json!(""))})
}

/// The stored event's id, which a log line names as its source.
fn record_id<E: EventFields>(event: &E) -> Option<&str> {
  event.field("id").and_then(EventFields::as_str_field)
}

fn render_builtin<E: EventFields>(
  backends: &BackendsConfig,
  hooks: &dyn RuntimeEventHooks,
  event_type: &ChatEventType,
  event: &E,
) -> StoreResult<Option<Value>> {
  let rendered = match event_type {
    ChatEventType::MasterDone => json!({
      "role": event_types::SEPARATOR_ROLE,
      event_types::THINKING_SECONDS: event.field(event_types::THINKING_SECONDS).map(EventFields::to_owned_value).unwrap_or(Value::Null),
    }),
    ChatEventType::AssistantError => {
      let text = event.field("content").map_or_else(String::new, event_str);
      let mut message = json!({"role": "system", "content": format!("Error: {text}")});
      // A reply gate's refusal names the thread the reply was going to; For you pairs a later reply with it.
      if let Some(thread) = event.field("thread") {
        message["thread"] = thread.to_owned_value();
      }
      message
    }
    ChatEventType::Error => {
      let content = event
        .field("content")
        .filter(|value| is_truthy(*value))
        .or_else(|| event.field("message").filter(|value| is_truthy(*value)))
        .map(EventFields::to_owned_value)
        .unwrap_or_else(|| json!("Unknown error"));
      json!({"role": "system", "content": format!("Error: {}", event_str(&content))})
    }
    ChatEventType::TaskDelegated => json!({
      "role": event_types::TASK_DELEGATED,
      "content": "Task delegated",
      "thread_id": event.field("thread_id").map(EventFields::to_owned_value).unwrap_or_else(|| json!("")),
      event_types::CHILD_SESSION_ID: event.field(event_types::CHILD_SESSION_ID).filter(|value| is_truthy(*value)).map(EventFields::to_owned_value).unwrap_or_else(|| json!("")),
      event_types::DELEGATE_INVOCATION: event.field(event_types::DELEGATE_INVOCATION).map(EventFields::to_owned_value).unwrap_or(Value::Null),
      "backend": delegated_member(backends, event),
      event_types::POOL: event.field(event_types::POOL).filter(|value| is_truthy(*value)).map(EventFields::to_owned_value).unwrap_or(Value::Null),
      "model": preferred_value(event, "model", "resolved_model"),
      "route": event.field("route").map(EventFields::to_owned_value).unwrap_or(Value::Null),
      // A falsy timestamp falls back to created_at, so both fields absent give null.
      "timestamp": event.field("timestamp").filter(|value| is_truthy(*value)).or_else(|| event.field("created_at")).map(EventFields::to_owned_value).unwrap_or(Value::Null),
    }),
    ChatEventType::WorkerSummary => {
      let mut message = json!({
        "role": event_types::WORKER_SUMMARY,
        "content": event.field("content").map(EventFields::to_owned_value).unwrap_or_else(|| json!("")),
        "thread_id": event.field("thread_id").map(EventFields::to_owned_value).unwrap_or(Value::Null),
      });
      if let Some(origin) = event.field("origin_session_id").filter(|value| !value.is_null()) {
        message["origin_session_id"] = origin.to_owned_value();
      }
      message
    }
    ChatEventType::HandlerResult => {
      let kind = if event.field("status").and_then(EventFields::as_str_field)
        == Some(event_types::HANDLER_STATUS_OK)
      {
        HANDLER_OK_KIND
      } else {
        HANDLER_ERROR_KIND
      };
      json!({
        "role": "system",
        "kind": kind,
        "content": format!("{}: {}", string_default(event, "task", ""), string_default(event, "message", "")),
      })
    }
    ChatEventType::ContextCompacted => render_context_compacted(event)?,
    ChatEventType::ContextCompactFailed => {
      let trigger = event
        .field("trigger")
        .filter(|value| is_truthy(*value))
        .and_then(EventFields::as_str_field);
      let note = model_note(event);
      let mut head = trigger
        .map_or_else(|| "Compaction".to_string(), |trigger| format!("Compaction ({trigger})"));
      if !note.is_empty() {
        head.push(' ');
        head.push_str(&note);
      }
      head.push_str(" failed");
      let error = event.field("error").filter(|value| is_truthy(*value));
      let content = error.map_or(head.clone(), |error| format!("{head} — {}", event_str(error)));
      json!({"role": "system", "kind": event_types::CONTEXT_COMPACT_FAILED, "content": content})
    }
    ChatEventType::ResumeContextDropped => {
      let reason = event.field("reason").and_then(EventFields::as_str_field);
      let head = match reason {
        Some(event_types::RESUME_REASON_ANCHOR_MISSING) => {
          "Context not resumed: no previous session anchor was found"
        }
        Some(event_types::RESUME_REASON_PROMPT_SNAPSHOT_MISSING) => {
          "Context not resumed: the previous run's prompt snapshot is missing; this run starts from the chat"
        }
        Some(event_types::RESUME_REASON_TRANSCRIPT_MISSING) => {
          "Context not resumed: the previous session transcript is missing"
        }
        _ => "Context not resumed",
      };
      json!({"role": "system", "content": format!("{head} — started a new conversation")})
    }
    ChatEventType::CloneStart => json!({
      "role": event_types::CLONE_START,
      "content": event.field("parent_session_name").map(EventFields::to_owned_value).unwrap_or_else(|| json!("Unknown session")),
      (PARENT_SESSION_ID): event.field(PARENT_SESSION_ID).map(EventFields::to_owned_value).unwrap_or_else(|| json!("")),
    }),
    ChatEventType::ScheduledTrigger => json!({
      "role": event_types::SCHEDULED_TRIGGER,
      "content": event.field("content").map(EventFields::to_owned_value).unwrap_or_else(|| json!("")),
    }),
    ChatEventType::AgentMessage => {
      let mut obj = json!({
        "role": event_types::AGENT_MESSAGE,
        "content": event.field("content").map(EventFields::to_owned_value).unwrap_or_else(|| json!("")),
        (event_types::FROM_SESSION): event.field(event_types::FROM_SESSION).map(EventFields::to_owned_value).unwrap_or_else(|| json!("")),
        (event_types::FROM_SESSION_NAME): event.field(event_types::FROM_SESSION_NAME).map(EventFields::to_owned_value).unwrap_or_else(|| json!("")),
      });
      for key in event_types::ARRIVAL_PLATFORM_KEYS {
        if let Some(block) = event.field(key) {
          obj[*key] = block.to_owned_value();
        }
      }
      let content = event.field("content").and_then(EventFields::as_str_field).unwrap_or("");
      for key in event_types::THREAD_PLATFORM_KEYS {
        if let Some(block) = obj.get_mut(*key) {
          assign_sender_role(hooks, key, content, block)?;
        }
      }
      obj
    }
    ChatEventType::BackendSwitched => json!({
      "role": "system",
      "content": format!("Backend switched: {} → {}", string_default(event, "from", ""), string_default(event, "to", "")),
    }),
    ChatEventType::QuotaFailover => {
      let from_backend = string_default(event, "from", "");
      let to_backend = string_default(event, "to", "");
      // A pooled switch names the pool under `set`; its `from` and `to` are member ids. Each label keeps its raw id
      // once, so a reader that searches the dialog for an id still finds the line. An event without a configured
      // pool, such as one recorded before `set` existed, keeps its raw ids.
      let pool = event
        .field(event_types::QUOTA_FAILOVER_SET)
        .filter(|value| is_truthy(*value))
        .and_then(EventFields::as_str_field)
        .filter(|pool| backends.pool(pool).is_some());
      let (from_shown, to_shown, from_label) = match pool {
        Some(pool) => {
          let from_label = backends.session_model_label(&from_backend, "", LabelStyle::Full);
          let to_label = backends.session_model_label(pool, &to_backend, LabelStyle::Full);
          (
            label_with_id(&from_label, &from_backend),
            label_with_id(&to_label, &to_backend),
            from_label,
          )
        }
        None => (from_backend.to_string(), to_backend.to_string(), from_backend.to_string()),
      };
      let recovers_at =
        event.field(event_types::QUOTA_FAILOVER_RECOVERS_AT).filter(|value| is_truthy(*value));
      let recovery = recovers_at.map_or_else(String::new, |value| {
        format!("; {from_label} recovers at {}", event_str(value))
      });
      let reason =
        event.field(event_types::QUOTA_FAILOVER_REASON).and_then(EventFields::as_str_field);
      let head = match reason {
        Some(event_types::QUOTA_REASON_NEAR_EXHAUSTION) => {
          format!("Near quota exhaustion on {from_shown}: switched to {to_shown}")
        }
        Some(event_types::QUOTA_REASON_SUBSCRIPTION_RESET) => {
          format!("Subscription quota reset: switched from {from_shown} to {to_shown}")
        }
        Some(event_types::QUOTA_REASON_EARLIER_MEMBER_AVAILABLE) => {
          format!("Earlier pool member available: switched from {from_shown} to {to_shown}")
        }
        Some(event_types::QUOTA_REASON_ACCESS_REFUSED) => {
          format!("Access refused on {from_shown}: switched to {to_shown}")
        }
        Some(event_types::QUOTA_REASON_TIMEOUT) => {
          format!("Timeout on {from_shown}: switched to {to_shown}")
        }
        Some(event_types::QUOTA_REASON_ITERATION_FAILURE) => {
          format!("Iteration failed on {from_shown}: switched to {to_shown}")
        }
        Some(event_types::QUOTA_REASON_QUOTA_ERROR) | None => {
          format!("Quota exhausted on {from_shown}: switched to {to_shown}")
        }
        Some(reason) => format!("Quota change on {from_shown}: switched to {to_shown} ({reason})"),
      };
      let handoff = event
        .field(event_types::QUOTA_FAILOVER_SUMMARY)
        .and_then(EventFields::as_str_field)
        .filter(|summary| !summary.is_empty() && *summary != event_types::QUOTA_SUMMARY_OK)
        .map_or_else(String::new, |summary| format!("; handoff summary {summary}"));
      let content = format!("{head}{recovery}{handoff}");
      quota_failover::quota_failover_message(backends, &from_backend, &to_backend, content)
    }
    ChatEventType::BackendOverlayInactive | ChatEventType::BackendOverlayUndeclared => {
      let backend = string_default(event, "backend", "");
      if event.field("reason").and_then(EventFields::as_str_field)
        == Some(event_types::OVERLAY_REASON_UNREADABLE)
      {
        json!({
          "role": "system",
          "content": format!(
            "Backend {backend}: prompt_overlay '{}' could not be loaded ({}) — running without a fence",
            string_default(event, "overlay", ""),
            string_default(event, "error", ""),
          ),
        })
      } else {
        json!({
          "role": "system",
          "content": format!("Backend {backend} declares no prompt_overlay — running without a fence"),
        })
      }
    }
    ChatEventType::ModelFallbackNotice => render_model_fallback_notice(event)?,
    ChatEventType::ChildReport => json!({
      "role": event_types::CHILD_REPORT,
      "content": event.field("summary").map(EventFields::to_owned_value).unwrap_or_else(|| json!("")),
      event_types::CHILD_SESSION_ID: event.field(event_types::CHILD_SESSION_ID).map(EventFields::to_owned_value).unwrap_or_else(|| json!("")),
      "outcome": event.field("outcome").map(EventFields::to_owned_value).unwrap_or_else(|| json!("")),
      (event_types::RESULT_REFS): event.field(event_types::RESULT_REFS).filter(|value| is_truthy(*value)).map(EventFields::to_owned_value).unwrap_or_else(|| json!([])),
    }),
    ChatEventType::RunHeader => render_run_header(event)?,
    ChatEventType::RunEnd => json!({
      "role": event_types::SEPARATOR_ROLE,
      "kind": event_types::RUN_END,
      event_types::THINKING_SECONDS: event.field(event_types::RUN_DURATION_SECONDS).map(EventFields::to_owned_value).unwrap_or(Value::Null),
    }),
    ChatEventType::RunError => {
      let content = event
        .field("content")
        .filter(|value| is_truthy(*value))
        .or_else(|| event.field("message").filter(|value| is_truthy(*value)))
        .map(EventFields::to_owned_value)
        .unwrap_or_else(|| json!("Unknown error"));
      let text = event_str(&content);
      json!({
        "role": "system",
        "kind": event_types::RUN_ERROR,
        "content": format!("Error: {text}"),
        "line_count": text.matches('\n').count() + 1,
      })
    }
    ChatEventType::RunDelivery => {
      let task_state = event
        .field(TASK_STATE)
        .filter(|value| is_truthy(*value))
        .map(EventFields::to_owned_value)
        .unwrap_or_else(|| json!(""));
      json!({
        "role": event_types::RUN_DELIVERY,
        "content": event.field("summary").filter(|value| is_truthy(*value)).map(EventFields::to_owned_value).unwrap_or_else(|| json!("")),
        TASK_STATE: task_state,
        "completed": event.field(TASK_STATE).and_then(EventFields::as_str_field) == Some("completed"),
        (event_types::RESULT_REFS): event.field(event_types::RESULT_REFS).filter(|value| is_truthy(*value)).map(EventFields::to_owned_value).unwrap_or_else(|| json!([])),
        (OBSERVATION_RAW_LOG_REF): event.field(OBSERVATION_RAW_LOG_REF).filter(|value| is_truthy(*value)).map(EventFields::to_owned_value).unwrap_or_else(|| json!("")),
        (OBSERVATION_EVENTS_REF): event.field(OBSERVATION_EVENTS_REF).filter(|value| is_truthy(*value)).map(EventFields::to_owned_value).unwrap_or_else(|| json!("")),
        (OBSERVATION_RESULT_REF): event.field(OBSERVATION_RESULT_REF).filter(|value| is_truthy(*value)).map(EventFields::to_owned_value).unwrap_or_else(|| json!("")),
        (REPO_PATH_FIELD): event.field(REPO_PATH_FIELD).filter(|value| is_truthy(*value)).map(EventFields::to_owned_value).unwrap_or_else(|| json!("")),
        (BASE_BRANCH_FIELD): event.field(BASE_BRANCH_FIELD).filter(|value| is_truthy(*value)).map(EventFields::to_owned_value).unwrap_or_else(|| json!("")),
        (OBSERVATION_BRANCH_NAME): event.field(OBSERVATION_BRANCH_NAME).filter(|value| is_truthy(*value)).map(EventFields::to_owned_value).unwrap_or_else(|| json!("")),
        (event_types::RUN_ID): event.field(event_types::RUN_ID).filter(|value| is_truthy(*value)).map(EventFields::to_owned_value).unwrap_or_else(|| json!("")),
      })
    }
    ChatEventType::TaskClosed => {
      let outcome = event
        .field("outcome")
        .map(EventFields::to_owned_value)
        .unwrap_or_else(|| json!("completed"));
      let summary = event
        .field("summary")
        .filter(|value| is_truthy(*value))
        .map(EventFields::to_owned_value)
        .unwrap_or_else(|| json!(""));
      let content =
        format!("Task {}: {}", event_str(&outcome), event_str(&summary)).trim_end().to_string();
      json!({"role": "system", "content": content})
    }
    ChatEventType::TaskReopened => {
      let reason = event
        .field("reason")
        .filter(|value| is_truthy(*value))
        .map(EventFields::to_owned_value)
        .unwrap_or_else(|| json!(""));
      json!({"role": "system", "content": format!("Task reopened: {}", event_str(&reason)).trim_end()})
    }
    ChatEventType::TaskInputAcknowledged => render_task_input_acknowledged(event)?,
    ChatEventType::ListenerMoved => render_listener(event, true)?,
    ChatEventType::DiscordReply
    | ChatEventType::SlackReply
    | ChatEventType::WebAskCheck
    | ChatEventType::ColdReadCheck
    | ChatEventType::DraftFailed
    | ChatEventType::DraftRegistered
    | ChatEventType::DraftSent
    | ChatEventType::DraftWithdrawn
    | ChatEventType::DraftHeld
    | ChatEventType::AutoReplySkipped
    | ChatEventType::AutoReplySeen
    | ChatEventType::AutoReplyHeld
    | ChatEventType::DiscordAck
    | ChatEventType::WebStatusConfirmed
    | ChatEventType::Assistant
    | ChatEventType::Result
    | ChatEventType::PromptChanged
    | ChatEventType::RunFinished
    | ChatEventType::RunLaunchWithheld
    | ChatEventType::RunStopRequested
    | ChatEventType::ScheduledRunSkipped
    | ChatEventType::SessionAttached
    | ChatEventType::SessionRenamed
    | ChatEventType::TaskCloseRequested
    | ChatEventType::TaskCreated
    | ChatEventType::TaskImported
    | ChatEventType::TaskTriggered
    | ChatEventType::Thinking
    | ChatEventType::ToolResult
    | ChatEventType::ToolUse
    | ChatEventType::User
    | ChatEventType::WebReply
    | ChatEventType::WebReplyNotice
    | ChatEventType::WebReplyCheck
    | ChatEventType::WebStatus
    | ChatEventType::TurnHooks
    | ChatEventType::MessageSent
    | ChatEventType::ContinuationRan
    | ChatEventType::FeishuAck
    | ChatEventType::SlackAck
    | ChatEventType::InputDelivered
    | ChatEventType::ImproveFailed
    | ChatEventType::ImproveIterationCompleted
    | ChatEventType::Message
    | ChatEventType::Text
    | ChatEventType::FeishuReply
    | ChatEventType::PolicyTableChanged
    | ChatEventType::TaskReparented
    | ChatEventType::ClaudeAccountLoginRequired
    | ChatEventType::CommandLifecycle
    | ChatEventType::FeatureEvent
    | ChatEventType::RateLimitEvent
    | ChatEventType::Stream
    | ChatEventType::WebStatusSubtree
    | ChatEventType::AiTitle
    | ChatEventType::AtisLatch
    | ChatEventType::Attachment
    | ChatEventType::Command
    | ChatEventType::Context
    | ChatEventType::CostState
    | ChatEventType::FileHistorySnapshot
    | ChatEventType::FileWrite
    | ChatEventType::ImproveCompleted
    | ChatEventType::ImproveStopped
    | ChatEventType::LastPrompt
    | ChatEventType::Mode
    | ChatEventType::Observation
    | ChatEventType::PermissionMode
    | ChatEventType::PrLink
    | ChatEventType::QueueOperation
    | ChatEventType::Session
    | ChatEventType::Thought
    | ChatEventType::ToolProgress
    | ChatEventType::System
    | ChatEventType::Untyped
    | ChatEventType::Unnamed(_) => {
      return Err(StoreError::new(format!("{event_type:?} is not rendered by render_builtin")));
    }
  };
  Ok(Some(rendered))
}

fn render_context_compacted<E: EventFields>(event: &E) -> StoreResult<Value> {
  let trigger =
    event.field("trigger").map(EventFields::to_owned_value).unwrap_or_else(|| json!("auto"));
  let note = model_note(event);
  let mut qualifiers = Vec::new();
  if is_truthy(&trigger) {
    qualifiers.push(
      trigger
        .as_str()
        .ok_or_else(|| StoreError::new("compaction trigger must be a string"))?
        .to_string(),
    );
  }
  if !note.is_empty() {
    qualifiers.push(note);
  }
  let mut content = "Context compacted".to_string();
  if !qualifiers.is_empty() {
    content.push_str(" (");
    content.push_str(&qualifiers.join(", "));
    content.push(')');
  }
  let meta = event.field(event_types::COMPACT_METADATA).filter(|value| is_truthy(*value));
  let (pre_tokens, post_tokens) = if let Some(meta) = meta {
    (meta.field(event_types::COMPACT_PRE_TOKENS), meta.field(event_types::COMPACT_POST_TOKENS))
  } else {
    (event.field(event_types::COMPACT_PRE_TOKENS), None)
  };
  if let Some(pre_tokens) = pre_tokens.filter(|value| is_truthy(*value)) {
    if let Some(post_tokens) = post_tokens.filter(|value| is_truthy(*value)) {
      content.push_str(&format!(
        " — {} → {} tokens",
        format_k_tokens(pre_tokens)?,
        format_k_tokens(post_tokens)?,
      ));
    } else {
      content.push_str(&format!(" — was {} tokens", format_k_tokens(pre_tokens)?));
    }
  }
  Ok(json!({"role": "system", "content": content, "kind": event_types::CONTEXT_COMPACTED}))
}

/// The message of a `model_fallback_notice`. It keeps the stored model fields for the page, which tells a switch from them
/// them, and a `content` line for the readers that print plain text.
///
/// A notice that stores its own line (a manager's quota fallback) keeps that line. The line of a detector's notice is
/// composed here, and its message always carries `subagent`, which is how the page tells the two apart.
fn render_model_fallback_notice<E: EventFields>(event: &E) -> StoreResult<Value> {
  let mut message = json!({"role": event_types::MODEL_FALLBACK_NOTICE});
  for key in
    [event_types::CONFIGURED_MODEL, event_types::SERVED_MODELS, event_types::FALLBACK_NOTICE_REASON]
  {
    if let Some(value) = event.field(key) {
      message[key] = value.to_owned_value();
    }
  }
  if let Some(content) = event.field("content").filter(|value| is_truthy(*value)) {
    message["content"] = content.to_owned_value();
    return Ok(message);
  }
  let configured = event
    .field(event_types::CONFIGURED_MODEL)
    .filter(|value| is_truthy(*value))
    .map(event_str)
    .unwrap_or_default();
  let served = join_strings(event.field(event_types::SERVED_MODELS), event_types::SERVED_MODELS)?;
  let reason = event
    .field(event_types::FALLBACK_NOTICE_REASON)
    .and_then(EventFields::as_str_field)
    .filter(|reason| !reason.is_empty())
    .unwrap_or("not reported");
  let subagent = event.field(event_types::FALLBACK_NOTICE_SUBAGENT).is_some_and(is_truthy);
  message["content"] = json!(if subagent {
    format!("A subagent was answered by {served} instead of {configured}. Reason: {reason}.")
  } else {
    format!("Answered by {served} instead of {configured} until this turn ends. Reason: {reason}.")
  });
  message[event_types::FALLBACK_NOTICE_SUBAGENT] = json!(subagent);
  Ok(message)
}

fn render_run_header<E: EventFields>(event: &E) -> StoreResult<Value> {
  let kind = event
    .field("kind")
    .filter(|value| is_truthy(*value))
    .map(event_str)
    .unwrap_or_else(|| "run".to_string());
  let backend = event
    .field(event_types::BACKEND_LABEL)
    .filter(|value| is_truthy(*value))
    .or_else(|| event.field("backend").filter(|value| is_truthy(*value)))
    .map(event_str)
    .unwrap_or_default();
  let state =
    event.field("state").filter(|value| is_truthy(*value)).map(event_str).unwrap_or_default();
  let state_word = if state == RunDisplayState::Withheld.as_str()
    && event.field("withheld").is_some_and(is_truthy)
  {
    format!("withheld · {}", event_str(event.field("withheld").expect("checked field")))
  } else if is_truthy(required_field(event, event_types::LAUNCH_FAILED)?) {
    "launch failed".to_string()
  } else {
    state.clone()
  };
  let mut parts = vec![format!("Run {kind}")];
  if !backend.is_empty() {
    parts.push(backend);
  }
  if !state_word.is_empty() {
    parts.push(state_word);
  }
  let tool_calls = event.field("tool_calls").filter(|value| !value.is_null());
  if let Some(tool_calls) = tool_calls {
    let count = event_int(tool_calls)
      .ok_or_else(|| StoreError::new("run header tool_calls must be an integer"))?;
    parts.push(if count == "1" {
      "1 tool call".to_string()
    } else {
      format!("{count} tool calls")
    });
  }
  Ok(json!({
    "role": "system",
    "kind": event_types::RUN_HEADER,
    "content": parts.join(" · "),
    (event_types::RUN_ID): event.field(event_types::RUN_ID).filter(|value| is_truthy(*value)).map(EventFields::to_owned_value).unwrap_or_else(|| json!("")),
    "state": state,
    "error": event.field("error").filter(|value| is_truthy(*value)).map(EventFields::to_owned_value).unwrap_or_else(|| json!("")),
    "tool_calls": event.field("tool_calls").map(EventFields::to_owned_value).unwrap_or(Value::Null),
    "launched": required_field(event, "launched")?.to_owned_value(),
    (event_types::LAUNCH_FAILED): required_field(event, event_types::LAUNCH_FAILED)?.to_owned_value(),
    (event_types::TASK_SPEC_REF): required_field(event, event_types::TASK_SPEC_REF)?.to_owned_value(),
    (event_types::LAUNCH_PROMPT_REF): required_field(event, event_types::LAUNCH_PROMPT_REF)?.to_owned_value(),
  }))
}

fn render_task_input_acknowledged<E: EventFields>(event: &E) -> StoreResult<Value> {
  let input_ids = join_strings(event.field(event_types::INPUT_IDS), event_types::INPUT_IDS)?;
  let mut content = format!("Task input(s) acknowledged as handled: {input_ids}");
  if event.field("note").is_some_and(is_truthy) {
    content.push_str(" — ");
    content.push_str(&event_str(event.field("note").expect("checked field")));
  }
  Ok(json!({"role": "system", "content": content.trim_end()}))
}

/// The content blocks of a message field.
///
/// A string's characters or an object's keys are iterated when `content` is not a list.
/// None of those values is a block object, so those shapes contribute no blocks. A scalar that
/// cannot be iterated still fails, while an assistant field treats a falsy value as empty,
/// because a falsy value is replaced by an empty list.
fn message_blocks<'a, E: EventFields>(
  content: Option<&'a E>,
  field: &str,
  falsy_is_empty: bool,
) -> StoreResult<Vec<&'a E>> {
  let Some(content) = content else {
    return Ok(Vec::new());
  };
  if falsy_is_empty && !is_truthy(content) {
    return Ok(Vec::new());
  }
  if let Some(items) = content.array_items() {
    return Ok(items.iter().collect());
  }
  if content.is_str() || content.is_object() {
    return Ok(Vec::new());
  }
  Err(StoreError::new(format!("{field} must be an array")))
}

fn extract_tool_result_text<E: EventFields>(block: &E) -> StoreResult<Value> {
  let raw = block.field("content");
  if let Some(parts) = raw.and_then(E::array_items) {
    let mut text = Vec::new();
    for part in parts {
      if part.field("type").and_then(EventFields::as_str_field) == Some("text") {
        let value = match part.field("text") {
          Some(value) => value
            .as_str_field()
            .ok_or_else(|| StoreError::new("tool-result text must be a string"))?,
          None => "",
        };
        text.push(value.to_string());
      }
    }
    return Ok(json!(text.join("\n")));
  }
  match raw {
    None => Ok(json!("")),
    Some(raw) if raw.is_str() => Ok(raw.to_owned_value()),
    Some(raw) => Ok(json!(event_str(raw))),
  }
}

/// Count the tool rows opened by these run events.
pub fn run_tool_call_count<E: EventFields>(events: &[&E]) -> usize {
  let mut unnamed = UnnamedPass::new("run_tool_call_count");
  events
    .iter()
    .map(|event| match ChatEventType::of(event.field("type").and_then(EventFields::as_str_field)) {
      ChatEventType::Assistant => run_assistant_tool_uses(*event)
        .iter()
        .filter(|block| {
          block.field("name").and_then(EventFields::as_str_field) != Some("ExitPlanMode")
        })
        .count(),
      ChatEventType::ToolUse => 1,
      ChatEventType::Unnamed(name) => {
        unnamed.note("event type", &name, record_id(*event));
        0
      }
      ChatEventType::DiscordReply
      | ChatEventType::SlackReply
      | ChatEventType::WebAskCheck
      | ChatEventType::ColdReadCheck
      | ChatEventType::DraftFailed
      | ChatEventType::DraftRegistered
      | ChatEventType::DraftSent
      | ChatEventType::DraftWithdrawn
      | ChatEventType::DraftHeld
      | ChatEventType::AutoReplySkipped
      | ChatEventType::AutoReplySeen
      | ChatEventType::AutoReplyHeld
      | ChatEventType::DiscordAck
      | ChatEventType::WebStatusConfirmed
      | ChatEventType::System
      | ChatEventType::ContextCompacted
      | ChatEventType::Result
      | ChatEventType::AgentMessage
      | ChatEventType::AssistantError
      | ChatEventType::BackendOverlayInactive
      | ChatEventType::BackendOverlayUndeclared
      | ChatEventType::BackendSwitched
      | ChatEventType::ChildReport
      | ChatEventType::CloneStart
      | ChatEventType::ContextCompactFailed
      | ChatEventType::HandlerResult
      | ChatEventType::MasterDone
      | ChatEventType::ModelFallbackNotice
      | ChatEventType::PromptChanged
      | ChatEventType::ResumeContextDropped
      | ChatEventType::RunDelivery
      | ChatEventType::RunFinished
      | ChatEventType::RunHeader
      | ChatEventType::RunLaunchWithheld
      | ChatEventType::RunStopRequested
      | ChatEventType::ScheduledRunSkipped
      | ChatEventType::ScheduledTrigger
      | ChatEventType::SessionAttached
      | ChatEventType::SessionRenamed
      | ChatEventType::TaskCloseRequested
      | ChatEventType::TaskClosed
      | ChatEventType::TaskCreated
      | ChatEventType::TaskDelegated
      | ChatEventType::TaskImported
      | ChatEventType::TaskInputAcknowledged
      | ChatEventType::ListenerMoved
      | ChatEventType::TaskReopened
      | ChatEventType::TaskTriggered
      | ChatEventType::Thinking
      | ChatEventType::ToolResult
      | ChatEventType::User
      | ChatEventType::WebReply
      | ChatEventType::WebReplyNotice
      | ChatEventType::WebReplyCheck
      | ChatEventType::WebStatus
      | ChatEventType::TurnHooks
      | ChatEventType::MessageSent
      | ChatEventType::ContinuationRan
      | ChatEventType::FeishuAck
      | ChatEventType::SlackAck
      | ChatEventType::InputDelivered
      | ChatEventType::ImproveFailed
      | ChatEventType::ImproveIterationCompleted
      | ChatEventType::Error
      | ChatEventType::Message
      | ChatEventType::Text
      | ChatEventType::QuotaFailover
      | ChatEventType::FeishuReply
      | ChatEventType::PolicyTableChanged
      | ChatEventType::WorkerSummary
      | ChatEventType::RunEnd
      | ChatEventType::RunError
      | ChatEventType::TaskReparented
      | ChatEventType::ClaudeAccountLoginRequired
      | ChatEventType::CommandLifecycle
      | ChatEventType::FeatureEvent
      | ChatEventType::RateLimitEvent
      | ChatEventType::Stream
      | ChatEventType::WebStatusSubtree
      | ChatEventType::AiTitle
      | ChatEventType::AtisLatch
      | ChatEventType::Attachment
      | ChatEventType::Command
      | ChatEventType::Context
      | ChatEventType::CostState
      | ChatEventType::FileHistorySnapshot
      | ChatEventType::FileWrite
      | ChatEventType::ImproveCompleted
      | ChatEventType::ImproveStopped
      | ChatEventType::LastPrompt
      | ChatEventType::Mode
      | ChatEventType::Observation
      | ChatEventType::PermissionMode
      | ChatEventType::PrLink
      | ChatEventType::QueueOperation
      | ChatEventType::Session
      | ChatEventType::Thought
      | ChatEventType::ToolProgress
      | ChatEventType::Untyped => 0,
    })
    .sum()
}

/// Return the newest tool row opened by these run events, with its preview and source timestamp.
pub fn run_last_tool<E: EventFields>(events: &[&E]) -> Option<Value> {
  let mut unnamed = UnnamedPass::new("run_last_tool");
  let newest_first = events.iter().rev();
  for event in newest_first {
    let call = match ChatEventType::of(event.field("type").and_then(EventFields::as_str_field)) {
      ChatEventType::Assistant => run_assistant_tool_uses(*event)
        .into_iter()
        .rev()
        .find(|block| {
          block.field("name").and_then(EventFields::as_str_field) != Some("ExitPlanMode")
        })
        .map(|block| {
          json!({
            "name": block.field("name").and_then(EventFields::as_str_field).unwrap_or(""),
            "input": block.field("input").map(EventFields::to_owned_value).unwrap_or(Value::Null),
          })
        }),
      ChatEventType::ToolUse => Some(json!({
        "name": event.field("name").and_then(EventFields::as_str_field).unwrap_or(""),
        "input": event.field("input").map(EventFields::to_owned_value).unwrap_or(Value::Null),
      })),
      ChatEventType::Unnamed(name) => {
        unnamed.note("event type", &name, record_id(*event));
        None
      }
      ChatEventType::DiscordReply
      | ChatEventType::SlackReply
      | ChatEventType::WebAskCheck
      | ChatEventType::ColdReadCheck
      | ChatEventType::DraftFailed
      | ChatEventType::DraftRegistered
      | ChatEventType::DraftSent
      | ChatEventType::DraftWithdrawn
      | ChatEventType::DraftHeld
      | ChatEventType::AutoReplySkipped
      | ChatEventType::AutoReplySeen
      | ChatEventType::AutoReplyHeld
      | ChatEventType::DiscordAck
      | ChatEventType::WebStatusConfirmed
      | ChatEventType::System
      | ChatEventType::ContextCompacted
      | ChatEventType::Result
      | ChatEventType::AgentMessage
      | ChatEventType::AssistantError
      | ChatEventType::BackendOverlayInactive
      | ChatEventType::BackendOverlayUndeclared
      | ChatEventType::BackendSwitched
      | ChatEventType::ChildReport
      | ChatEventType::CloneStart
      | ChatEventType::ContextCompactFailed
      | ChatEventType::HandlerResult
      | ChatEventType::MasterDone
      | ChatEventType::ModelFallbackNotice
      | ChatEventType::PromptChanged
      | ChatEventType::ResumeContextDropped
      | ChatEventType::RunDelivery
      | ChatEventType::RunFinished
      | ChatEventType::RunHeader
      | ChatEventType::RunLaunchWithheld
      | ChatEventType::RunStopRequested
      | ChatEventType::ScheduledRunSkipped
      | ChatEventType::ScheduledTrigger
      | ChatEventType::SessionAttached
      | ChatEventType::SessionRenamed
      | ChatEventType::TaskCloseRequested
      | ChatEventType::TaskClosed
      | ChatEventType::TaskCreated
      | ChatEventType::TaskDelegated
      | ChatEventType::TaskImported
      | ChatEventType::TaskInputAcknowledged
      | ChatEventType::ListenerMoved
      | ChatEventType::TaskReopened
      | ChatEventType::TaskTriggered
      | ChatEventType::Thinking
      | ChatEventType::ToolResult
      | ChatEventType::User
      | ChatEventType::WebReply
      | ChatEventType::WebReplyNotice
      | ChatEventType::WebReplyCheck
      | ChatEventType::WebStatus
      | ChatEventType::TurnHooks
      | ChatEventType::MessageSent
      | ChatEventType::ContinuationRan
      | ChatEventType::FeishuAck
      | ChatEventType::SlackAck
      | ChatEventType::InputDelivered
      | ChatEventType::ImproveFailed
      | ChatEventType::ImproveIterationCompleted
      | ChatEventType::Error
      | ChatEventType::Message
      | ChatEventType::Text
      | ChatEventType::QuotaFailover
      | ChatEventType::FeishuReply
      | ChatEventType::PolicyTableChanged
      | ChatEventType::WorkerSummary
      | ChatEventType::RunEnd
      | ChatEventType::RunError
      | ChatEventType::TaskReparented
      | ChatEventType::ClaudeAccountLoginRequired
      | ChatEventType::CommandLifecycle
      | ChatEventType::FeatureEvent
      | ChatEventType::RateLimitEvent
      | ChatEventType::Stream
      | ChatEventType::WebStatusSubtree
      | ChatEventType::AiTitle
      | ChatEventType::AtisLatch
      | ChatEventType::Attachment
      | ChatEventType::Command
      | ChatEventType::Context
      | ChatEventType::CostState
      | ChatEventType::FileHistorySnapshot
      | ChatEventType::FileWrite
      | ChatEventType::ImproveCompleted
      | ChatEventType::ImproveStopped
      | ChatEventType::LastPrompt
      | ChatEventType::Mode
      | ChatEventType::Observation
      | ChatEventType::PermissionMode
      | ChatEventType::PrLink
      | ChatEventType::QueueOperation
      | ChatEventType::Session
      | ChatEventType::Thought
      | ChatEventType::ToolProgress
      | ChatEventType::Untyped => None,
    };
    if let Some(call) = call {
      let tool = tool_preview(call);
      return Some(json!({
        "name": tool.get("name").cloned().unwrap_or_else(|| json!("")),
        "input": tool.get("input").cloned().unwrap_or(Value::Null),
        "timestamp": event.field("timestamp").map(EventFields::to_owned_value).unwrap_or(Value::Null),
      }));
    }
  }
  None
}

/// Return the newest non-empty result or assistant text and its source timestamp.
pub fn run_last_text<E: EventFields>(events: &[&E]) -> StoreResult<Option<Value>> {
  let mut unnamed = UnnamedPass::new("run_last_text");
  let newest_first = events.iter().enumerate().rev();
  for (position, event) in newest_first {
    match ChatEventType::of(event.field("type").and_then(EventFields::as_str_field)) {
      ChatEventType::Result => {
        if let Some(text) = event
          .field("result")
          .and_then(EventFields::as_str_field)
          .map(str::trim)
          .filter(|text| !text.is_empty())
        {
          return Ok(Some(json!({
            "text": text,
            "timestamp": event.field("timestamp").map(EventFields::to_owned_value).unwrap_or(Value::Null),
          })));
        }
      }
      ChatEventType::Assistant => {
        if assistant_row_text(*event)?.is_some_and(|text| !text.trim().is_empty()) {
          return run_last_assistant_text(&events[..=position]);
        }
      }
      ChatEventType::Unnamed(name) => unnamed.note("event type", &name, record_id(*event)),
      ChatEventType::DiscordReply
      | ChatEventType::SlackReply
      | ChatEventType::WebAskCheck
      | ChatEventType::ColdReadCheck
      | ChatEventType::DraftFailed
      | ChatEventType::DraftRegistered
      | ChatEventType::DraftSent
      | ChatEventType::DraftWithdrawn
      | ChatEventType::DraftHeld
      | ChatEventType::AutoReplySkipped
      | ChatEventType::AutoReplySeen
      | ChatEventType::AutoReplyHeld
      | ChatEventType::DiscordAck
      | ChatEventType::WebStatusConfirmed
      | ChatEventType::System
      | ChatEventType::ContextCompacted
      | ChatEventType::AgentMessage
      | ChatEventType::AssistantError
      | ChatEventType::BackendOverlayInactive
      | ChatEventType::BackendOverlayUndeclared
      | ChatEventType::BackendSwitched
      | ChatEventType::ChildReport
      | ChatEventType::CloneStart
      | ChatEventType::ContextCompactFailed
      | ChatEventType::HandlerResult
      | ChatEventType::MasterDone
      | ChatEventType::ModelFallbackNotice
      | ChatEventType::PromptChanged
      | ChatEventType::ResumeContextDropped
      | ChatEventType::RunDelivery
      | ChatEventType::RunFinished
      | ChatEventType::RunHeader
      | ChatEventType::RunLaunchWithheld
      | ChatEventType::RunStopRequested
      | ChatEventType::ScheduledRunSkipped
      | ChatEventType::ScheduledTrigger
      | ChatEventType::SessionAttached
      | ChatEventType::SessionRenamed
      | ChatEventType::TaskCloseRequested
      | ChatEventType::TaskClosed
      | ChatEventType::TaskCreated
      | ChatEventType::TaskDelegated
      | ChatEventType::TaskImported
      | ChatEventType::TaskInputAcknowledged
      | ChatEventType::ListenerMoved
      | ChatEventType::TaskReopened
      | ChatEventType::TaskTriggered
      | ChatEventType::Thinking
      | ChatEventType::ToolResult
      | ChatEventType::ToolUse
      | ChatEventType::User
      | ChatEventType::WebReply
      | ChatEventType::WebReplyNotice
      | ChatEventType::WebReplyCheck
      | ChatEventType::WebStatus
      | ChatEventType::TurnHooks
      | ChatEventType::MessageSent
      | ChatEventType::ContinuationRan
      | ChatEventType::FeishuAck
      | ChatEventType::SlackAck
      | ChatEventType::InputDelivered
      | ChatEventType::ImproveFailed
      | ChatEventType::ImproveIterationCompleted
      | ChatEventType::Error
      | ChatEventType::Message
      | ChatEventType::Text
      | ChatEventType::QuotaFailover
      | ChatEventType::FeishuReply
      | ChatEventType::PolicyTableChanged
      | ChatEventType::WorkerSummary
      | ChatEventType::RunEnd
      | ChatEventType::RunError
      | ChatEventType::TaskReparented
      | ChatEventType::ClaudeAccountLoginRequired
      | ChatEventType::CommandLifecycle
      | ChatEventType::FeatureEvent
      | ChatEventType::RateLimitEvent
      | ChatEventType::Stream
      | ChatEventType::WebStatusSubtree
      | ChatEventType::AiTitle
      | ChatEventType::AtisLatch
      | ChatEventType::Attachment
      | ChatEventType::Command
      | ChatEventType::Context
      | ChatEventType::CostState
      | ChatEventType::FileHistorySnapshot
      | ChatEventType::FileWrite
      | ChatEventType::ImproveCompleted
      | ChatEventType::ImproveStopped
      | ChatEventType::LastPrompt
      | ChatEventType::Mode
      | ChatEventType::Observation
      | ChatEventType::PermissionMode
      | ChatEventType::PrLink
      | ChatEventType::QueueOperation
      | ChatEventType::Session
      | ChatEventType::Thought
      | ChatEventType::ToolProgress
      | ChatEventType::Untyped => {}
    }
  }
  Ok(None)
}

/// Return the selected error text, its first line, its event position and timestamp.
pub fn run_cause<E: EventFields>(events: &[&E]) -> Option<(String, String, usize, String)> {
  for key in ["message", "content"] {
    let newest_indexed = events.iter().enumerate().rev();
    for (index, event) in newest_indexed {
      if event.field("type").and_then(EventFields::as_str_field) != Some(event_types::ERROR) {
        continue;
      }
      if let Some(text) = event
        .field(key)
        .and_then(EventFields::as_str_field)
        .map(str::trim)
        .filter(|text| !text.is_empty())
      {
        let first_line = text.split('\n').next().unwrap_or_default().to_string();
        let timestamp = event
          .field("timestamp")
          .filter(|value| is_truthy(*value))
          .map(|value| event_str(&value.to_owned_value()))
          .unwrap_or_default();
        return Some((text.to_string(), first_line, index, timestamp));
      }
    }
  }
  None
}

fn run_assistant_tool_uses<E: EventFields>(event: &E) -> Vec<&E> {
  event
    .field("message")
    .and_then(|message| message.field("content"))
    .and_then(EventFields::array_items)
    .into_iter()
    .flatten()
    .filter(|block| {
      block.field("type").and_then(EventFields::as_str_field) == Some(event_types::TOOL_USE)
    })
    .collect()
}

fn add_message_metadata<E: EventFields>(
  message: &mut Value,
  event: &E,
  index: usize,
  event_id: &str,
) -> StoreResult<()> {
  let message = message
    .as_object_mut()
    .ok_or_else(|| StoreError::new("event renderer must return a JSON object"))?;
  message.entry("timestamp".to_string()).or_insert_with(|| {
    event.field("timestamp").map(EventFields::to_owned_value).unwrap_or(Value::Null)
  });
  message.insert(event_types::EVENT_INDEX.to_string(), json!(index));
  message.insert("id".to_string(), json!(event_id));
  Ok(())
}

fn format_k_tokens<E: EventFields>(value: &E) -> StoreResult<String> {
  let count = match value.as_bool_field() {
    Some(flag) => f64::from(flag),
    None => value
      .as_f64_field()
      .ok_or_else(|| StoreError::new("compaction token count must be numeric"))?,
  };
  if count < 100_000.0 {
    Ok(format!("{:.1}k", count / 1000.0))
  } else {
    Ok(format!("{}k", (count / 1000.0).round_ties_even() as i64))
  }
}

fn model_note<E: EventFields>(event: &E) -> String {
  let Some(model) =
    event.field("model").and_then(EventFields::as_str_field).filter(|model| !model.is_empty())
  else {
    return String::new();
  };
  let family = model_id::family(Some(model));
  let mut chars = family.chars();
  let family = chars
    .next()
    .map_or_else(String::new, |first| first.to_uppercase().collect::<String>() + chars.as_str());
  format!("by {family}")
}

fn preferred_value<E: EventFields>(event: &E, primary: &str, fallback: &str) -> Value {
  event
    .field(primary)
    .filter(|value| is_truthy(*value))
    .or_else(|| event.field(fallback).filter(|value| is_truthy(*value)))
    .map(EventFields::to_owned_value)
    .unwrap_or_else(|| json!(""))
}

/// The member a delegation message shows. A delegation that names a pool shows its member only while the pool still
/// lists it, so a member the pool no longer lists shows none. A delegation without a pool shows its backend as it is.
fn delegated_member<E: EventFields>(backends: &BackendsConfig, event: &E) -> Value {
  let member = preferred_value(event, "backend", "resolved_backend");
  let pool = event
    .field(event_types::POOL)
    .filter(|value| is_truthy(*value))
    .and_then(EventFields::as_str_field);
  match (pool, member.as_str()) {
    (Some(pool), Some(member)) => {
      backends.display_pool_member(pool, member).map_or(Value::Null, |shown| json!(shown))
    }
    _ => member,
  }
}

fn string_default<E: EventFields>(event: &E, key: &str, default: &str) -> String {
  event.field(key).map_or_else(|| default.to_string(), event_str)
}

/// A label with the raw id after it, so a search for the id still finds the line. A label that is already the raw id
/// adds nothing.
fn label_with_id(label: &str, id: &str) -> String {
  if label == id { label.to_string() } else { format!("{label} ({id})") }
}

fn required_field<'a, E: EventFields>(event: &'a E, key: &str) -> StoreResult<&'a E> {
  event.field(key).ok_or_else(|| StoreError::new(format!("event renderer requires field {key}")))
}

/// Joins with `, `: an array joins its strings, while a string or object contributes its characters or keys.
fn join_strings<E: EventFields>(value: Option<&E>, field: &str) -> StoreResult<String> {
  let Some(value) = value.filter(|value| is_truthy(*value)) else {
    return Ok(String::new());
  };
  if let Some(text) = value.as_str_field() {
    return Ok(text.chars().map(String::from).collect::<Vec<_>>().join(", "));
  }
  if let Some(items) = value.array_items() {
    let mut parts = Vec::with_capacity(items.len());
    for item in items {
      parts.push(
        item
          .as_str_field()
          .ok_or_else(|| StoreError::new(format!("{field} entries must be strings")))?
          .to_string(),
      );
    }
    return Ok(parts.join(", "));
  }
  if value.is_object() {
    // The trait exposes no key iteration, so the object's keys come from an owned copy.
    let Value::Object(map) = value.to_owned_value() else { unreachable!("checked above") };
    return Ok(map.keys().cloned().collect::<Vec<_>>().join(", "));
  }
  Err(StoreError::new(format!("{field} must be an array, string or object")))
}

/// The integer a tool-call count reads as, for each JSON shape a count can carry.
fn event_int<E: EventFields>(value: &E) -> Option<String> {
  if let Some(flag) = value.as_bool_field() {
    return Some(if flag { "1" } else { "0" }.to_string());
  }
  if let Some(integer) = value.as_i64_field() {
    return Some(integer.to_string());
  }
  if let Some(unsigned) = value.as_u64_field() {
    return Some(unsigned.to_string());
  }
  if let Some(float) = value.as_f64_field().filter(|float| float.is_finite()) {
    let integer = float.trunc();
    return Some(if integer == 0.0 { "0".to_string() } else { format!("{integer:.0}") });
  }
  value.as_str_field().and_then(parse_int_string)
}

fn parse_int_string(value: &str) -> Option<String> {
  let (negative, digits) = int_text::int_digits(value)?;
  let digits = digits.trim_start_matches('0');
  if digits.is_empty() {
    return Some("0".to_string());
  }
  Some(if negative { format!("-{digits}") } else { digits.to_string() })
}

#[cfg(test)]
#[path = "aggregator_tests.rs"]
mod tests;
