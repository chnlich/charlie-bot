//! The current turn's record: the events since the previous `master_done`, the inputs the running run received, and
//! the bounded text a `settle` cold read reads.
//!
//! The turn boundary and the last input are the ones the turn-end checks read: [`split_turn`] stamps `received_at` on
//! each input the running run's record names, and `turn_hooks::read_log` builds `status-reread`'s `TurnInput` through
//! it. [`turn_text`] renders the same turn as one line per event with its time, applying the shared cut and bound.

use charliebot_core::continued_text::continues_text;
use charliebot_core::event_types::{
  MASTER_DONE, TASK_CLOSE_REQUESTED, TOOL_RESULT, TOOL_USE, USER, WEB_REPLY, WEB_STATUS,
  WEB_STATUS_CHANGED, WEB_STATUS_CONFIRMED,
};
use charliebot_core::text_repr::{self, JsonStyle};
use charliebot_services::FeatureContext;
use charliebot_store::metadata::UtcDateTime;
use charliebot_store::reply_order;
use charliebot_store::{CompactValue, SharedChatEvent};
use serde_json::{Value, json};

/// The content characters one tool call or tool result keeps before it is cut.
pub const TURN_TEXT_CUT: usize = 1_000;
/// The characters a cut event keeps from its start.
pub const TURN_TEXT_HEAD: usize = 700;
/// The characters a cut event keeps from its end.
pub const TURN_TEXT_TAIL: usize = 300;
/// The most content characters the turn text carries; the bound drops the oldest tool events first.
pub const TURN_TEXT_BOUND: usize = 32_000;
/// The field [`split_turn`] stamps on each input event of a turn: the moment the running run received the input.
pub const RECEIVED_AT_FIELD: &str = "received_at";
/// The key under which a reply-check response hands the CLI the turn record ([`turn_text`] or
/// [`thread_reply_turn_text`]).
pub const TURN_TEXT_FIELD: &str = "turn_text";

/// The time prefix of one line: the first 19 characters of the event's timestamp.
const TIMESTAMP_CHARS: usize = 19;

/// The JSON style of a status payload and a tool input, as Python's `json.dumps` writes it.
const PYTHON_JSON: JsonStyle = JsonStyle {
  ensure_ascii: false,
  sort_keys: false,
  item_separator: ", ",
  key_separator: ": ",
  indent: None,
};

/// The session's current turn: the events since the previous `master_done`, with `received_at` on each input the
/// running run received.
pub fn current_turn(features: &FeatureContext, session_id: &str) -> anyhow::Result<Vec<Value>> {
  let loaded = features.store.load_chat_events_shared_sync(session_id)?;
  split_turn(features, session_id, loaded.as_slice())
}

/// [`current_turn`] over a log the caller already loaded. Only the events after the last `master_done` are converted
/// to values; the events before it stay in their compact form.
pub fn split_turn(
  features: &FeatureContext,
  session_id: &str,
  loaded: &[SharedChatEvent],
) -> anyhow::Result<Vec<Value>> {
  let receipts = reply_order::running_receipts(&features.store, session_id, loaded)?;
  let start = loaded
    .iter()
    .rposition(|event| event.get("type").and_then(CompactValue::as_str) == Some(MASTER_DONE))
    .map_or(0, |index| index + 1);
  let mut turn = values_from(loaded, start);
  for event in &mut turn {
    let Some(id) = event["id"].as_str() else { continue };
    if let Some(receipt) = receipts.iter().find(|receipt| receipt.input_event_id == id) {
      event[RECEIVED_AT_FIELD] = json!(receipt.at.to_str());
    }
  }
  Ok(turn)
}

