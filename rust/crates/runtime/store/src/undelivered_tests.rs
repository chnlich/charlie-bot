//! The placement of a message that no turn received, on the live feed and on a page load. Turn A is `run-1` and turn B is
//! `run-2`; `late` arrives while A runs. Each turn starts with an attach event or with a Claude `init` row.

use std::collections::HashMap;
use std::sync::Arc;

use charliebot_core::config::BackendsConfig;
use serde_json::{Value, json};

use crate::aggregator::MessageAggregator;
use crate::for_you::is_for_you_row;
use crate::hooks::{EventRenderer, EventRenderers};
use crate::projection::events_to_messages;
use crate::store::test_support::compact_events;

fn renderers() -> EventRenderers {
  let web_reply: Arc<dyn EventRenderer> = Arc::new(|event: &Value| {
    Ok(Some(
      json!({"role": "web_reply", "content": event.get("content").cloned().unwrap_or(Value::Null)}),
    ))
  });
  EventRenderers {
    by_type: HashMap::from([("web_reply".to_string(), web_reply)]),
    ..Default::default()
  }
}

fn attach() -> Value {
  json!({"type": "session_attached", "session_id": "s-1"})
}

fn init() -> Value {
  json!({"type": "system", "subtype": "init", "session_id": "s-1"})
}

fn user(id: &str) -> Value {
  json!({"type": "user", "id": id, "content": id, "timestamp": "2026-12-17T10:00:00Z"})
}

/// A step of a turn that is not its reply: an assistant text row, which is the turn's first output.
fn output(name: &str) -> Value {
  json!({"type": "assistant", "message": {"id": name, "role": "assistant", "content": [
    {"type": "text", "text": name}]}})
}

fn reply(id: &str) -> Value {
  json!({"type": "web_reply", "id": id, "content": id})
}

fn delivered_by(input_id: &str, run_id: &str) -> Value {
  json!({"type": "input_delivered", "input_event_id": input_id, "run_id": run_id})
}

fn done(run_id: &str) -> Value {
  json!({"type": "master_done", "run_id": run_id})
}

/// The six shapes of the Claude report, each with the For You order that both paths must give. Turn B follows turn A
/// and receives `late` in every shape. B's delivery row comes after A ends, as a run takes its input only after the
/// run before it has ended.
fn shapes(start: fn() -> Value) -> Vec<(&'static str, Vec<Value>, Vec<&'static str>)> {
  let b_receives_late =
    || vec![start(), delivered_by("late", "run-2"), reply("reply-b"), done("run-2")];
  let settled = vec!["ask", "reply-a", "late", "reply-b"];
  let mut mid_work = vec![
    user("ask"),
    start(),
    output("1"),
    user("late"),
    output("2"),
    reply("reply-a"),
    done("run-1"),
  ];
  mid_work.extend(b_receives_late());
  let mut with_other_receipts = vec![
    user("ask"),
    start(),
    user("earlier"),
    delivered_by("earlier", "run-1"),
    output("1"),
    user("late"),
    output("2"),
    reply("reply-a"),
    done("run-1"),
  ];
  with_other_receipts.extend(b_receives_late());
  let mut after_last_output =
    vec![user("ask"), start(), output("1"), reply("reply-a"), user("late"), done("run-1")];
  after_last_output.extend(b_receives_late());
  let mut before_output =
    vec![user("ask"), start(), user("late"), output("1"), reply("reply-a"), done("run-1")];
  before_output.extend(b_receives_late());
  let mut before_output_with_receipt = vec![
    user("ask"),
    start(),
    user("late"),
    delivered_by("ask", "run-1"),
    output("1"),
    reply("reply-a"),
    done("run-1"),
  ];
  before_output_with_receipt.extend(b_receives_late());
  let delivered_to_b_mid_work = vec![
    user("ask"),
    start(),
    output("1"),
    user("late"),
    output("2"),
    reply("reply-a"),
    done("run-1"),
    start(),
    output("b1"),
    delivered_by("late", "run-2"),
    reply("reply-b"),
    done("run-2"),
  ];
  vec![
    ("mid-work, A replies later", mid_work, settled.clone()),
    (
      "mid-work, A has receipts for other messages",
      with_other_receipts,
      vec!["ask", "earlier", "reply-a", "late", "reply-b"],
    ),
    ("after A's last output", after_last_output, settled.clone()),
    ("before A's first output, A has no receipt", before_output, settled.clone()),
    ("before A's first output, A has a receipt", before_output_with_receipt, settled.clone()),
    ("mid-work, B's receipt comes during A", delivered_to_b_mid_work, settled),
  ]
}

