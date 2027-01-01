//! The ACP codec: one agent turn as JSON-RPC requests on one session, read back into CharlieBot events.
//!
//! The turn's first prompt is the run's initial prompt. Each live message is a further `session/prompt` on the same
//! session. The codec reports three neutral signals to the runtime:
//!  - `Delivered`: the first error-free response after a message's write. An error response to the message's own
//!    request drops the message from this turn, so it waits for the next one.
//!  - `TurnEnded`: every request the codec wrote has been answered. The codec refuses any input after this point, so a
//!    message can never be written into a turn that has already ended.
//!  - usage: the turn's usage rides the `result` event that the turn end emits. Each response's usage is one request's
//!    own count (`outputTokens` already includes `thoughtTokens`, and counts are not running totals across requests), so
//!    the turn sums each response once.
//!
//! The agent streams its text and thinking in small chunks, and each CharlieBot event is one stored row. The codec holds
//! consecutive chunks of one kind as the open text and emits it as one event when something else closes it: a chunk of
//! the other kind, an update that emits an event, or the response to a prompt. An update that emits nothing, such as
//! `usage_update`, leaves it open. The first message text of each prompt's answer emits earlier: its first sentence,
//! read from the held text alone with no timer, becomes a row of its own as soon as the sentence completes, and the
//! rest of the run keeps the whole-row rule. A first text whose first sentence never completes closes like any other.
//! `sentence` says where a sentence ends.
//! When the same run of chunks goes on after that early row, with no event of the turn between them, its row is marked
//! `event_types::CONTINUES_TEXT`, so a reader joins the two into one answer.
//! A process that ends with no response leaves the text in the codec, and the follower takes it with `take_open_text`.
//! The open text lives in memory only: a restarted follower rebuilds it by reading the output before its cursor again.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{ErrorKind, Read};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use crate::acp::owed_initial::Owed;
pub use crate::acp::recovery::Continuation;
use crate::acp::recovery::{CONTINUE_PROMPT, Recovery};
use crate::acp::replayed_session;
use crate::acp::request::SessionSetup;
pub use crate::acp::request::{INITIALIZE_ID, SESSION_ID, SESSION_SETUP_ID, line_bytes};
use crate::acp::sentence::first_sentence_complete;
use crate::acp::{
  is_unknown_model_error, model_catalog_unavailable_message, session_loaded_models, session_update,
  tool_call_input, tool_call_raw_output,
};
use crate::event_builders::{make_error_event, make_result_event, make_text_event};
use anyhow::{Context, bail};
use charliebot_core::event_types;
use charliebot_services::acp_update::{
  AGENT_MESSAGE_CHUNK, TOOL_CALL, TOOL_CALL_UPDATE, chunk_text, update_kind,
};
use charliebot_services::acp_usage::{FIRST_PROMPT_ID, Usage};
use charliebot_services::midturn_delivery::{
  EncodedInput, MidturnCodec, MidturnSignal, Observed, OwedInitial,
};
use charliebot_store::run_records::RAW_LOG_NAME;
use serde_json::{Value, json};

/// The stream a chunk belongs to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ChunkKind {
  Message,
  Thought,
}

/// The open text: the chunks of one kind that no event has carried yet.
struct OpenText {
  kind: ChunkKind,
  text: String,
  /// The prompt whose answer this run is the first message text of, while its first sentence may still emit as a row
  /// of its own.
  first_sentence: Option<u64>,
  /// Whether this run goes on with the text of the early first-sentence row.
  continues: bool,
}

impl OpenText {
  /// The event that stores the run.
  fn event(&self) -> Value {
    let mut event = self.kind.event(&self.text);
    if self.continues {
      event[event_types::CONTINUES_TEXT] = json!(true);
    }
    event
  }
}

impl ChunkKind {
  /// The event that stores a whole run of chunks of this kind.
  fn event(self, text: &str) -> Value {
    match self {
      Self::Message => make_text_event(text),
      Self::Thought => json!({"type": event_types::THINKING, "content": text}),
    }
  }
}

/// The session the prompts go to. The handshake fills it before the first prompt is written.
pub type SharedSession = Arc<Mutex<Option<String>>>;

/// The events and usage delta of one `session/update` that a dialect reads itself.
#[derive(Default)]
pub struct DialectOutput {
  pub events: Vec<Value>,
  pub usage: Usage,
  /// Whether the update reports its prompt's failure, which the prompt's response then confirms.
  pub failed: bool,
}

/// An agent's own reading of its `session/update` kinds and prompt-response usage. `None` from `update` keeps the
/// codec's standard reading of that update. `counts_response_usage` decides whether a prompt response's `usage`
/// counts; the default counts it. `continuation` says how the session continues after a prompt rejected at `now`, with
/// `draw` in `[0, 1)` as the random part of a wait, or `None` when the rejection ends the prompt; the default recovers
/// nothing. `max_waits` is the most rate-limit waits in a row the session takes before a rejection ends its prompt;
/// the default is `provider_refusal::MAX_AUTOMATIC_RETRIES`.
pub trait AcpDialect: Send {
  fn update(&mut self, update: &Value) -> Option<DialectOutput>;
  fn counts_response_usage(&self) -> bool {
    true
  }
  fn continuation(&self, _error: &Value, _now: SystemTime, _draw: f64) -> Option<Continuation> {
    None
  }
  fn max_waits(&self) -> usize {
    crate::provider_refusal::MAX_AUTOMATIC_RETRIES
  }
}

