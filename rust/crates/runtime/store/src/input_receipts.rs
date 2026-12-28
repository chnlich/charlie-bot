//! The receipt of a user message by the turn that receives it.
//!
//! A user message is held from its arrival until an `input_delivered` row names it under its run id. The aggregator
//! then sends the held message again with `RECEIVED_INDEX`, the log index of that row, which is the point where the
//! turn took the message. A turn that ends without the message leaves it held for the next turn. The delivery row is
//! written by the delivery path, and this module only reads it.

use std::collections::HashSet;

use charliebot_core::event_types::{
  EventFields, INPUT_DELIVERED, INPUT_EVENT_ID, INPUT_EVENT_IDS, RUN_ID, is_truthy,
};
use serde_json::{Value, json};

use crate::event_text::event_str;

/// The JSON key of the moment a run took a user message.
pub const PICKED_UP_AT: &str = "picked_up_at";

/// The JSON key of a user message's receipt: the log index of the `input_delivered` row that a turn received the
/// message at. Only a message that a turn has received carries it.
pub const RECEIVED_INDEX: &str = "received_index";

/// The frame type that sends a committed message again, as the projection reads it.
const MESSAGE_UPDATE: &str = "message_update";

/// The turn ends that drop a held message. It survives the end of the turn it arrived during, so the next turn's
/// delivery row can still receive it; the end of that next turn drops it.
const HELD_TURN_ENDS: usize = 2;

/// A user message that no delivery row has received yet, with the message as the aggregator last sent it, and the turn
/// ends it has outlived so far.
#[derive(Clone)]
struct HeldInput {
  id: String,
  message: Value,
  turn_ends: usize,
}

/// The user messages that no turn has received yet, and the runs whose turns ended within the window a held message
/// lives through.
#[derive(Clone, Default)]
pub(crate) struct HeldInputs {
  messages: Vec<HeldInput>,
  ended_runs: Vec<String>,
}

impl HeldInputs {
  /// Count a turn end against each held message, and drop those that have now outlived `HELD_TURN_ENDS` turn ends.
  /// The run that ended is one no later delivery row may name, so it stays in `ended_runs` for that window.
  pub(crate) fn end_turn(&mut self, run_id: Option<&str>) {
    for held in &mut self.messages {
      held.turn_ends += 1;
    }
    self.messages.retain(|held| held.turn_ends < HELD_TURN_ENDS);
    if let Some(run_id) = run_id {
      self.ended_runs.push(run_id.to_string());
      let excess = self.ended_runs.len().saturating_sub(HELD_TURN_ENDS);
      self.ended_runs.drain(..excess);
    }
  }
}

/// Hold a user event's message, keyed by the event's id, until a delivery row receives it or it expires. The user event
/// names no run, so the live feed cannot match the message to its run when it arrives (`aggregator.rs` `feed_user`
/// holds it here). `receipt_frames` checks a row's run against the runs that already ended instead.
pub(crate) fn hold_user_message<E: EventFields>(held: &mut HeldInputs, event: &E, message: &Value) {
  if let Some(id) = user_input_id(event) {
    held.messages.push(HeldInput { id, message: message.clone(), turn_ends: 0 });
  }
}

/// The frames a delivery row produces: the held message it receives, sent again with its receipt. The row matches a
/// held message by its input id and its run id, as `reply_order::delivery_time` does, so a row without a run id names
/// no receipt, and neither does a row of a run that already ended. A row that names no held message produces no frame.
pub(crate) fn receipt_frames<E: EventFields>(
  held: &mut HeldInputs,
  event: &E,
  index: usize,
) -> Vec<Value> {
  let input_id = event.field(INPUT_EVENT_ID).and_then(EventFields::as_str_field);
  let run_id = event.field(RUN_ID).and_then(EventFields::as_str_field);
  let (Some(input_id), Some(run_id)) = (input_id, run_id) else {
    return Vec::new();
  };
  if held.ended_runs.iter().any(|ended| ended == run_id) {
    return Vec::new();
  }
  let Some(position) = held.messages.iter().position(|held| held.id == input_id) else {
    return Vec::new();
  };
  let HeldInput { mut message, .. } = held.messages.remove(position);
  message[RECEIVED_INDEX] = json!(index);
  if let Some(at) = event.field("timestamp") {
    message[PICKED_UP_AT] = at.to_owned_value();
  }
  vec![json!({"type": MESSAGE_UPDATE, "message": message})]
}