fn page_load(events: &[Value]) -> Vec<Value> {
  events_to_messages(&compact_events(events), 0, renderers(), BackendsConfig::default()).unwrap()
}

/// The frames of the live feed, in the order the append path broadcasts them.
pub(crate) fn live_frames(events: &[Value]) -> Vec<Value> {
  let mut aggregator =
    MessageAggregator::with_renderers(0, false, renderers(), BackendsConfig::default());
  events
    .iter()
    .enumerate()
    .flat_map(|(index, event)| aggregator.feed_at_absolute(event, index).unwrap())
    .collect()
}

/// The messages of the live feed: each frame applied in the order the append path broadcasts it.
pub(crate) fn live_messages(events: &[Value]) -> Vec<Value> {
  let mut messages: Vec<Value> = Vec::new();
  for frame in live_frames(events) {
    match frame["type"].as_str() {
      Some("message") => messages.push(frame["message"].clone()),
      Some("message_update") => {
        let id = &frame["message"]["id"];
        let position = messages.iter().rposition(|message| &message["id"] == id).unwrap();
        messages[position] = frame["message"].clone();
      }
      Some("message_move") => {
        let position = messages.iter().rposition(|message| message["id"] == frame["id"]).unwrap();
        let moved = messages.remove(position);
        messages.push(moved);
      }
      _ => {}
    }
  }
  messages
}

pub(crate) fn moved_ids(events: &[Value]) -> Vec<Value> {
  live_frames(events)
    .iter()
    .filter(|frame| frame["type"] == "message_move")
    .map(|frame| frame["id"].clone())
    .collect()
}

/// The user rows, the replies and the separator of a page load or a live feed, in order.
fn placed_rows(messages: &[Value]) -> Vec<Value> {
  messages.iter().filter(|message| message["role"] != "assistant").cloned().collect()
}

pub(crate) fn for_you_ids(messages: &[Value]) -> Vec<Value> {
  messages
    .iter()
    .filter(|message| is_for_you_row(message))
    .map(|message| message["id"].clone())
    .collect()
}

/// Asserts that the live feed and a page load give the same placed rows and For You rows, and returns the For You ids
/// of the page load. Assistant rows are not compared: a page load folds a turn's steps into its answer row.
fn same_on_both_paths(events: &[Value]) -> Vec<Value> {
  let loaded = page_load(events);
  let live = live_messages(events);
  assert_eq!(
    placed_rows(&loaded),
    placed_rows(&live),
    "the live feed and a page load place the rows alike"
  );
  assert_eq!(
    for_you_ids(&loaded),
    for_you_ids(&live),
    "the live feed and a page load give the For You rows alike"
  );
  for_you_ids(&loaded)
}

fn ids(names: &[&str]) -> Vec<Value> {
  names.iter().map(|name| json!(name)).collect()
}

#[test]
fn the_six_shapes_give_the_same_order_on_both_paths_for_claude_turns() {
  for (shape, events, expected) in shapes(init) {
    assert_eq!(same_on_both_paths(&events), ids(&expected), "shape: {shape}");
  }
}

#[test]
fn the_six_shapes_give_the_same_order_on_both_paths_for_attached_turns() {
  for (shape, events, expected) in shapes(attach) {
    assert_eq!(same_on_both_paths(&events), ids(&expected), "shape: {shape}");
  }
}