/// The codec of one ACP session: the requests it wrote and the turn state their answers have moved.
pub struct AcpCodec {
  session: SharedSession,
  next_id: u64,
  /// True until the session response. The history that `session/load` replays comes before that response, and it is
  /// not this turn's output.
  replay_open: bool,
  /// Whether the session response advertised at least one available model.
  session_models_loaded: bool,
  /// Requests written and not yet answered.
  outstanding: BTreeSet<u64>,
  /// Input requests written and not yet delivered; the next error-free response delivers them.
  undelivered: Vec<u64>,
  /// The agent text since the prompt's latest tool call, keyed by the latest prompt id written when each chunk arrived.
  /// The turn's result is the final prompt's entry, so text before a tool call is narration and is not the answer.
  texts: BTreeMap<u64, String>,
  /// The open text: the chunks of one kind that no event has carried yet.
  open_text: Option<OpenText>,
  /// Prompts whose first message text already emitted its first sentence or closed without one.
  settled_first_texts: BTreeSet<u64>,
  /// Whether the last row is an early first-sentence row with no event of the turn after it, so a message run that
  /// opens now goes on with its text.
  after_early_row: bool,
  /// The highest prompt id whose response was error-free: it names the turn's final answer.
  final_prompt: Option<u64>,
  /// Whether the initial prompt, or the continuation that recovered it, was answered error-free: the turn's status.
  initial_succeeded: Option<bool>,
  /// Prompts a dialect marked failed: their responses end them like error responses, without a new error event.
  failed_prompts: BTreeSet<u64>,
  recovery: Recovery,
  usage: Usage,
  ended: bool,
  dialect: Option<Box<dyn AcpDialect>>,
  owed: Owed,
}

impl AcpCodec {
  /// A codec for the session the handshake fills into `session`.
  pub fn new(session: SharedSession) -> Self {
    Self { dialect: None, ..Self::with_dialect(session, None) }
  }

  /// A codec for the session the handshake fills into `session`, reading `session/update` kinds through `dialect`.
  pub fn with_dialect(session: SharedSession, dialect: Option<Box<dyn AcpDialect>>) -> Self {
    Self {
      session,
      next_id: FIRST_PROMPT_ID,
      replay_open: true,
      session_models_loaded: false,
      outstanding: BTreeSet::new(),
      undelivered: Vec::new(),
      texts: BTreeMap::new(),
      open_text: None,
      settled_first_texts: BTreeSet::new(),
      after_early_row: false,
      final_prompt: None,
      initial_succeeded: None,
      failed_prompts: BTreeSet::new(),
      recovery: Recovery::default(),
      usage: Usage::default(),
      ended: false,
      dialect,
      owed: Owed::default(),
    }
  }

  /// The session's setup request, which a resume sends again when the output holds no answer to the handshake's.
  pub fn set_session_setup(&mut self, setup: SessionSetup) {
    self.owed.setup = Some(setup);
  }

  /// The `session/prompt` line of one prompt id.
  fn prompt_line(&self, id: u64, text: &str) -> anyhow::Result<Vec<u8>> {
    let session_id = self.session.lock().expect("ACP session mutex is not poisoned");
    let session_id =
      session_id.as_deref().context("the ACP handshake has not set a session before a prompt")?;
    let request = json!({
      "jsonrpc": "2.0",
      "id": id,
      "method": "session/prompt",
      "params": {"sessionId": session_id, "prompt": [{"type": "text", "text": text}]},
    });
    Ok(line_bytes(&request))
  }

  /// Takes the next prompt id and records it as outstanding.
  fn next_prompt(&mut self) -> u64 {
    let id = self.next_id;
    self.next_id += 1;
    self.outstanding.insert(id);
    id
  }