/// The input ids that the delivery rows among `events` name under `run_id`, the run of the interval they sit in. A user
/// event whose id is in the set was received by a turn, so the projection keeps it at its arrival.
pub(crate) fn delivered_input_ids<'a, E: EventFields + 'a>(
  events: impl IntoIterator<Item = &'a E>,
  run_id: Option<&str>,
) -> HashSet<String> {
  events
    .into_iter()
    .filter(|event| {
      event.field("type").and_then(EventFields::as_str_field) == Some(INPUT_DELIVERED)
    })
    .filter(|event| {
      run_id.is_some() && event.field(RUN_ID).and_then(EventFields::as_str_field) == run_id
    })
    .filter_map(|event| {
      event.field(INPUT_EVENT_ID).and_then(EventFields::as_str_field).map(str::to_string)
    })
    .collect()
}

/// The id that a user event is held and received under, which is the id the aggregator gives its message.
pub(crate) fn user_input_id<E: EventFields>(event: &E) -> Option<String> {
  event.field("id").filter(|value| is_truthy(*value)).map(event_str)
}

/// The chat-event ids answered by one master_done event.
pub(crate) fn master_done_input_event_ids<T: EventFields>(event: &T) -> Vec<String> {
  if let Some(ids) = event.field(INPUT_EVENT_IDS) {
    return ids.string_items().into_iter().map(str::to_string).collect();
  }
  event
    .field(INPUT_EVENT_ID)
    .and_then(EventFields::as_str_field)
    .filter(|id| !id.is_empty())
    .map(|id| vec![id.to_string()])
    .unwrap_or_default()
}

#[cfg(test)]
pub(crate) mod tests {
  use super::*;
  use crate::aggregator::MessageAggregator;
  use crate::for_you::is_for_you_row;
  use crate::hooks::EventRenderers;
  use crate::projection::events_to_messages;
  use crate::store::test_support::compact_events;
  use charliebot_core::config::BackendsConfig;
  use charliebot_core::event_types::SEPARATOR_ROLE;

  fn user(id: &str, text: &str) -> Value {
    json!({"type": "user", "id": id, "content": text, "timestamp": "2026-12-16T19:00:00Z"})
  }

  fn assistant_text(id: &str, text: &str) -> Value {
    json!({
      "type": "assistant",
      "message": {"id": id, "role": "assistant", "content": [{"type": "text", "text": text}]}
    })
  }

  fn tool_use(name: &str) -> Value {
    json!({"type": "assistant", "message": {"id": name, "role": "assistant", "content": [
      {"type": "tool_use", "id": format!("call_{name}"), "name": "Bash", "input": {"command": "true"}}]}})
  }

  fn tool_result(name: &str) -> Value {
    json!({"type": "user", "message": {"role": "user", "content": [
      {"type": "tool_result", "tool_use_id": format!("call_{name}"), "content": "ok"}]}})
  }

  fn delivered(input_id: &str) -> Value {
    json!({"type": "input_delivered", "input_event_id": input_id, "run_id": "run-1"})
  }

  /// Log indexes: u0 0, the first step 1-2, u1 3, the second step 4-5, its delivery row 6, the third step 7-8, u2 9,
  /// the conclusion 10, the separator 11.
  fn turn_events() -> Vec<Value> {
    vec![
      user("u0", "start"),
      tool_use("step1"),
      tool_result("step1"),
      user("u1", "received after step1"),
      tool_use("step2"),
      tool_result("step2"),
      delivered("u1"),
      tool_use("step3"),
      tool_result("step3"),
      user("u2", "never received"),
      assistant_text("answer", "answer"),
      json!({"type": "master_done", "run_id": "run-1"}),
    ]
  }