/// The time of the newest status set or confirm recorded before the current turn: the timestamp of the last
/// `web_status` or `web_status_confirmed` event before the last `master_done`. A log with no `master_done`, or with no
/// such event before it, has none.
pub fn status_checked_before_turn(loaded: &[SharedChatEvent]) -> Option<String> {
  let type_of =
    |event: &SharedChatEvent| event.get("type").and_then(CompactValue::as_str).map(str::to_string);
  let start = loaded.iter().rposition(|event| type_of(event).as_deref() == Some(MASTER_DONE))?;
  let event = loaded[..start]
    .iter()
    .rfind(|event| matches!(type_of(event).as_deref(), Some(WEB_STATUS | WEB_STATUS_CONFIRMED)))?;
  event.get("timestamp").and_then(CompactValue::as_str).map(str::to_string)
}

/// The events from `start` on, each converted to a value. A reader that needs only a log's tail converts that tail and
/// leaves the events before it in their compact form.
pub fn values_from(loaded: &[SharedChatEvent], start: usize) -> Vec<Value> {
  loaded[start..].iter().map(|event| event.as_ref().to_value()).collect()
}

/// The moment of the turn's last input: the last event `received_at` the running run stamped. A turn with no input
/// event has no moment, and its checks look back to the previous `master_done` instead.
pub fn last_input_at(turn: &[Value]) -> Option<UtcDateTime> {
  let index = last_received_index(turn)?;
  UtcDateTime::parse(turn[index][RECEIVED_AT_FIELD].as_str()?).ok()
}

/// The index of the turn's last event that the running run stamped `received_at` on: its last input.
pub fn last_received_index(turn: &[Value]) -> Option<usize> {
  turn.iter().rposition(|event| event[RECEIVED_AT_FIELD].is_string())
}

/// The user message that woke the turn: the content of the turn's first input when that input is a user message. `None`
/// when another kind of input woke the turn, or the turn has no input.
pub fn waking_user_message(turn: &[Value]) -> Option<String> {
  let first = turn.iter().find(|event| event[RECEIVED_AT_FIELD].is_string())?;
  (first["type"].as_str() == Some(USER)).then(|| input_body(first))
}

/// The kind of one rendered entry. A tool entry is droppable when the text exceeds the bound.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
  Tool,
  Core,
}

/// One rendered entry: its kind, the `[time] kind` prefix, its body, and the body's content characters.
struct Entry {
  kind: Kind,
  prefix: String,
  body: String,
  content: usize,
}

impl Entry {
  fn new(kind: Kind, prefix: String, body: String) -> Self {
    let content = body.chars().count();
    Self { kind, prefix, body, content }
  }

  fn extend_body(&mut self, more: &str) {
    self.content += more.chars().count();
    self.body.push_str(more);
  }

  /// The tool entry with its body cut to the head and tail when it is over the cut length.
  fn cut_tool(prefix: String, body: String) -> Self {
    let (body, content) = cut(&body);
    Self { kind: Kind::Tool, prefix, body, content }
  }

  fn line(&self) -> String {
    format!("{}{}", self.prefix, self.body)
  }
}

/// The body cut to its first 700 and last 300 characters with the cut size marked, and the remaining content
/// characters. A body within the cut length stays whole.
fn cut(body: &str) -> (String, usize) {
  let chars: Vec<char> = body.chars().collect();
  if chars.len() <= TURN_TEXT_CUT {
    return (body.to_string(), chars.len());
  }
  let head: String = chars[..TURN_TEXT_HEAD].iter().collect();
  let tail: String = chars[chars.len() - TURN_TEXT_TAIL..].iter().collect();
  let removed = chars.len() - TURN_TEXT_HEAD - TURN_TEXT_TAIL;
  (format!("{head}[... {removed} chars cut ...]{tail}"), TURN_TEXT_HEAD + TURN_TEXT_TAIL)
}

/// The `[time] ` prefix of one event's lines.
fn time_prefix(event: &Value) -> String {
  let timestamp = event["timestamp"].as_str().unwrap_or_default();
  let at = timestamp.chars().take(TIMESTAMP_CHARS).collect::<String>();
  format!("[{at}] ")
}

