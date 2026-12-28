//! The start of a history window that keeps each receipt with its user row.
//!
//! A page of the history is projected from the events of one window. A held user row whose `input_delivered` row lies
//! past the window's end loses that receipt inside the window, so the message drops to the head of a later turn. The
//! window's start therefore moves back to the user row of every delivery row inside the window.

use std::collections::HashSet;

use charliebot_core::event_types::{self, EventFields};

use crate::event_types::ChatEvent;
use crate::{Store, StoreResult};

/// The events above a window's start that one scan reads while it looks for the user rows of the window's deliveries.
const CUT_SCAN_LIMIT: usize = 1_000;

impl Store {
  /// The start of the window `[start, end)` moved back so that no delivery row in it names a user row before it.
  pub fn receipt_safe_window_start(
    &self,
    session_id: &str,
    start: usize,
    end: usize,
  ) -> StoreResult<usize> {
    receipt_safe_start(
      |from, to| Ok(self.load_chat_events_range_indexed(session_id, from, to)?.0),
      start,
      end,
    )
  }
}

/// The start of the window `[start, end)` moved back until every delivery row in `[start, end)` has its user row inside
/// the window. `load(from, to)` returns the events at `[from, to)`, each stamped with its global `event_index`.
/// The scan reads at most `CUT_SCAN_LIMIT` events above `start`. A delivery row whose user row lies further up, or
/// nowhere, is left out, so the start moves as it would without that row.
fn receipt_safe_start<F>(mut load: F, start: usize, end: usize) -> StoreResult<usize>
where
  F: FnMut(usize, usize) -> StoreResult<Vec<ChatEvent>>,
{
  let window = load(start, end)?;
  if unmatched_delivery_ids(&window).is_empty() {
    return Ok(start);
  }
  let floor = start.saturating_sub(CUT_SCAN_LIMIT);
  let mut span = load(floor, start)?;
  span.extend(window);
  // `span` holds the events of `[floor, end)` in index order. A blank or malformed log line leaves a gap between a
  // vec position and an index, so positions never stand in for indices: each event's index is its stamp.
  let indices: Vec<usize> = span
    .iter()
    .map(|event| {
      event
        .get(event_types::EVENT_INDEX)
        .and_then(|index| index.as_u64())
        .map(|index| index as usize)
        .expect("receipt_safe_start's load returns events stamped with event_index")
    })
    .collect();
  let mut cut = start;
  loop {
    let suffix_start = indices.partition_point(|index| *index < cut);
    let missing = unmatched_delivery_ids(&span[suffix_start..]);
    let found = span[..suffix_start]
      .iter()
      .position(|event| user_row_id(event).is_some_and(|id| missing.contains(id)));
    match found {
      Some(position) => {
        let next = indices[position];
        if next >= cut {
          return Ok(cut);
        }
        cut = next;
      }
      None => return Ok(cut),
    }
  }
}

/// The input ids that the delivery rows in `events` name, less the ids of the user rows that `events` holds.
fn unmatched_delivery_ids(events: &[ChatEvent]) -> HashSet<&str> {
  let mut missing: HashSet<&str> = events
    .iter()
    .filter(|event| event_type(event) == Some(event_types::INPUT_DELIVERED))
    .filter_map(|event| {
      event.field(event_types::INPUT_EVENT_ID).and_then(EventFields::as_str_field)
    })
    .collect();
  for event in events {
    if let Some(id) = user_row_id(event) {
      missing.remove(id);
    }
  }
  missing
}

fn user_row_id(event: &ChatEvent) -> Option<&str> {
  if event_type(event) != Some(event_types::USER) {
    return None;
  }
  event.field("id").and_then(EventFields::as_str_field)
}

fn event_type(event: &ChatEvent) -> Option<&str> {
  event.field("type").and_then(EventFields::as_str_field)
}

#[cfg(test)]
mod tests {
  use crate::hooks::EventRenderers;

  use charliebot_core::config::BackendsConfig;
  use serde_json::{Value, json};

  use super::*;
  use crate::projection::events_to_messages;
  use crate::store::test_support::{assistant_event, compact_events};

  fn user(id: &str, text: &str) -> Value {
    json!({"type": "user", "id": id, "content": text, "timestamp": "2026-12-16T19:00:00Z"})
  }

  /// A delivery row. The rows of one batch carry the same timestamp, as the measured log does.
  fn delivered(input_id: &str) -> Value {
    json!({
      "type": "input_delivered",
      "input_event_id": input_id,
      "run_id": "run-1",
      "timestamp": "2026-12-16T19:00:02Z",
    })
  }

  /// The user row that the Claude process writes for an input it accepted: a uuid and a message, and no `id`.
  fn claude_user_row() -> Value {
    json!({"type": "user", "uuid": "claude-1", "message": {"role": "user", "content": "echo"}})
  }