  fn delivered_by(input_id: &str, run_id: &str) -> Value {
    json!({"type": "input_delivered", "input_event_id": input_id, "run_id": run_id})
  }

  fn run_done(run_id: &str) -> Value {
    json!({"type": "master_done", "run_id": run_id})
  }

  /// Run 1 ends without taking `u1`, which arrived during it. Run 2 takes `u1` at its delivery row, index 11.
  pub(crate) fn later_turn_events() -> Vec<Value> {
    vec![
      user("u0", "start"),
      json!({"type": "session_attached", "session_id": "s-1"}),
      tool_use("step1"),
      tool_result("step1"),
      user("u1", "arrived during run 1"),
      tool_use("step2"),
      tool_result("step2"),
      run_done("run-1"),
      json!({"type": "session_attached", "session_id": "s-1"}),
      tool_use("step3"),
      tool_result("step3"),
      delivered_by("u1", "run-2"),
      assistant_text("answer", "answer"),
      run_done("run-2"),
    ]
  }

  /// One run takes `u1`, `u2` and `u3` at three delivery rows, and ends with `u4` untaken.
  pub(crate) fn three_received_events() -> Vec<Value> {
    vec![
      user("u0", "start"),
      json!({"type": "session_attached", "session_id": "s-1"}),
      tool_use("step1"),
      tool_result("step1"),
      user("u1", "first"),
      tool_use("step2"),
      tool_result("step2"),
      delivered_by("u1", "run-1"),
      user("u2", "second"),
      tool_use("step3"),
      tool_result("step3"),
      delivered_by("u2", "run-1"),
      user("u3", "third"),
      tool_use("step4"),
      tool_result("step4"),
      delivered_by("u3", "run-1"),
      user("u4", "never received"),
      assistant_text("answer", "answer"),
      run_done("run-1"),
    ]
  }

  fn page_load(events: &[Value]) -> Vec<Value> {
    events_to_messages(
      &compact_events(events),
      0,
      EventRenderers::default(),
      BackendsConfig::default(),
    )
    .unwrap()
  }

  fn position_of(messages: &[Value], id: &str) -> usize {
    messages.iter().position(|message| message["id"] == id).unwrap()
  }

  /// The frames of the live feed for the events, in the order the append path broadcasts them.
  fn live_frames(events: &[Value]) -> Vec<Value> {
    let mut aggregator = MessageAggregator::with_renderers(
      0,
      false,
      EventRenderers::default(),
      BackendsConfig::default(),
    );
    events
      .iter()
      .enumerate()
      .flat_map(|(index, event)| aggregator.feed_at_absolute(event, index).unwrap())
      .collect()
  }