/// The turn's text: one line per event with its time. The inputs that woke the turn, the agent's text, its tool calls
/// and their results, its web replies, each stored status payload, and the status-confirmation and close-request
/// control events are kept; `turn_hooks`, thinking, `system`, telemetry events and cold-read records are left out. The
/// bound cuts a long tool call or result and drops the oldest tool entries until the text fits, then cuts the retained
/// entries the same way when they alone overflow it.
pub fn turn_text(turn: &[Value]) -> String {
  let lines = bound(turn_entries(turn, ToolBodies::Cut));
  lines.join("\n")
}

/// The turn's text for the thread reply's cold read: the same entries, but a tool call or result keeps its whole body
/// while the record fits the bound. Past the bound the longest tool bodies are cut first, each with the cut mark; the
/// oldest tool entries drop only when every tool body is already cut and the record still does not fit.
pub fn thread_reply_turn_text(turn: &[Value]) -> String {
  let lines = bound_whole(turn_entries(turn, ToolBodies::Whole));
  lines.join("\n")
}

/// How [`turn_entries`] renders a tool body.
#[derive(Clone, Copy)]
enum ToolBodies {
  /// Each body is cut to its head and tail at the cut length when the entry is built.
  Cut,
  /// Each body stays whole; the bound cuts the longest first.
  Whole,
}

/// The turn's entries, chronological, with each tool body rendered as `bodies` says.
fn turn_entries(turn: &[Value], bodies: ToolBodies) -> Vec<Entry> {
  let mut entries = Vec::new();
  // The entry of the newest agent text, which a continued row extends.
  let mut answer: Option<usize> = None;
  for event in turn {
    let at = time_prefix(event);
    let event_type = event["type"].as_str().unwrap_or_default();
    if event.get(RECEIVED_AT_FIELD).is_some_and(Value::is_string) {
      entries.push(Entry::new(Kind::Core, format!("{at}{event_type}: "), input_body(event)));
      continue;
    }
    match event_type {
      "assistant" => {
        for block in blocks(event) {
          match block["type"].as_str() {
            Some("text") => {
              if let Some(text) = block["text"].as_str().filter(|text| !text.is_empty()) {
                match answer.filter(|_| continues_text(event)) {
                  Some(index) => entries[index].extend_body(text),
                  None => {
                    answer = Some(entries.len());
                    entries.push(Entry::new(Kind::Core, format!("{at}agent: "), text.to_string()));
                  }
                }
              }
            }
            Some("tool_use") => {
              let name = block["name"].as_str().unwrap_or_default();
              let input = text_repr::json_dumps(&block["input"], &PYTHON_JSON);
              entries.push(tool_entry(bodies, format!("{at}tool call {name}: "), input));
            }
            _ => {}
          }
        }
      }
      "user" => {
        for block in blocks(event) {
          if block["type"] == "tool_result" {
            entries.push(tool_entry(
              bodies,
              format!("{at}tool result: "),
              text_of(&block["content"]),
            ));
          }
        }
      }
      // The flat events a streaming backend emits: the ACP dialect's `tool_use`/`tool_result` rows and the older
      // builders' `make_tool_use_event`/`make_tool_result_event` share the wrapped shapes' rendering.
      TOOL_USE => {
        let name = event["name"].as_str().unwrap_or_default();
        let input = text_repr::json_dumps(&event["input"], &PYTHON_JSON);
        entries.push(tool_entry(bodies, format!("{at}tool call {name}: "), input));
      }
      TOOL_RESULT => {
        entries.push(tool_entry(bodies, format!("{at}tool result: "), text_of(&event["content"])));
      }
      WEB_REPLY => entries.push(Entry::new(
        Kind::Core,
        format!("{at}web reply: "),
        event["content"].as_str().unwrap_or_default().to_string(),
      )),
      WEB_STATUS => {
        let payload = text_repr::json_dumps(&event[WEB_STATUS], &PYTHON_JSON);
        let changed = text_repr::json_dumps(&event[WEB_STATUS_CHANGED], &PYTHON_JSON);
        entries.push(Entry::new(
          Kind::Core,
          format!("{at}web_status "),
          format!("{payload} changed {changed}"),
        ));
      }
      WEB_STATUS_CONFIRMED | TASK_CLOSE_REQUESTED => {
        entries.push(Entry::new(Kind::Core, at, event_type.to_string()));
      }
      _ => {}
    }
  }
  entries
}

