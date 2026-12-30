//! The placement of a user message that no turn received, as the live feed sends it.
//!
//! A page load draws a plain user message that arrives inside an interval, and that no receipt of the interval names,
//! after the turn's separator: `stable_history_projection` defers it to the end of the interval. The live feed reads the
//! same events one at a time. It draws each message at its arrival, as before, and when the interval's run ends it sends
//! a `message_move` frame for each such message. A consumer moves the message to the end of its list, where the page
//! load draws it. A message that a later turn receives is sent again with its receipt, as `input_receipts` sends it.
//!
//! One rule decides both paths. An interval opens at a session's attach event, or at a Claude turn's first `system` /
//! `init` row. A turn receives a message when a delivery row of its run or the `input_event_ids` of its `master_done`
//! names it. A Claude turn's interval counts only when its `master_done` names its run: a log written before that
//! field carries no proof of receipt, so its order does not change.

use std::collections::HashSet;

use charliebot_core::event_types::{EventFields, INPUT_EVENT_ID, RUN_ID, SESSION_ATTACHED, SYSTEM};
use charliebot_core::text_repr::is_truthy;
use serde_json::{Value, json};

use crate::chat_event_type::is_untyped_session_marker;
use crate::input_receipts;

/// The frame type that moves a committed message to the end of the list, where the page load draws it. It names the
/// message by its id and carries no other field.
pub(crate) const MESSAGE_MOVE: &str = "message_move";

/// The `subtype` of the `system` row that a Claude turn writes first.
const INIT_SUBTYPE: &str = "init";

/// The kind of event that opened an interval. An attach event or a Claude turn's init row opens an interval when none is
/// open; a later one in the same turn, from a continuation process of its run, does not restart it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Opener {
  Attach,
  ClaudeTurn,
}

/// Whether an event is an attach event that opens an interval: an untyped session marker, or a `session_attached` with a
/// session id.
pub(crate) fn opens_interval<E: EventFields>(event: &E) -> bool {
  is_untyped_session_marker(event)
    || (event.field("type").and_then(EventFields::as_str_field) == Some(SESSION_ATTACHED)
      && event.field("session_id").is_some_and(is_truthy))
}

/// Whether a Claude turn's `system` / `init` row is the row that opens its interval.
pub(crate) fn opens_claude_turn<E: EventFields>(event: &E) -> bool {
  event.field("type").and_then(EventFields::as_str_field) == Some(SYSTEM)
    && event.field("subtype").and_then(EventFields::as_str_field) == Some(INIT_SUBTYPE)
}

/// Whether the interval that `opener` opened counts at its closing `master_done`. A Claude turn counts only when that
/// row names its run, which is the field that its delivery rows are matched by.
pub(crate) fn counts_at_end<E: EventFields>(opener: Opener, master_done: &E) -> bool {
  opener == Opener::Attach
    || master_done
      .field(RUN_ID)
      .and_then(EventFields::as_str_field)
      .is_some_and(|run| !run.is_empty())
}

/// The input ids that a turn received: those its delivery rows name, and those its `master_done` names. Both the page
/// load and the live feed decide receipt here.
pub(crate) fn received_by_turn<E: EventFields>(
  closing: &E,
  delivered: impl IntoIterator<Item = String>,
) -> HashSet<String> {
  let mut received: HashSet<String> = delivered.into_iter().collect();
  received.extend(input_receipts::master_done_input_event_ids(closing));
  received
}

/// Takes the move frames out of a round end's frames, in their order. The socket sends them after the round's
/// `master_done` frame, because the page draws the round's separator from that frame.
pub(crate) fn take_moves(frames: &mut Vec<Value>) -> Vec<Value> {
  let (moves, rest): (Vec<Value>, Vec<Value>) =
    std::mem::take(frames).into_iter().partition(|frame| frame["type"] == MESSAGE_MOVE);
  *frames = rest;
  moves
}

/// A plain user message that arrived inside the open interval: its id, and its input id, which a delivery row names.
#[derive(Clone)]
struct Arrival {
  id: Value,
  input_id: Option<String>,
}

/// An interval the live feed is reading: the user messages that arrived in it and the delivery rows it holds, each as
/// the input id and the run id it names.
#[derive(Clone)]
struct Interval {
  opener: Opener,
  arrivals: Vec<Arrival>,
  deliveries: Vec<(String, String)>,
}

/// The interval that is open at the live feed's position, if one is. The page load opens the same interval at the same
/// event.
#[derive(Clone, Default)]
pub(crate) struct OpenTurn {
  interval: Option<Interval>,
}

impl OpenTurn {
  /// Open an interval at the event when the event opens one and none is open. The interval closes at its run's
  /// `master_done`, so an attach or init row of the same turn leaves it as it is.
  pub(crate) fn open<E: EventFields>(&mut self, event: &E) {
    if self.interval.is_some() {
      return;
    }
    if opens_interval(event) {
      self.interval =
        Some(Interval { opener: Opener::Attach, arrivals: Vec::new(), deliveries: Vec::new() });
    } else if opens_claude_turn(event) {
      self.interval =
        Some(Interval { opener: Opener::ClaudeTurn, arrivals: Vec::new(), deliveries: Vec::new() });
    }
  }

  /// Record a plain user message that arrived in the open interval. A command is drawn where it arrives on both paths,
  /// so it is not recorded.
  pub(crate) fn hold_arrival<E: EventFields>(&mut self, event: &E, message: &Value) {
    let Some(interval) = self.interval.as_mut() else { return };
    if message["content"].as_str().is_some_and(|content| content.starts_with('/')) {
      return;
    }
    interval
      .arrivals
      .push(Arrival { id: message["id"].clone(), input_id: input_receipts::user_input_id(event) });
  }

  /// Record a delivery row of the open interval, with the input it names and the run it names.
  pub(crate) fn record_delivery<E: EventFields>(&mut self, event: &E) {
    let Some(interval) = self.interval.as_mut() else { return };
    let input_id = event.field(INPUT_EVENT_ID).and_then(EventFields::as_str_field);
    let run_id = event.field(RUN_ID).and_then(EventFields::as_str_field);
    if let (Some(input_id), Some(run_id)) = (input_id, run_id) {
      interval.deliveries.push((input_id.to_string(), run_id.to_string()));
    }
  }

  /// Close the open interval at its run's end. Each arrival that the run does not receive gets a move frame, in arrival
  /// order. The run receives an input when a delivery row of the run names it or the `master_done` names it. The frames
  /// follow the end event's own frames, where the page load draws the moved messages.
  pub(crate) fn close<E: EventFields>(&mut self, event: &E) -> Vec<Value> {
    let Some(Interval { opener, arrivals, deliveries }) = self.interval.take() else {
      return Vec::new();
    };
    if !counts_at_end(opener, event) {
      return Vec::new();
    }
    let closing_run = event.field(RUN_ID).and_then(EventFields::as_str_field);
    let delivered = deliveries
      .into_iter()
      .filter(|(_, run)| Some(run.as_str()) == closing_run)
      .map(|(input, _)| input);
    let received = received_by_turn(event, delivered);
    arrivals
      .into_iter()
      .filter(|arrival| !arrival.input_id.as_ref().is_some_and(|id| received.contains(id)))
      .map(|arrival| json!({"type": MESSAGE_MOVE, "id": arrival.id}))
      .collect()
  }
}