#[test]
fn a_second_init_row_in_a_turn_does_not_restart_its_interval() {
  let events = vec![
    user("ask"),
    init(),
    user("late"),
    init(),
    output("1"),
    reply("reply-a"),
    done("run-1"),
    init(),
    delivered_by("late", "run-2"),
    reply("reply-b"),
    done("run-2"),
  ];
  assert_eq!(same_on_both_paths(&events), ids(&["ask", "reply-a", "late", "reply-b"]));
  assert_eq!(moved_ids(&events), vec![json!("late")]);
}

#[test]
fn a_second_attach_row_in_a_turn_does_not_restart_its_interval() {
  // A pending-wake continuation of the same run attaches again before the run's master_done.
  let events = vec![
    user("ask"),
    attach(),
    user("late"),
    attach(),
    output("1"),
    reply("reply-a"),
    done("run-1"),
    attach(),
    delivered_by("late", "run-2"),
    reply("reply-b"),
    done("run-2"),
  ];
  assert_eq!(same_on_both_paths(&events), ids(&["ask", "reply-a", "late", "reply-b"]));
  assert_eq!(moved_ids(&events), vec![json!("late")]);
}

#[test]
fn a_claude_turn_without_a_run_id_keeps_its_order() {
  let events = vec![
    user("ask"),
    init(),
    user("late"),
    output("1"),
    reply("reply-a"),
    json!({"type": "master_done"}),
  ];
  assert_eq!(same_on_both_paths(&events), ids(&["ask", "late", "reply-a"]));
  assert!(moved_ids(&events).is_empty());
}

#[test]
fn a_claude_turn_whose_old_master_done_names_inputs_without_a_run_id_keeps_its_order() {
  // Logs written before `run_id` on `master_done` name their inputs, so the input ids alone do not tell them apart.
  let events = vec![
    user("ask"),
    init(),
    user("late"),
    output("1"),
    reply("reply-a"),
    json!({"type": "master_done", "input_event_ids": ["ask"]}),
  ];
  assert_eq!(same_on_both_paths(&events), ids(&["ask", "late", "reply-a"]));
  assert!(moved_ids(&events).is_empty());
}

#[test]
fn a_claude_turn_whose_master_done_names_the_message_keeps_it_at_its_arrival() {
  let events = vec![
    user("ask"),
    init(),
    user("late"),
    output("1"),
    reply("reply-a"),
    json!({"type": "master_done", "run_id": "run-1", "input_event_ids": ["late"]}),
  ];
  assert_eq!(same_on_both_paths(&events), ids(&["ask", "late", "reply-a"]));
  assert!(moved_ids(&events).is_empty());
}

#[test]
fn the_message_that_starts_a_turn_stays_at_its_head_after_a_turn_without_master_done() {
  // Turn A ends without its `master_done` row, so its interval is still open when `next` arrives and turn B starts.
  let events = vec![
    user("ask"),
    init(),
    user("late"),
    output("1"),
    reply("reply-a"),
    user("next"),
    init(),
    delivered_by("next", "run-2"),
    output("b1"),
    reply("reply-b"),
    done("run-2"),
  ];
  let order = same_on_both_paths(&events);
  let position = |id: &str| order.iter().position(|item| *item == json!(id)).unwrap();
  // `next` stands after turn A's reply and directly before turn B's reply: at the head of turn B.
  assert!(position("reply-a") < position("next"));
  assert_eq!(position("next") + 1, position("reply-b"));
}

#[test]
fn a_message_stays_where_it_arrived_while_its_turn_runs() {
  let events = vec![user("ask"), init(), user("late"), output("1"), reply("reply-a")];
  assert_eq!(
    placed_rows(&live_messages(&events)).iter().map(|m| m["id"].clone()).collect::<Vec<_>>(),
    ids(&["ask", "late", "reply-a"])
  );
  assert!(moved_ids(&events).is_empty());
}