/// The text an input event carries: its content, or a child report's summary.
pub fn input_body(event: &Value) -> String {
  if let Some(content) = event["content"].as_str() {
    return content.to_string();
  }
  if let Some(summary) = event["summary"].as_str() {
    return summary.to_string();
  }
  String::new()
}

/// The tool entry for `bodies`: cut at the cut length, or whole for the bound to cut longest-first.
fn tool_entry(bodies: ToolBodies, prefix: String, body: String) -> Entry {
  match bodies {
    ToolBodies::Cut => Entry::cut_tool(prefix, body),
    ToolBodies::Whole => Entry::new(Kind::Tool, prefix, body),
  }
}

/// The content blocks of an assistant or user event.
fn blocks(event: &Value) -> &[Value] {
  match event["message"]["content"].as_array() {
    Some(blocks) => blocks,
    None => &[],
  }
}

/// The text of one tool result's content: a string, the joined texts of its blocks, or its JSON.
fn text_of(content: &Value) -> String {
  match content {
    Value::String(text) => text.clone(),
    Value::Array(items) => {
      items.iter().filter_map(|item| item["text"].as_str()).collect::<Vec<_>>().join("")
    }
    other => text_repr::json_dumps(other, &PYTHON_JSON),
  }
}

/// The entries under the bound: drop the oldest tool entries until the content fits, then cut the retained entries
/// over the cut length when they alone still overflow it. A dropped run is marked at the top.
fn bound(entries: Vec<Entry>) -> Vec<String> {
  let size = entries.iter().map(|entry| entry.content).sum();
  bound_tail(entries, size)
}

/// The entries under the bound with whole tool bodies: while the content overflows, cut the longest tool body still
/// over the cut length, then hand the entries to [`bound_tail`].
fn bound_whole(mut entries: Vec<Entry>) -> Vec<String> {
  let mut size: usize = entries.iter().map(|entry| entry.content).sum();
  while size > TURN_TEXT_BOUND {
    let Some(index) = entries
      .iter()
      .enumerate()
      .filter(|(_, entry)| entry.kind == Kind::Tool && entry.content > TURN_TEXT_CUT)
      .max_by_key(|(_, entry)| entry.content)
      .map(|(index, _)| index)
    else {
      break;
    };
    let (body, content) = cut(&entries[index].body);
    size -= entries[index].content - content;
    entries[index].body = body;
    entries[index].content = content;
  }
  bound_tail(entries, size)
}

/// Drop the oldest tool entries until `size` fits the bound, cut the retained core entries over the cut length when
/// they alone still overflow it, and render the lines with a dropped run marked at the top.
fn bound_tail(mut entries: Vec<Entry>, mut size: usize) -> Vec<String> {
  let mut dropped = 0;
  let mut dropped_chars = 0;
  while size > TURN_TEXT_BOUND {
    let Some(index) = entries.iter().position(|entry| entry.kind == Kind::Tool) else { break };
    size -= entries[index].content;
    dropped_chars += entries[index].content;
    dropped += 1;
    entries.remove(index);
  }
  if size > TURN_TEXT_BOUND {
    let core_entries = entries.iter_mut().filter(|entry| entry.kind == Kind::Core);
    for entry in core_entries {
      if entry.body.chars().count() > TURN_TEXT_CUT {
        let (body, content) = cut(&entry.body);
        entry.body = body;
        entry.content = content;
      }
    }
  }
  let mut lines = Vec::new();
  if dropped > 0 {
    lines.push(format!("[{dropped} oldest tool events cut, {dropped_chars} content chars]"));
  }
  lines.extend(entries.iter().map(Entry::line));
  lines
}

#[cfg(test)]
mod tests {
  use serde_json::json;

  use super::*;
  use crate::test_fixtures;