  /// A turn that received `batch` in one delivery batch, then a next turn. The rows follow the measured log: the first
  /// user row, a step, then each further user row behind a `queued` command row, a step, a user row that the Claude
  /// process wrote, the batch's delivery rows, a step, the turn's end, and the next turn.
  fn batch_turn(batch: &[&str]) -> Vec<Value> {
    let mut rows = vec![user(batch[0], "first"), assistant_event("step one", "s-1")];
    for id in &batch[1..] {
      rows.push(json!({"type": "command_lifecycle", "state": "queued"}));
      rows.push(user(id, "queued"));
    }
    rows.push(assistant_event("step two", "s-2"));
    rows.push(claude_user_row());
    rows.extend(batch.iter().map(|id| delivered(id)));
    rows.push(assistant_event("last words", "s-3"));
    rows.push(json!({"type": "master_done", "run_id": "run-1"}));
    rows.push(user("next", "next turn"));
    rows.push(assistant_event("reply", "s-4"));
    rows.push(json!({"type": "master_done", "run_id": "run-2"}));
    rows
  }

  /// The fixture events stamped with their dense positions — the index space `receipt_safe_start`'s load contract
  /// names, which a fixture's events live in.
  fn stamped(events: Vec<ChatEvent>) -> Vec<ChatEvent> {
    events
      .into_iter()
      .enumerate()
      .map(|(index, mut event)| {
        event.insert(event_types::EVENT_INDEX, Value::from(index));
        event
      })
      .collect()
  }

  /// The messages of every page of `limit` events, walked from the newest page to the oldest and read in order.
  fn walk_pages(events: &[ChatEvent], limit: usize) -> Vec<Value> {
    let mut pages = Vec::new();
    let mut end = events.len();
    while end > 0 {
      let start = end.saturating_sub(limit);
      let cut = receipt_safe_start(|from, to| Ok(events[from..to].to_vec()), start, end).unwrap();
      pages.push(
        events_to_messages(
          &events[cut..end],
          cut,
          EventRenderers::default(),
          BackendsConfig::default(),
        )
        .unwrap(),
      );
      end = cut;
    }
    pages.into_iter().rev().flatten().collect()
  }

  #[test]
  fn page_walk_matches_the_live_feed_for_every_page_size() {
    for batch in [&["u-a", "u-b"][..], &["u-a", "u-b", "u-c"][..]] {
      let values = batch_turn(batch);
      let events = stamped(compact_events(&values));
      let live =
        events_to_messages(&events, 0, EventRenderers::default(), BackendsConfig::default())
          .unwrap();
      for id in batch {
        let message = live.iter().find(|message| message["id"] == *id).unwrap();
        assert!(message["received_index"].is_u64(), "{id} has a receipt in the live feed");
      }
      for limit in 1..=values.len() {
        assert_eq!(walk_pages(&events, limit), live, "batch {batch:?}, page size {limit}");
      }
    }
  }

  /// Two assistant texts in a row: the second commits the first. A page that ends between them folds
  /// the first as its tail, so the commit must carry the first text's own index for every page size
  /// to number it the same as the live feed.
  #[test]
  fn consecutive_assistant_texts_number_the_same_at_every_page_size() {
    let values = vec![
      user("u-1", "first"),
      assistant_event("part one", "a-1"),
      assistant_event("part two", "a-2"),
      json!({"type": "master_done", "run_id": "run-1"}),
      user("u-2", "second"),
      assistant_event("reply", "a-3"),
      json!({"type": "master_done", "run_id": "run-2"}),
    ];
    let events = stamped(compact_events(&values));
    let live =
      events_to_messages(&events, 0, EventRenderers::default(), BackendsConfig::default()).unwrap();
    for limit in 1..=values.len() {
      assert_eq!(walk_pages(&events, limit), live, "page size {limit}");
    }
  }

  /// The user row sits at index 0 and its delivery row at `start`. The scan reads `CUT_SCAN_LIMIT` events above the
  /// start, so a user row at that distance moves the start to 0, and one further up leaves the start where it is.
  #[test]
  fn scan_above_the_window_start_is_bounded() {
    for (distance, cut) in [(CUT_SCAN_LIMIT, 0), (CUT_SCAN_LIMIT + 1, CUT_SCAN_LIMIT + 1)] {
      let mut values = vec![user("u-held", "held")];
      values.extend(
        (1..distance).map(|n| json!({"type": "session_attached", "session_id": format!("s-{n}")})),
      );
      values.push(delivered("u-held"));
      values.push(assistant_event("answer", "s-answer"));
      let events = stamped(compact_events(&values));
      let start = distance;
      let mut reads = Vec::new();
      let got = receipt_safe_start(
        |from, to| {
          reads.push(from);
          Ok(events[from..to].to_vec())
        },
        start,
        values.len(),
      )
      .unwrap();
      assert_eq!(got, cut, "a user row {distance} events above the start");
      assert!(
        reads.iter().all(|from| *from >= start - CUT_SCAN_LIMIT),
        "no read starts above the bound"
      );
    }
  }
}