  /// One output event of the agent: its translated events and neutral signals. `emit` is false while the codec
  /// rebuilds its state from output that was already projected.
  fn process(&mut self, raw: &Value, emit: bool) -> Observed {
    let mut events = Vec::new();
    let mut signals = Vec::new();
    if raw.get("method").and_then(Value::as_str).is_some() {
      if !self.replay_open
        && let Some(update) = session_update(raw)
      {
        let update_events = self.update(update);
        if emit {
          events.extend(update_events);
        }
      }
      return Observed { events, signals };
    }
    let Some(id) = raw.get("id").and_then(Value::as_u64) else {
      return Observed { events, signals };
    };
    let error = raw.get("error");
    if id == SESSION_ID {
      self.replay_open = false;
      // A `session/load` answer need not repeat the id: the session the handshake or a resume holds is the loaded one.
      let session_id = raw
        .pointer("/result/sessionId")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| self.session.lock().expect("ACP session mutex is not poisoned").clone());
      if error.is_none() {
        self.session_models_loaded = raw.get("result").is_some_and(session_loaded_models);
      }
      if error.is_none()
        && let Some(session_id) = &session_id
      {
        *self.session.lock().expect("ACP session mutex is not poisoned") = Some(session_id.clone());
      }
      if emit {
        match (error, session_id.as_deref()) {
          (None, Some(session_id)) => {
            events.push(json!({"type": event_types::SESSION_ATTACHED, "session_id": session_id}));
          }
          (Some(error), _) => events.push(error_event(error)),
          (None, None) => {
            events.push(make_error_event("the ACP session response carries no sessionId"))
          }
        }
      }
      return Observed { events, signals };
    }
    if id < FIRST_PROMPT_ID {
      if let (true, Some(error)) = (emit, error) {
        let event =
          if id == SESSION_SETUP_ID && !self.session_models_loaded && is_unknown_model_error(error)
          {
            make_error_event(&model_catalog_unavailable_message(error))
          } else {
            error_event(error)
          };
        events.push(event);
      }
      return Observed { events, signals };
    }
    if !self.outstanding.remove(&id) {
      return Observed { events, signals };
    }
    // A prompt's response ends its text, whether it succeeded, failed or is continued.
    let closed = self.close_text();
    self.after_early_row = false;
    if emit {
      events.extend(closed);
    }
    let continued = error.and_then(|error| {
      let dialect = self.dialect.as_deref()?;
      let max_waits = dialect.max_waits();
      let session = self.session.lock().expect("ACP session mutex is not poisoned");
      self
        .recovery
        .reject(&session, id, error, max_waits, |now, draw| dialect.continuation(error, now, draw))
    });
    let failed = self.failed_prompts.remove(&id);
    match error {
      // The request's message stays undelivered: the session holds it, and the continuation's answer delivers it.
      Some(_) if continued.is_some() => events.extend(continued.flatten().filter(|_| emit)),
      Some(error) => {
        if emit {
          events.push(error_event(error));
        }
        // The message this request carried stays out of this turn: it waits for the next turn.
        self.undelivered.retain(|undelivered| *undelivered != id);
        if id == FIRST_PROMPT_ID {
          self.initial_succeeded = Some(false);
        }
      }
      // A dialect-flagged failure ends its prompt like an error response, minus the error event the dialect emitted.
      None if failed => {
        self.undelivered.retain(|undelivered| *undelivered != id);
        if id == FIRST_PROMPT_ID {
          self.initial_succeeded = Some(false);
        }
      }
      None => {
        self.recovery.answered();
        if !self.undelivered.is_empty() {
          let keys = std::mem::take(&mut self.undelivered).iter().map(u64::to_string).collect();
          signals.push(MidturnSignal::Delivered(keys));
        }
        if self.dialect.as_ref().is_none_or(|dialect| dialect.counts_response_usage()) {
          self.usage.add_response(raw);
        }
        self.final_prompt = Some(self.final_prompt.map_or(id, |last| last.max(id)));
        if id == FIRST_PROMPT_ID
          || (self.initial_succeeded.is_none() && self.recovery.is_continuation(id))
        {
          self.initial_succeeded = Some(true);
        }
      }
    }
    if self.turn_may_end() && !self.ended {
      self.ended = true;
      let succeeded = self.initial_succeeded == Some(true);
      signals.push(MidturnSignal::TurnEnded { succeeded });
      if emit {
        events.push(self.result_event());
      }
    }
    Observed { events, signals }
  }

  /// Adds one chunk to the open text, and returns the events of the text it closes: the other kind's run first, then
  /// this run's own when its first sentence completes.
  fn hold_chunk(&mut self, kind: ChunkKind, text: &str) -> Vec<Value> {
    if text.is_empty() {
      return Vec::new();
    }
    let mut events = Vec::new();
    if self.open_text.as_ref().is_some_and(|open| open.kind == kind) {
      self.open_text.as_mut().expect("the open text was checked above").text.push_str(text);
    } else {
      if let Some(closed) = self.close_text() {
        events.push(closed);
      }
      let first_sentence = if kind == ChunkKind::Message {
        self.answering_prompt().filter(|prompt| !self.settled_first_texts.contains(prompt))
      } else {
        None
      };
      let continues = std::mem::take(&mut self.after_early_row) && kind == ChunkKind::Message;
      self.open_text = Some(OpenText { kind, text: text.to_string(), first_sentence, continues });
    }
    let sentence_done = match self.open_text.as_mut() {
      Some(open) if open.first_sentence.is_some() && first_sentence_complete(&open.text) => {
        open.first_sentence.take()
      }
      _ => None,
    };
    if let Some(prompt) = sentence_done {
      self.settled_first_texts.insert(prompt);
      if let Some(closed) = self.close_text() {
        events.push(closed);
      }
      self.after_early_row = true;
    }
    events
  }

  /// The event of the open text, which is then no longer held. A run that was a prompt's first message text settles the
  /// prompt whether or not its first sentence already emitted.
  fn close_text(&mut self) -> Option<Value> {
    let open = self.open_text.take()?;
    if let Some(prompt) = open.first_sentence {
      self.settled_first_texts.insert(prompt);
    }
    Some(open.event())
  }

  /// The prompt whose answer the agent is writing: the oldest request still unanswered, or `None` before the first.
  fn answering_prompt(&self) -> Option<u64> {
    self.outstanding.iter().next().copied()
  }

  /// `events` with the open text's event first, when there are events to order it against.
  fn after_text(&mut self, mut events: Vec<Value>) -> Vec<Value> {
    if !events.is_empty() {
      if let Some(text) = self.close_text() {
        events.insert(0, text);
      }
      self.after_early_row = false;
    }
    events
  }

  /// The events of one `session/update` notification, and the agent text it carries. A dialect that claims the
  /// update kind reads it itself and its usage delta joins the turn's.
  fn update(&mut self, update: &Value) -> Vec<Value> {
    // A tool call ends the text before it: the result carries only the answer after the turn's last tool call, as a
    // cc-* result does. The check runs before a dialect that claims the update reads it.
    if update_kind(update) == Some(TOOL_CALL)
      && let Some(latest) = self.latest_prompt()
    {
      self.recovery.answered();
      self.texts.remove(&latest);
    }
    if let Some(dialect) = self.dialect.as_mut()
      && let Some(output) = dialect.update(update)
    {
      if output.failed
        && let Some(prompt) = self.answering_prompt()
      {
        self.failed_prompts.insert(prompt);
      }
      if output.usage.input > 0 || output.usage.output > 0 {
        self.recovery.answered();
      }
      self.usage.add(&output.usage);
      return self.after_text(output.events);
    }
    let events = match update_kind(update) {
      Some(AGENT_MESSAGE_CHUNK) => {
        let text = chunk_text(update).unwrap_or_default();
        if let Some(latest) = self.latest_prompt() {
          self.texts.entry(latest).or_default().push_str(text);
        }
        return self.hold_chunk(ChunkKind::Message, text);
      }
      Some("agent_thought_chunk") => {
        let text = chunk_text(update).unwrap_or_default();
        return self.hold_chunk(ChunkKind::Thought, text);
      }
      Some(TOOL_CALL) => {
        let input = tool_call_input(update);
        vec![json!({
          "type": event_types::TOOL_USE,
          "id": update.get("toolCallId").cloned().unwrap_or(Value::Null),
          "name": update.get("name").cloned().unwrap_or(Value::Null),
          "input": input,
        })]
      }
      Some(TOOL_CALL_UPDATE) => {
        let status = update.get("status").and_then(Value::as_str);
        if !matches!(status, Some("completed" | "failed")) {
          return Vec::new();
        }
        let output = tool_call_raw_output(update);
        vec![json!({
          event_types::TOOL_USE_ID: update.get("toolCallId").cloned().unwrap_or(Value::Null),
          "type": event_types::TOOL_RESULT,
          "content": output,
          (event_types::IS_ERROR): status == Some("failed"),
        })]
      }
      _ => Vec::new(),
    };
    self.after_text(events)
  }

  /// The prompt id of the most recent prompt written, or `None` before the first one.
  fn latest_prompt(&self) -> Option<u64> {
    (self.next_id > FIRST_PROMPT_ID).then(|| self.next_id - 1)
  }

  /// The turn's result event: the final answer, which is the final prompt's text after its last tool call, and the
  /// summed usage.
  fn result_event(&self) -> Value {
    let answer = self.final_prompt.and_then(|id| self.texts.get(&id)).cloned().unwrap_or_default();
    let mut event = make_result_event(
      self.usage.input,
      self.usage.output,
      self.usage.cache_read,
      self.usage.cache_creation,
      json!(0),
      None,
    );
    event["result"] = json!(answer);
    if self.initial_succeeded != Some(true) {
      event[event_types::IS_ERROR] = json!(true);
    }
    event
  }
}