  /// The messages of the live feed: each frame applied in the order the append path broadcasts it.
  fn live_messages(events: &[Value]) -> Vec<Value> {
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

  /// The ids that the live feed moves to the end of its list, in frame order.
  fn moved_ids(events: &[Value]) -> Vec<Value> {
    live_frames(events)
      .iter()
      .filter(|frame| frame["type"] == "message_move")
      .map(|frame| frame["id"].clone())
      .collect()
  }

  fn message<'a>(messages: &'a [Value], id: &str) -> &'a Value {
    messages.iter().find(|message| message["id"] == id).unwrap()
  }

  #[test]
  fn a_received_message_carries_the_index_of_its_delivery_row() {
    let messages = live_messages(&turn_events());
    assert_eq!(message(&messages, "u1")[RECEIVED_INDEX], 6);
    assert!(message(&messages, "u2").get(RECEIVED_INDEX).is_none());
    assert!(message(&messages, "u0").get(RECEIVED_INDEX).is_none());
  }

  #[test]
  fn a_delivery_row_ends_the_open_draft_so_the_steps_after_it_are_another_message() {
    let messages = live_messages(&turn_events());
    // A draft takes the log index of its last assistant row: step 2 ends at 4, step 3 ends at 7.
    let steps_before_receipt = messages.iter().find(|message| message["event_index"] == 4).unwrap();
    assert_eq!(steps_before_receipt["tools"].as_array().unwrap().len(), 1);
    let steps_after_receipt = messages.iter().find(|message| message["event_index"] == 7).unwrap();
    assert_eq!(steps_after_receipt["tools"].as_array().unwrap().len(), 1);
  }

  #[test]
  fn the_live_feed_and_a_page_load_give_the_same_messages() {
    let events = turn_events();
    let loaded = events_to_messages(
      &compact_events(&events),
      0,
      EventRenderers::default(),
      BackendsConfig::default(),
    )
    .unwrap();
    assert_eq!(loaded, live_messages(&events));
  }

  #[test]
  fn a_message_a_turn_ends_without_is_received_by_the_next_turn_on_the_live_feed() {
    let messages = live_messages(&later_turn_events());
    assert_eq!(message(&messages, "u1")[RECEIVED_INDEX], 11);
  }

  #[test]
  fn a_message_a_turn_ends_without_has_the_same_receipt_on_a_page_load() {
    let events = later_turn_events();
    assert_eq!(message(&page_load(&events), "u1"), message(&live_messages(&events), "u1"));
  }

  #[test]
  fn three_messages_received_in_one_turn_are_placed_in_receipt_order_and_the_fourth_is_not_received()
   {
    let events = three_received_events();
    for messages in [live_messages(&events), page_load(&events)] {
      assert_eq!(message(&messages, "u1")[RECEIVED_INDEX], 7);
      assert_eq!(message(&messages, "u2")[RECEIVED_INDEX], 11);
      assert_eq!(message(&messages, "u3")[RECEIVED_INDEX], 15);
      assert!(message(&messages, "u4").get(RECEIVED_INDEX).is_none());
      let order = ["u1", "u2", "u3", "u4"].map(|id| position_of(&messages, id));
      assert!(order.windows(2).all(|pair| pair[0] < pair[1]), "{order:?}");
    }
  }

  #[test]
  fn a_row_of_the_run_that_just_ended_names_no_receipt() {
    let events = vec![
      json!({"type": "session_attached", "session_id": "s-1"}),
      user("u1", "arrived during run 1"),
      run_done("run-1"),
      delivered_by("u1", "run-1"),
    ];
    assert!(message(&live_messages(&events), "u1").get(RECEIVED_INDEX).is_none());
  }

  #[test]
  fn a_delivery_row_of_an_earlier_run_places_no_message_on_either_path() {
    let events = vec![
      json!({"type": "session_attached", "session_id": "s-1"}),
      user("u0", "start"),
      run_done("run-0"),
      json!({"type": "session_attached", "session_id": "s-1"}),
      user("u1", "arrived during run 1"),
      tool_use("step1"),
      tool_result("step1"),
      delivered_by("u1", "run-0"),
      assistant_text("answer", "answer"),
      run_done("run-1"),
    ];
    assert!(message(&live_messages(&events), "u1").get(RECEIVED_INDEX).is_none(), "live feed");
    assert!(message(&page_load(&events), "u1").get(RECEIVED_INDEX).is_none(), "page load");
  }

  #[test]
  fn a_held_message_expires_at_the_second_turn_end() {
    let events = vec![
      json!({"type": "session_attached", "session_id": "s-1"}),
      user("u1", "arrived during run 1"),
      run_done("run-1"),
      json!({"type": "session_attached", "session_id": "s-1"}),
      run_done("run-2"),
      json!({"type": "session_attached", "session_id": "s-1"}),
      delivered_by("u1", "run-3"),
    ];
    assert!(message(&live_messages(&events), "u1").get(RECEIVED_INDEX).is_none());
  }

  #[test]
  fn a_message_that_arrived_before_its_turns_first_output_is_received_by_the_next_turn_too() {
    let events = vec![
      json!({"type": "session_attached", "session_id": "s-1"}),
      user("u1", "arrived before any output"),
      run_done("run-1"),
      json!({"type": "session_attached", "session_id": "s-1"}),
      tool_use("step1"),
      tool_result("step1"),
      delivered_by("u1", "run-2"),
      run_done("run-2"),
    ];
    assert_eq!(message(&live_messages(&events), "u1")[RECEIVED_INDEX], 6);
    assert_eq!(message(&page_load(&events), "u1"), message(&live_messages(&events), "u1"));
  }

  #[test]
  fn a_message_received_by_a_later_turn_is_drawn_after_its_turn_and_before_the_next_turns_steps() {
    let events = vec![
      json!({"type": "session_attached", "session_id": "s-1"}),
      user("u1", "arrived before any output"),
      tool_use("step1"),
      tool_result("step1"),
      assistant_text("answer", "answer"),
      run_done("run-1"),
      json!({"type": "session_attached", "session_id": "s-1"}),
      tool_use("step2"),
      tool_result("step2"),
      delivered_by("u1", "run-2"),
      assistant_text("answer2", "second answer"),
      run_done("run-2"),
    ];
    let page = page_load(&events);
    let roles: Vec<&str> = page.iter().map(|message| message["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["assistant", "separator", "user", "assistant", "assistant", "separator"]);
    assert_eq!(message(&page, "u1")[RECEIVED_INDEX], 9);
    assert_eq!(message(&page, "u1"), message(&live_messages(&events), "u1"));
  }

  #[test]
  fn a_turn_without_a_delivery_row_has_no_receipt() {
    let events: Vec<Value> =
      turn_events().into_iter().filter(|event| event["type"] != "input_delivered").collect();
    let messages = live_messages(&events);
    assert!(messages.iter().all(|message| message.get(RECEIVED_INDEX).is_none()));
  }

  #[test]
  fn a_received_input_in_an_attached_interval_stays_at_its_arrival_and_an_unreceived_one_defers() {
    let mut events = vec![json!({"type": "session_attached", "session_id": "s-1"})];
    events.extend(turn_events());
    let refs: Vec<&Value> = events.iter().collect();
    let order: Vec<usize> = crate::message_events::stable_history_projection(&refs)
      .unwrap()
      .into_iter()
      .map(|(index, _, _)| index)
      .collect();
    let position = |source: usize| order.iter().position(|index| *index == source).unwrap();
    let separator = position(12);
    assert!(position(4) < separator, "the received input keeps its arrival place inside the turn");
    // An input no delivery row names is held at its arrival and shown after the turn, so it appears twice in order.
    let arrival = order.iter().position(|index| *index == 10).unwrap();
    let shown = order.iter().rposition(|index| *index == 10).unwrap();
    assert!(arrival < separator, "the unreceived input is held where it arrived");
    assert!(shown > separator, "an input no delivery row names still shows after the turn");
  }

  fn separator_position(messages: &[Value]) -> usize {
    messages.iter().position(|message| message["role"] == SEPARATOR_ROLE).unwrap()
  }

  fn for_you_ids(messages: &[Value]) -> Vec<Value> {
    messages
      .iter()
      .filter(|message| is_for_you_row(message))
      .map(|message| message["id"].clone())
      .collect()
  }

  /// The user rows and the separator, in order: the rows whose placement this change decides.
  fn placed_rows(messages: &[Value]) -> Vec<Value> {
    messages.iter().filter(|message| message["role"] != "assistant").cloned().collect()
  }

  /// The messages of a page load. The live feed must place the user rows and the separator in the same order, and
  /// the For You rows in the same order. Assistant rows are not compared: a page load folds a turn's tool steps into
  /// its answer row, while the live feed keeps one row per draft.
  fn same_on_both_paths(events: &[Value]) -> Vec<Value> {
    let loaded = page_load(events);
    assert_eq!(placed_rows(&loaded), placed_rows(&live_messages(events)));
    assert_eq!(for_you_ids(&loaded), for_you_ids(&live_messages(events)));
    loaded
  }

  #[test]
  fn a_message_no_turn_receives_is_drawn_after_its_turn_on_both_paths() {
    let events = vec![
      json!({"type": "session_attached", "session_id": "s-1"}),
      user("u1", "arrived before the first output"),
      tool_use("step1"),
      tool_result("step1"),
      assistant_text("answer", "answer"),
      run_done("run-1"),
    ];
    let messages = same_on_both_paths(&events);
    assert!(position_of(&messages, "u1") > separator_position(&messages));
    assert_eq!(moved_ids(&events), vec![json!("u1")]);
  }

  #[test]
  fn a_message_that_arrives_after_the_first_output_and_no_turn_receives_is_drawn_after_its_turn() {
    let events = vec![
      json!({"type": "session_attached", "session_id": "s-1"}),
      tool_use("step1"),
      tool_result("step1"),
      user("u1", "arrived after the first output"),
      assistant_text("answer", "answer"),
      run_done("run-1"),
    ];
    let messages = same_on_both_paths(&events);
    assert!(position_of(&messages, "u1") > separator_position(&messages));
    assert_eq!(moved_ids(&events), vec![json!("u1")]);
  }

  #[test]
  fn messages_that_opened_a_turn_stay_at_its_head_when_no_turn_receives_them() {
    let events = vec![
      user("u0", "opened the turn"),
      user("u1", "opened the turn too"),
      json!({"type": "session_attached", "session_id": "s-1"}),
      tool_use("step1"),
      tool_result("step1"),
      assistant_text("answer", "answer"),
      run_done("run-1"),
    ];
    let messages = same_on_both_paths(&events);
    assert!(position_of(&messages, "u0") < position_of(&messages, "u1"));
    assert!(position_of(&messages, "u1") < separator_position(&messages));
    assert!(moved_ids(&events).is_empty());
  }

  #[test]
  fn a_message_that_arrives_before_the_first_output_joins_the_opening_messages_after_the_turn() {
    let events = vec![
      user("u0", "opened the turn"),
      user("u1", "opened the turn too"),
      json!({"type": "session_attached", "session_id": "s-1"}),
      user("u2", "arrived before the first output"),
      tool_use("step1"),
      tool_result("step1"),
      assistant_text("answer", "answer"),
      run_done("run-1"),
    ];
    let messages = same_on_both_paths(&events);
    assert!(position_of(&messages, "u1") < separator_position(&messages));
    assert!(position_of(&messages, "u2") > separator_position(&messages));
    assert_eq!(moved_ids(&events), vec![json!("u2")]);
  }

  #[test]
  fn an_undelivered_message_stays_at_its_arrival_while_its_turn_still_runs() {
    let events = vec![
      json!({"type": "session_attached", "session_id": "s-1"}),
      user("u1", "arrived during the turn"),
    ];
    let messages = same_on_both_paths(&events);
    assert_eq!(messages.len(), 1);
    assert!(moved_ids(&events).is_empty());
  }

  #[test]
  fn only_the_arrivals_that_no_turn_receives_move_after_their_turn() {
    let mut events = vec![json!({"type": "session_attached", "session_id": "s-1"})];
    events.extend(turn_events());
    let messages = same_on_both_paths(&events);
    assert!(position_of(&messages, "u1") < separator_position(&messages));
    assert!(position_of(&messages, "u0") > separator_position(&messages));
    assert!(position_of(&messages, "u2") > separator_position(&messages));
    assert_eq!(moved_ids(&events), vec![json!("u0"), json!("u2")]);
  }

  #[test]
  fn plural_master_done_ids_take_precedence_and_keep_only_strings() {
    assert_eq!(
      master_done_input_event_ids(&json!({
        "input_event_ids": ["first", 4, "", null],
        "input_event_id": "legacy",
      })),
      vec!["first", ""]
    );
    assert!(
      master_done_input_event_ids(&json!({"input_event_ids": [], "input_event_id": "legacy"}))
        .is_empty()
    );
    assert_eq!(master_done_input_event_ids(&json!({"input_event_id": "legacy"})), vec!["legacy"]);
    assert!(master_done_input_event_ids(&json!({"input_event_id": ""})).is_empty());
  }
}
