//! The deferred user rows of a page load, and the steps that the held inputs take at a delivery row and a turn end.
//!
//! A page load feeds `stable_history_projection`'s rows through `feed_indexed`. A plain user row that no delivery row
//! received in its interval comes as `Feed::Hold` at its arrival and as `Feed::Emit` where the page shows it. The held
//! message is the one a later turn's delivery row can receive; see `input_receipts`. The live feed takes a user
//! message at its arrival through `feed_user`, so these functions serve the page load and the live delivery rows and
//! turn ends.

use charliebot_core::event_types::{self, EventFields};
use serde_json::{Value, json};

use super::MessageAggregator;
use crate::StoreResult;
use crate::input_receipts;
use crate::message_events;

impl MessageAggregator {
  /// Hold a deferred row at its arrival, with no frame: the page shows it where it is emitted.
  pub(super) fn hold_deferred_user<E: EventFields>(
    &mut self,
    event: &E,
    index: usize,
  ) -> StoreResult<Vec<Value>> {
    self.processed += 1;
    let event_id = message_events::event_id_of(event, index);
    let message = message_events::user_message(event, index, &event_id)?;
    input_receipts::hold_user_message(&mut self.held_inputs, event, &message);
    Ok(Vec::new())
  }

  /// Emit a deferred row where the page shows it. It is not held again: the hold at its arrival is the one a later
  /// turn's delivery row receives.
  pub(super) fn emit_deferred_user<E: EventFields>(
    &mut self,
    event: &E,
    index: usize,
  ) -> StoreResult<Vec<Value>> {
    let mut deltas = self.flush_to_message_delta();
    let event_id = message_events::event_id_of(event, index);
    let message = message_events::user_message(event, index, &event_id)?;
    deltas.push(json!({"type": "message", "message": message}));
    Ok(deltas)
  }

  /// A delivery row ends the open draft, so the steps before the row and after it are different messages. The held
  /// message that the row receives goes out again with its receipt.
  pub(super) fn feed_input_delivered<E: EventFields>(
    &mut self,
    event: &E,
    index: usize,
  ) -> Vec<Value> {
    let mut deltas = self.flush_to_message_delta();
    self.open_turn.record_delivery(event);
    deltas.extend(input_receipts::receipt_frames(&mut self.held_inputs, event, index));
    deltas
  }

  /// A run-end event closes the turn: its held inputs age by one turn.
  pub(super) fn end_turn_holds<E: EventFields>(&mut self, event: &E) {
    self.held_inputs.end_turn(event.field(event_types::RUN_ID).and_then(EventFields::as_str_field));
  }
}