  fn turn(events: Vec<Value>) -> Vec<Value> {
    events
      .into_iter()
      .enumerate()
      .map(|(index, mut event)| {
        event["timestamp"] = json!(format!("2026-01-01T00:00:{index:02}Z"));
        event
      })
      .collect()
  }

  fn user(content: &str) -> Value {
    json!({"type": "user", "id": "u1", "content": content, "received_at": "2026-01-01T00:00:00Z"})
  }

  #[test]
  fn the_status_time_is_the_newest_set_or_confirm_before_the_turn() {
    let log = |events: Vec<Value>| -> Vec<SharedChatEvent> {
      turn(events)
        .iter()
        .map(|event| std::sync::Arc::new(CompactValue::from_value(event)))
        .collect()
    };
    let set = json!({"type": "web_status", "id": "s1"});
    let confirm = json!({"type": "web_status_confirmed", "id": "c1"});
    let done = json!({"type": "master_done", "id": "d1"});
    let stamp = |index: usize| Some(format!("2026-01-01T00:00:{index:02}Z"));

    // A confirm after the set is the newer command, and a set after the confirm is.
    let confirmed = log(vec![set.clone(), confirm.clone(), done.clone(), user("q")]);
    assert_eq!(status_checked_before_turn(&confirmed), stamp(1));
    let set_again = log(vec![confirm.clone(), done.clone(), set.clone(), done.clone(), user("q")]);
    assert_eq!(status_checked_before_turn(&set_again), stamp(2));
    // A command of the current turn does not count, in a later turn or in the session's first.
    let in_turn = log(vec![set.clone(), done.clone(), user("q"), confirm.clone()]);
    assert_eq!(status_checked_before_turn(&in_turn), stamp(0));
    assert_eq!(status_checked_before_turn(&log(vec![user("q"), set])), None);
    assert_eq!(status_checked_before_turn(&log(vec![user("q"), done, confirm])), None);
  }

  #[test]
  fn the_text_keeps_the_inputs_and_drops_the_hook_thinking_system_and_cold_read_lines() {
    let events = turn(vec![
      user("the question"),
      json!({"type": "thinking", "id": "t1", "thinking": "hmm"}),
      json!({"type": "system", "id": "s1", "content": "telemetry"}),
      json!({"type": "turn_hooks", "id": "h1", "results": []}),
      json!({"type": "cold_read_check", "id": "c1", "name": "reply"}),
      json!({"type": "web_reply_check", "id": "c2"}),
      json!({"type": "web_ask_check", "id": "c3"}),
      json!({"type": "assistant", "id": "a1", "message": {"content": [{"type": "text", "text": "the answer"}]}}),
    ]);

    assert_eq!(
      turn_text(&events),
      "[2026-01-01T00:00:00] user: the question\n[2026-01-01T00:00:07] agent: the answer"
    );
  }

  #[test]
  fn a_tool_call_and_a_tool_result_render_with_their_time() {
    let events = turn(vec![
      user("go"),
      json!({"type": "assistant", "id": "a1", "message": {"content": [
        {"type": "tool_use", "name": "Bash", "input": {"command": "ls"}},
      ]}}),
      json!({"type": "user", "id": "u2", "message": {"content": [
        {"type": "tool_result", "content": [{"type": "text", "text": "a\nb"}]},
      ]}}),
    ]);

    let text = turn_text(&events);
    assert!(text.contains("[2026-01-01T00:00:01] tool call Bash: {\"command\": \"ls\"}"), "{text}");
    assert!(text.contains("[2026-01-01T00:00:02] tool result: a\nb"), "{text}");
  }

  #[test]
  fn flat_tool_events_render_like_their_wrapped_shapes() {
    let events = turn(vec![
      user("go"),
      json!({"type": "tool_use", "id": "call-1", "name": "exec", "input": {"command": "ls"}}),
      json!({"type": "tool_result", "tool_use_id": "call-1", "tool_name": "exec", "content": "a\nb",
        "is_error": false}),
    ]);

    let text = turn_text(&events);
    assert!(text.contains("[2026-01-01T00:00:01] tool call exec: {\"command\": \"ls\"}"), "{text}");
    assert!(text.contains("[2026-01-01T00:00:02] tool result: a\nb"), "{text}");
  }