impl MidturnCodec for AcpCodec {
  fn encode_prompt(&mut self, prompt: &str) -> anyhow::Result<EncodedInput> {
    let id = self.next_id;
    let line = self.prompt_line(id, prompt)?;
    self.next_prompt();
    Ok(EncodedInput { key: id.to_string(), line })
  }

  fn encode_input(
    &mut self,
    _input_id: &str,
    content: &str,
  ) -> anyhow::Result<Option<EncodedInput>> {
    if self.ended {
      return Ok(None);
    }
    let id = self.next_id;
    let line = self.prompt_line(id, content)?;
    self.next_prompt();
    self.undelivered.push(id);
    Ok(Some(EncodedInput { key: id.to_string(), line }))
  }

  fn write_failed(&mut self, key: &str) {
    let id = key.parse::<u64>().expect("ACP prompt keys are JSON-RPC ids");
    self.outstanding.remove(&id);
    self.undelivered.retain(|undelivered| *undelivered != id);
    self.texts.remove(&id);
    self.failed_prompts.remove(&id);
  }

  fn observe(&mut self, raw: &Value) -> anyhow::Result<Observed> {
    Ok(self.process(raw, true))
  }

  fn restore_undelivered(&mut self, undelivered: &[String]) -> anyhow::Result<()> {
    let mut ids = undelivered
      .iter()
      .map(|key| {
        key
          .parse::<u64>()
          .with_context(|| format!("the undelivered write {key} is not a JSON-RPC id"))
      })
      .collect::<anyhow::Result<Vec<_>>>()?;
    ids.sort_unstable();
    self.undelivered = ids;
    Ok(())
  }

  fn take_system_input(&mut self) -> anyhow::Result<Option<EncodedInput>> {
    if !self.recovery.owed() || self.recovery.wait().is_some() {
      return Ok(None);
    }
    let id = self.next_id;
    let line = self.prompt_line(id, CONTINUE_PROMPT)?;
    self.next_prompt();
    self.recovery.written(id);
    Ok(Some(EncodedInput { key: id.to_string(), line }))
  }

  fn take_owed_initial(&mut self) -> Option<OwedInitial> {
    self.owed.pending.take()
  }

  fn restore_system_input(&mut self, key: &str) -> anyhow::Result<()> {
    let id = key
      .parse::<u64>()
      .with_context(|| format!("the input log names request {key}, not a JSON-RPC id"))?;
    self.recovery.restore(id);
    Ok(())
  }

  fn system_input_wait(&self) -> Option<SystemTime> {
    self.recovery.wait()
  }

  fn end_system_input_wait(&mut self) {
    self.recovery.end_wait();
  }

  fn take_open_text(&mut self) -> Vec<Value> {
    self.close_text().into_iter().collect()
  }

  fn turn_may_end(&self) -> bool {
    self.outstanding.is_empty() && !self.recovery.owed()
  }

  fn resume(
    &mut self,
    logged_keys: &[String],
    transport_dir: &Path,
    cursor: u64,
  ) -> anyhow::Result<()> {
    let raw_log = transport_dir.join(RAW_LOG_NAME);
    let output = read_output_before(&raw_log, u64::MAX)?;
    replayed_session::hold(&self.session, &output);
    let ids = logged_keys
      .iter()
      .map(|key| {
        key
          .parse::<u64>()
          .with_context(|| format!("the input log names request {key}, not a JSON-RPC id"))
      })
      .collect::<anyhow::Result<Vec<_>>>()?;
    let Some(&initial) = ids.first() else {
      self.owed.find(transport_dir, &output, &self.session)?;
      // The session response before the cursor ends the replayed history, else the resent prompt goes unheard.
      for raw in read_output_before(&raw_log, cursor)? {
        self.process(&raw, false);
      }
      return Ok(());
    };
    if initial != FIRST_PROMPT_ID {
      bail!("the input log's first request is {initial}, not the initial prompt {FIRST_PROMPT_ID}");
    }
    self.next_id = ids.iter().max().map_or(FIRST_PROMPT_ID, |max| (max + 1).max(FIRST_PROMPT_ID));
    self.outstanding = ids.iter().copied().collect();
    self.recovery.replay(&raw_log, &output)?;
    // The replayed answers take no delivery: `restore_undelivered` names the writes that still await one, because a
    // write logged after an answer before the cursor must not be claimed by that answer.
    // Output before the checkpoint was projected by the process that wrote it. Its requests and usage still count.
    for raw in read_output_before(&raw_log, cursor)? {
      self.process(&raw, false);
    }
    // Set after the replay: the history that `session/load` sends before its response must not join the open text.
    if cursor > 0 {
      self.replay_open = false;
    }
    Ok(())
  }
}

/// The error event of one JSON-RPC error object. Its `data`, when present, joins the message, so a classifier that
/// reads the event's message — a backend's `retry_after`, say — still sees the structured fields the agent reported.
fn error_event(error: &Value) -> Value {
  let Some(message) = error.get("message").and_then(Value::as_str) else {
    return make_error_event(&error.to_string());
  };
  let message = match error.get("data").filter(|data| !data.is_null()) {
    Some(data) => format!("{message}: {data}"),
    None => message.to_string(),
  };
  make_error_event(&message)
}

/// The JSON objects of the complete lines of `path` before byte `cursor`. A missing file has none, and a line that is
/// not JSON is skipped.
pub fn read_output_before(path: &Path, cursor: u64) -> anyhow::Result<Vec<Value>> {
  let mut file = match File::open(path) {
    Ok(file) => file,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
    Err(error) => {
      return Err(error).with_context(|| format!("reading the agent output {}", path.display()));
    }
  };
  let mut bytes = Vec::new();
  file
    .by_ref()
    .take(cursor)
    .read_to_end(&mut bytes)
    .with_context(|| format!("reading the agent output {}", path.display()))?;
  let complete = bytes.iter().rposition(|byte| *byte == b'\n').map_or(0, |end| end + 1);
  Ok(
    bytes[..complete]
      .split(|byte| *byte == b'\n')
      .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
      .collect(),
  )
}

#[cfg(test)]
mod tests {
  use super::*;

  mod first_sentence;

  fn codec() -> AcpCodec {
    let session: SharedSession = Arc::new(Mutex::new(Some("session-1".to_string())));
    let mut codec = AcpCodec::new(session);
    codec.process(
      &json!({"jsonrpc": "2.0", "id": SESSION_ID, "result": {"sessionId": "session-1"}}),
      true,
    );
    codec
  }

  fn catalog_codec(models: Option<Value>) -> AcpCodec {
    let session: SharedSession = Arc::new(Mutex::new(None));
    let mut codec = AcpCodec::new(session);
    let mut result = json!({"sessionId": "session-1"});
    if let Some(models) = models {
      result["models"] = json!({"availableModels": models});
    }
    codec.process(&json!({"jsonrpc": "2.0", "id": SESSION_ID, "result": result}), true);
    codec
  }

  fn response(id: u64, usage: Value) -> Value {
    json!({"jsonrpc": "2.0", "result": {"stopReason": "end_turn", "usage": usage}, "id": id})
  }