  #[test]
  fn a_long_flat_tool_result_is_cut_to_its_head_and_tail_with_the_size_marked() {
    let body = "a".repeat(1_500);
    let events = turn(vec![
      user("go"),
      json!({"type": "tool_result", "tool_use_id": "call-1", "tool_name": "exec", "content": body,
        "is_error": false}),
    ]);

    let removed = 1_500 - TURN_TEXT_HEAD - TURN_TEXT_TAIL;
    let expected = format!(
      "[2026-01-01T00:00:01] tool result: {}[... {removed} chars cut ...]{}",
      "a".repeat(TURN_TEXT_HEAD),
      "a".repeat(TURN_TEXT_TAIL),
    );
    assert!(turn_text(&events).contains(&expected), "{}", turn_text(&events));
  }

  #[test]
  fn a_long_tool_body_is_cut_to_its_head_and_tail_with_the_size_marked() {
    let body = "a".repeat(1_500);
    let event = json!({"type": "assistant", "id": "a1", "timestamp": "2026-01-01T00:00:00Z", "message": {"content": [
      {"type": "tool_use", "name": "Read", "input": body},
    ]}});
    let rendered = text_repr::json_dumps(&json!(body), &PYTHON_JSON);
    let removed = rendered.chars().count() - TURN_TEXT_CUT;
    let text = turn_text(&[event]);
    assert!(text.contains(&format!("[... {removed} chars cut ...]")), "{text}");
    assert!(
      text.contains(&"a".repeat(TURN_TEXT_HEAD - 1)),
      "the head keeps 699 of the 1,500 characters: {text}"
    );
    assert!(
      text.contains(&"a".repeat(TURN_TEXT_TAIL)),
      "the tail keeps its 300 characters: {text}"
    );
    assert!(
      !text.contains(&"a".repeat(TURN_TEXT_CUT)),
      "no run reaches the 1,000-character cut: {text}"
    );
  }

  #[test]
  fn the_bound_drops_the_oldest_tool_entries_first() {
    let mut events = vec![user("go")];
    for index in 0..40 {
      events.push(json!({"type": "user", "id": format!("r{index}"), "message": {"content": [
        {"type": "tool_result", "content": [{"type": "text", "text": "x".repeat(900)}]},
      ]}}));
    }
    let events = turn(events);
    let text = turn_text(&events);
    assert!(text.starts_with("[5 oldest tool events cut, 4500 content chars]"), "{text}");
    assert!(text.contains("user: go"), "the input stays");
  }

  #[test]
  fn the_bound_drops_the_oldest_flat_tool_rows_first() {
    let mut events = vec![user("go")];
    for index in 0..40 {
      events.push(json!({"type": "tool_result", "tool_use_id": format!("call-{index}"),
        "tool_name": "exec", "content": "x".repeat(900), "is_error": false}));
    }
    let text = turn_text(&turn(events));
    assert!(text.starts_with("[5 oldest tool events cut, 4500 content chars]"), "{text}");
    assert!(text.contains("user: go"), "the input stays: {text}");
  }

  #[test]
  fn the_bound_cuts_the_retained_entries_only_when_they_alone_overflow_it() {
    let mut events = vec![user(&"q".repeat(33_000))];
    events.push(json!({"type": "user", "id": "r0", "message": {"content": [
      {"type": "tool_result", "content": [{"type": "text", "text": "x".repeat(900)}]},
    ]}}));
    let text = turn_text(&turn(events));
    assert!(text.starts_with('['), "the dropped tool run is marked first: {text}");
    assert!(text.contains("[... "), "the retained input is cut: {text}");
  }