  fn chunk(text: &str) -> Value {
    json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "session-1",
      "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": text}}}})
  }

  fn tool_call(id: &str) -> Value {
    json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": "session-1",
      "update": {"sessionUpdate": "tool_call", "toolCallId": id, "name": "exec", "rawInput": {}}}})
  }

  fn usage(input: i64, output: i64, cached: i64) -> Value {
    json!({"inputTokens": input, "outputTokens": output, "cachedReadTokens": cached, "thoughtTokens": 0,
      "cachedWriteTokens": 0, "totalTokens": input + output + cached})
  }

  #[test]
  fn a_message_is_delivered_by_the_next_answer_and_the_turn_ends_on_the_last() {
    let mut codec = codec();
    let initial = codec.encode_prompt("Run the steps").unwrap();
    assert_eq!(initial.key, "4");
    let message =
      codec.encode_input("m2", "Also BRAVO1").unwrap().expect("the turn takes the message");
    assert_eq!(message.key, "5");

    codec.observe(&chunk("final BRAVO1")).unwrap();
    let answered_initial = codec.observe(&response(4, usage(100, 10, 5))).unwrap();
    assert_eq!(answered_initial.signals, vec![MidturnSignal::Delivered(vec!["5".to_string()])]);
    assert_eq!(
      answered_initial.events,
      vec![make_text_event("final BRAVO1")],
      "the answer to the superseded prompt closes its text and ends no turn"
    );

    let last = codec.observe(&response(5, usage(200, 20, 7))).unwrap();
    assert_eq!(last.signals, vec![MidturnSignal::TurnEnded { succeeded: true }]);
    let result = &last.events[0];
    assert_eq!(result["type"], event_types::RESULT);
    assert_eq!(result["result"], "final BRAVO1");
    assert_eq!(result["usage"][event_types::USAGE_INPUT_TOKENS], 300, "each response counts once");
    assert_eq!(result["usage"][event_types::USAGE_OUTPUT_TOKENS], 30);
    assert_eq!(result["usage"][event_types::USAGE_CACHE_READ_INPUT_TOKENS], 12);
    assert!(
      codec.encode_input("late", "Too late").unwrap().is_none(),
      "no input after the turn end"
    );
  }

  #[test]
  fn an_error_to_the_messages_own_request_leaves_the_message_for_the_next_turn() {
    let mut codec = codec();
    codec.encode_prompt("Run the steps").unwrap();
    codec.encode_input("m2", "Refused").unwrap().unwrap();
    let refused = codec
      .observe(&json!({"jsonrpc": "2.0", "id": 5, "error": {"code": -32000, "message": "nope"}}))
      .unwrap();
    assert_eq!(refused.events, vec![make_error_event("nope")]);
    assert!(refused.signals.is_empty());

    let answered = codec.observe(&response(4, usage(1, 1, 0))).unwrap();
    assert_eq!(
      answered.signals,
      vec![MidturnSignal::TurnEnded { succeeded: true }],
      "no delivery after the error"
    );
  }

  #[test]
  fn a_failed_write_is_not_acknowledged_by_an_earlier_prompt_response() {
    let mut codec = codec();
    codec.encode_prompt("Run the steps").unwrap();
    let failed = codec.encode_input("m2", "Not written").unwrap().unwrap();
    codec.write_failed(&failed.key);

    let answered = codec.observe(&response(4, usage(1, 1, 0))).unwrap();

    assert_eq!(answered.signals, vec![MidturnSignal::TurnEnded { succeeded: true }]);
    assert!(!answered.events.iter().any(|event| event["type"] == event_types::INPUT_DELIVERED));
  }

  #[test]
  fn an_error_to_the_initial_prompt_ends_the_turn_as_a_failure() {
    let mut codec = codec();
    codec.encode_prompt("Run the steps").unwrap();
    let failed = codec
      .observe(&json!({"jsonrpc": "2.0", "id": 4, "error": {"message": "quota exhausted"}}))
      .unwrap();
    assert_eq!(failed.signals, vec![MidturnSignal::TurnEnded { succeeded: false }]);
    assert_eq!(failed.events[0]["message"], "quota exhausted");
  }

  #[test]
  fn an_error_response_keeps_its_data_in_the_event_message() {
    let mut codec = codec();
    codec.encode_prompt("Run the steps").unwrap();
    let observed = codec
      .observe(&json!({"jsonrpc": "2.0", "id": 4, "error": {
        "code": -32000, "message": "nope", "data": {"detail": "because"}}}))
      .unwrap();
    assert_eq!(observed.events[0]["message"], "nope: {\"detail\":\"because\"}");
  }

  #[test]
  fn a_load_answer_without_a_session_id_attaches_the_held_session() {
    let session: SharedSession = Arc::new(Mutex::new(Some("held-session".to_string())));
    let mut codec = AcpCodec::new(session);
    let observed =
      codec.observe(&json!({"jsonrpc": "2.0", "id": SESSION_ID, "result": {"modes": {}}})).unwrap();
    assert_eq!(
      observed.events,
      vec![json!({"type": event_types::SESSION_ATTACHED, "session_id": "held-session"})]
    );
  }

  #[test]
  fn an_unknown_model_after_an_empty_catalog_becomes_temporary_unavailable() {
    let mut codec = catalog_codec(None);
    let observed = codec
      .observe(&json!({"jsonrpc": "2.0", "id": SESSION_SETUP_ID, "error": {
        "code": -32602, "message": "Unknown model ID: gemini-3.8-flash-low"
      }}))
      .unwrap();
    let message = observed.events[0]["message"].as_str().unwrap();
    assert!(message.contains("startup model catalog did not load"));
    assert!(message.contains("Unknown model ID: gemini-3.8-flash-low"));
    assert!(crate::temporary_unavailable::is_temporary_unavailable_error(message));
  }

  #[test]
  fn an_unknown_model_with_a_loaded_catalog_keeps_its_original_error() {
    let mut codec = catalog_codec(Some(json!([{"modelId": "gemini-3.8-flash-low"}])));
    let observed = codec
      .observe(&json!({"jsonrpc": "2.0", "id": SESSION_SETUP_ID, "error": {
        "code": -32602, "message": "Unknown model ID: gemini-3.8-flash-low"
      }}))
      .unwrap();
    assert_eq!(observed.events, vec![make_error_event("Unknown model ID: gemini-3.8-flash-low")]);
    assert!(!crate::temporary_unavailable::is_temporary_unavailable_error(
      observed.events[0]["message"].as_str().unwrap()
    ));
  }

  #[test]
  fn a_missing_catalog_does_not_change_a_successful_model_selection() {
    let mut codec = catalog_codec(None);
    let observed =
      codec.observe(&json!({"jsonrpc": "2.0", "id": SESSION_SETUP_ID, "result": {}})).unwrap();
    assert!(observed.events.is_empty());
  }

  #[test]
  fn a_session_authentication_refusal_keeps_its_original_error() {
    let mut codec = AcpCodec::new(Arc::new(Mutex::new(None)));
    let observed = codec
      .observe(&json!({"jsonrpc": "2.0", "id": SESSION_ID, "error": {
        "code": -32000, "message": "Authentication required"
      }}))
      .unwrap();
    assert_eq!(observed.events[0]["message"], "Authentication required");
    assert!(!crate::temporary_unavailable::is_temporary_unavailable_error(
      observed.events[0]["message"].as_str().unwrap()
    ));
  }

  #[test]
  fn history_replayed_before_the_session_response_is_not_this_turn() {
    let session: SharedSession = Arc::new(Mutex::new(Some("session-1".to_string())));
    let mut codec = AcpCodec::new(session);
    let replayed = codec.observe(&chunk("old answer")).unwrap();
    assert!(replayed.events.is_empty());
    codec.process(
      &json!({"jsonrpc": "2.0", "id": SESSION_ID, "result": {"sessionId": "session-1"}}),
      true,
    );
    codec.encode_prompt("Next").unwrap();
    codec.observe(&chunk("new answer")).unwrap();
    assert_eq!(codec.take_open_text(), vec![make_text_event("new answer")]);
  }

  #[test]
  fn a_resumed_codec_rebuilds_its_requests_from_the_output_before_the_cursor() {
    let dir = tempfile::tempdir().unwrap();
    let before = format!("{}\n", response(4, usage(10, 1, 0)));
    let after = format!("{}\n", response(5, usage(20, 2, 0)));
    std::fs::write(dir.path().join(RAW_LOG_NAME), format!("{before}{after}")).unwrap();

    let session: SharedSession = Arc::new(Mutex::new(Some("session-1".to_string())));
    let mut codec = AcpCodec::new(session);
    codec.resume(&["4".to_string(), "5".to_string()], dir.path(), before.len() as u64).unwrap();
    assert_eq!(codec.next_id, 6, "ids continue after the largest logged id");
    // The answer to the initial prompt came before the checkpoint, after message 5 was written: it delivered message 5,
    // and the process that wrote it projected that event, so the chat records message 5 as delivered.
    codec.restore_undelivered(&[]).unwrap();
    let last = codec.observe(&response(5, usage(20, 2, 0))).unwrap();
    assert_eq!(last.signals, vec![MidturnSignal::TurnEnded { succeeded: true }]);
    assert_eq!(
      last.events[0]["usage"][event_types::USAGE_INPUT_TOKENS],
      30,
      "the answer before the checkpoint counts"
    );
  }

  #[test]
  fn a_restart_delivers_a_write_the_chat_does_not_record_on_the_next_answer() {
    let dir = tempfile::tempdir().unwrap();
    // The answer to request 4 came before the checkpoint and delivered request 5, which the chat records. Request 6 was
    // logged after that answer, so the replay must not claim it.
    let before = format!("{}\n", response(4, usage(10, 1, 0)));
    std::fs::write(dir.path().join(RAW_LOG_NAME), &before).unwrap();

    let session: SharedSession = Arc::new(Mutex::new(Some("session-1".to_string())));
    let mut codec = AcpCodec::new(session);
    codec
      .resume(&["4".to_string(), "5".to_string(), "6".to_string()], dir.path(), before.len() as u64)
      .unwrap();
    codec.restore_undelivered(&["6".to_string()]).unwrap();
    let answered = codec.observe(&response(5, usage(20, 2, 0))).unwrap();
    assert_eq!(answered.signals, vec![MidturnSignal::Delivered(vec!["6".to_string()])]);
  }

  #[test]
  fn output_tokens_are_not_double_counted_with_thought_tokens() {
    let mut codec = codec();
    codec.encode_prompt("Think").unwrap();
    let ended = codec
      .observe(&response(
        4,
        json!({"inputTokens": 100, "outputTokens": 196, "cachedReadTokens": 20, "thoughtTokens": 108,
          "cachedWriteTokens": 0, "totalTokens": 316}),
      ))
      .unwrap();
    assert_eq!(ended.events[0]["usage"][event_types::USAGE_OUTPUT_TOKENS], 196);
    assert_eq!(ended.events[0][event_types::IS_ERROR], Value::Null);
  }

  #[test]
  fn an_errored_initial_prompt_marks_the_result_as_error() {
    let mut codec = codec();
    codec.encode_prompt("Fail").unwrap();
    let failed =
      codec.observe(&json!({"jsonrpc": "2.0", "id": 4, "error": {"message": "bad"}})).unwrap();
    let result = failed.events.iter().find(|event| event["type"] == event_types::RESULT).unwrap();
    assert_eq!(result[event_types::IS_ERROR], json!(true));
  }

  /// A preamble before a tool call streams as text, and the result carries only the answer after the tool call. Its
  /// first sentence is a row of its own as soon as the sentence completes, before the tool call.
  #[test]
  fn the_result_is_the_text_after_the_last_tool_call() {
    let mut codec = codec();
    codec.encode_prompt("Check the codec").unwrap();
    let preamble = codec.observe(&chunk("I will check the codec.")).unwrap();
    assert_eq!(preamble.events, vec![make_text_event("I will check the codec.")]);
    let call = codec.observe(&tool_call("call-1")).unwrap();
    assert!(call.events.iter().all(|event| event["type"] == event_types::TOOL_USE));
    codec.observe(&chunk("The codec is ")).unwrap();
    codec.observe(&chunk("fine.")).unwrap();
    let ended = codec.observe(&response(4, usage(1, 1, 0))).unwrap();
    assert_eq!(ended.signals, vec![MidturnSignal::TurnEnded { succeeded: true }]);
    assert_eq!(ended.events[0], make_text_event("The codec is fine."));
    assert_eq!(ended.events[1]["type"], event_types::RESULT);
    assert_eq!(ended.events[1]["result"], "The codec is fine.");
  }

  #[test]
  fn resume_at_cursor_zero_discards_session_load_replay_until_session_response() {
    let dir = tempfile::tempdir().unwrap();
    let session: SharedSession = Arc::new(Mutex::new(Some("session-1".to_string())));
    let mut codec = AcpCodec::new(session);
    codec.resume(&["4".to_string()], dir.path(), 0).unwrap();
    assert!(codec.observe(&chunk("history replay")).unwrap().events.is_empty());
    codec
      .observe(&json!({"jsonrpc": "2.0", "id": SESSION_ID, "result": {"sessionId": "session-1"}}))
      .unwrap();
    codec.observe(&chunk("live answer")).unwrap();
    assert_eq!(codec.take_open_text(), vec![make_text_event("live answer")]);
  }

  fn update(update: Value) -> Value {
    json!({"jsonrpc": "2.0", "method": "session/update",
      "params": {"sessionId": "session-1", "update": update}})
  }

  fn thought(text: &str) -> Value {
    update(
      json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": text}}),
    )
  }

  #[test]
  fn a_run_of_chunks_is_one_row_that_closes_before_the_next_action() {
    let mut codec = codec();
    codec.encode_prompt("Check").unwrap();
    let thinking = |text: &str| json!({"type": event_types::THINKING, "content": text});
    let mut rows = Vec::new();
    for notification in [
      thought("Let me "),
      thought("look."),
      chunk("I will "),
      update(json!({"sessionUpdate": "usage_update", "used": 1, "size": 2})),
      chunk("check."),
      tool_call("call-1"),
    ] {
      rows.extend(codec.observe(&notification).unwrap().events);
    }
    assert_eq!(rows[..2], [thinking("Let me look."), make_text_event("I will check.")]);
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[2]["type"], event_types::TOOL_USE);
  }

  #[test]
  fn text_open_at_a_prompt_response_or_a_failed_turn_is_stored_once() {
    for answer in [
      response(4, usage(1, 1, 0)),
      json!({"jsonrpc": "2.0", "id": 4, "error": {"message": "quota exhausted"}}),
    ] {
      let mut codec = codec();
      codec.encode_prompt("Check").unwrap();
      codec.observe(&chunk("Half ")).unwrap();
      codec.observe(&chunk("done")).unwrap();
      let ended = codec.observe(&answer).unwrap();
      assert_eq!(ended.events[0], make_text_event("Half done"));
      let texts = ended.events.iter().filter(|event| event["type"] == event_types::ASSISTANT);
      assert_eq!(texts.count(), 1);
      assert!(codec.take_open_text().is_empty());
    }
  }

  #[test]
  fn a_codec_resumed_within_a_run_of_chunks_keeps_each_chunk_once() {
    let dir = tempfile::tempdir().unwrap();
    let session_answer =
      json!({"jsonrpc": "2.0", "id": SESSION_ID, "result": {"sessionId": "session-1"}});
    let before = [chunk("replayed history"), session_answer, chunk("Said before "), chunk("the ")]
      .iter()
      .map(|line| format!("{line}\n"))
      .collect::<String>();
    std::fs::write(dir.path().join(RAW_LOG_NAME), &before).unwrap();

    let session: SharedSession = Arc::new(Mutex::new(Some("session-1".to_string())));
    let mut codec = AcpCodec::new(session);
    codec.resume(&["4".to_string()], dir.path(), before.len() as u64).unwrap();
    let sentence = codec.observe(&chunk("restart.")).unwrap();
    assert_eq!(sentence.events, vec![make_text_event("Said before the restart.")]);
    let ended = codec.observe(&response(4, usage(1, 1, 0))).unwrap();
    assert_eq!(ended.events[0]["type"], event_types::RESULT);
    assert_eq!(ended.events[0]["result"], "Said before the restart.");
  }
}