  #[test]
  fn the_thread_reply_text_keeps_each_tool_body_whole_while_the_record_fits() {
    let events = turn(vec![
      user("go"),
      json!({"type": "tool_result", "tool_use_id": "call-1", "tool_name": "exec",
        "content": "a".repeat(1_500), "is_error": false}),
    ]);

    let text = thread_reply_turn_text(&events);
    assert!(text.contains(&"a".repeat(1_500)), "{text}");
    assert!(!text.contains("chars cut"), "{text}");
  }

  #[test]
  fn the_thread_reply_text_cuts_the_longest_tool_bodies_first_until_the_record_fits() {
    let events = turn(vec![
      user("go"),
      json!({"type": "tool_result", "tool_use_id": "call-1", "tool_name": "exec",
        "content": "a".repeat(30_000), "is_error": false}),
      json!({"type": "tool_result", "tool_use_id": "call-2", "tool_name": "exec",
        "content": "b".repeat(25_000), "is_error": false}),
      json!({"type": "tool_result", "tool_use_id": "call-3", "tool_name": "exec",
        "content": "c".repeat(10_000), "is_error": false}),
    ]);

    let text = thread_reply_turn_text(&events);
    assert!(text.contains(&format!("[... {} chars cut ...]", 30_000 - TURN_TEXT_CUT)), "{text}");
    assert!(text.contains(&format!("[... {} chars cut ...]", 25_000 - TURN_TEXT_CUT)), "{text}");
    assert!(text.contains(&"c".repeat(10_000)), "the shortest body stays whole: {text}");
    assert!(!text.contains(&"a".repeat(TURN_TEXT_CUT)), "{text}");
    assert!(!text.contains(&"b".repeat(TURN_TEXT_CUT)), "{text}");
    assert!(!text.contains("oldest tool events cut"), "no entry drops: {text}");
    assert!(text.chars().count() < TURN_TEXT_BOUND + 1_000, "the record fits the bound: {text}");
  }

  #[test]
  fn the_thread_reply_text_drops_the_oldest_tool_entries_after_every_body_is_cut() {
    let mut events = vec![user("go")];
    for index in 0..35 {
      events.push(json!({"type": "tool_result", "tool_use_id": format!("call-{index}"),
        "tool_name": "exec", "content": "x".repeat(2_000), "is_error": false}));
    }

    let text = thread_reply_turn_text(&turn(events));
    assert!(text.starts_with("[4 oldest tool events cut, 4000 content chars]"), "{text}");
    assert!(text.contains("user: go"), "the input stays: {text}");
    assert!(text.contains("[... 1000 chars cut ...]"), "the kept bodies show their cut: {text}");
  }

  #[test]
  fn a_status_payload_renders_as_its_stored_json() {
    let events = turn(vec![
      json!({"type": "web_status", "id": "s1", "web_status": {"goal": "Ship", "now": null},
      "web_status_changed": ["goal"]}),
    ]);
    let text = turn_text(&events);
    assert!(
      text.contains(r#"web_status {"goal": "Ship", "now": null} changed ["goal"]"#),
      "{text}"
    );
  }

  #[test]
  fn the_last_input_time_is_the_last_received_stamp() {
    let events = turn(vec![
      user("first"),
      json!({"type": "child_report", "id": "c1", "summary": "done", "received_at": "2026-01-01T00:00:05Z"}),
    ]);
    assert_eq!(last_input_at(&events).unwrap().to_str(), "2026-01-01T00:00:05Z");
    assert!(last_input_at(&[json!({"type": "assistant", "id": "a1"})]).is_none());
  }

  async fn append_all(features: &FeatureContext, session_id: &str, events: Vec<Value>) {
    for event in events {
      features.store.append_chat_event(session_id, event).await.unwrap();
    }
  }

  async fn turn_now(features: &FeatureContext, session_id: &str) -> Vec<Value> {
    let loaded = features.store.load_chat_events_shared_sync(session_id).unwrap();
    split_turn(features, session_id, loaded.as_slice()).unwrap()
  }

  /// The turn is the events after the last `master_done`, as the log holds them. The fixture events carry their
  /// timestamps, so the expected values are exact; the session's creation event is the first event of each log.
  #[tokio::test]
  async fn split_turn_returns_the_events_after_the_last_master_done() {
    let home = tempfile::tempdir().unwrap();
    let features = test_fixtures::claude_features(
      &home.path().join("home"),
      &test_fixtures::claude_config(None),
    );
    let turns = test_fixtures::manager_session(
      &features,
      "split-turn-turns",
      "fable",
      None,
      "cc-split-turns",
    )
    .await;
    let plain = test_fixtures::manager_session(
      &features,
      "split-turn-plain",
      "fable",
      None,
      "cc-split-plain",
    )
    .await;

    // A log with no master_done: the turn is the whole log, which holds the session's creation event and the events
    // appended after it.
    let mut expected = turn_now(&features, &plain.id).await;
    let p1 =
      json!({"type": "user", "id": "p1", "timestamp": "2026-01-01T00:00:01Z", "content": "start"});
    let p2 = json!({"type": "assistant", "id": "p2", "timestamp": "2026-01-01T00:00:02Z",
      "message": {"content": [{"type": "text", "text": "reply"}]}});
    append_all(&features, &plain.id, vec![p1.clone(), p2.clone()]).await;
    expected.extend([p1, p2]);
    assert_eq!(turn_now(&features, &plain.id).await, expected);

    // Several master_done events: the turn is the events after the last one. A tool round and an event without a
    // type sit inside the earlier turns.
    let t1 =
      json!({"type": "user", "id": "t1", "timestamp": "2026-01-01T00:01:01Z", "content": "first"});
    let m1 = json!({"type": MASTER_DONE, "id": "m1", "timestamp": "2026-01-01T00:01:02Z"});
    let t2 =
      json!({"type": "user", "id": "t2", "timestamp": "2026-01-01T00:01:03Z", "content": "second"});
    let bare = json!({"id": "bare", "timestamp": "2026-01-01T00:01:04Z"});
    let t3 = json!({"type": "assistant", "id": "t3", "timestamp": "2026-01-01T00:01:05Z", "message": {"content": [
      {"type": "tool_use", "name": "Bash", "input": {"command": "ls"}},
    ]}});
    let m2 = json!({"type": MASTER_DONE, "id": "m2", "timestamp": "2026-01-01T00:01:06Z"});
    let t4 =
      json!({"type": "user", "id": "t4", "timestamp": "2026-01-01T00:01:07Z", "content": "third"});
    let t5 = json!({"type": "assistant", "id": "t5", "timestamp": "2026-01-01T00:01:08Z",
      "message": {"content": [{"type": "text", "text": "answer"}]}});
    append_all(&features, &turns.id, vec![t1, m1, t2, bare, t3, m2, t4.clone(), t5.clone()]).await;
    assert_eq!(turn_now(&features, &turns.id).await, [t4, t5]);

    // A log that ends in master_done: the turn is empty.
    let m3 = json!({"type": MASTER_DONE, "id": "m3", "timestamp": "2026-01-01T00:01:09Z"});
    append_all(&features, &turns.id, vec![m3]).await;
    assert!(turn_now(&features, &turns.id).await.is_empty());

    // Only the event type ends a turn: an input whose text reads master_done stays in the turn.
    let t6 = json!({"type": "user", "id": "t6", "timestamp": "2026-01-01T00:01:10Z", "content": MASTER_DONE});
    append_all(&features, &turns.id, vec![t6.clone()]).await;
    assert_eq!(turn_now(&features, &turns.id).await, [t6]);
  }

  #[test]
  fn a_continued_row_is_one_agent_entry() {
    let events = [
      json!({"type": "assistant", "timestamp": "t1", "message": {"content": [{"type": "text", "text": "First sentence."}]}}),
      json!({"type": "assistant", "timestamp": "t2", "continues_text": true,
      "message": {"content": [{"type": "text", "text": " The rest."}]}}),
    ];
    let text = turn_text(&events);
    assert!(text.contains("First sentence. The rest."), "{text}");
  }
}
