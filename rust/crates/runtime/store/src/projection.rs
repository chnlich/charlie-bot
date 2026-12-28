use std::sync::Arc;

use charliebot_core::config::BackendsConfig;
use charliebot_core::event_types::{SEPARATOR_ROLE, STREAM_FRAME};
use serde_json::Value;

use crate::aggregator::MessageAggregator;
use crate::event_types::{ChatEvent, SharedChatEvent};
use crate::hooks::EventRenderers;
use crate::message_events;
use crate::undelivered::MESSAGE_MOVE;
use crate::{StoreError, StoreResult};

/// The JSON key of a session's pending draft, the reply a run is still streaming. A caller relies on it to read the
/// draft from a session bootstrap, a page context or a transcript body, so each of those reads it through this const.
pub const PENDING_DRAFT_FIELD: &str = "pending_draft";

/// The JSON key of a session's chat event count, the number of events in its transcript. The session bootstrap and the
/// chat page's context write it, and the session reader reads it, each through this const.
pub const EVENT_COUNT_FIELD: &str = "event_count";

/// Memoized, turn-aligned message history for one live session.
pub struct MessageProjection {
  offset: usize,
  aggregator: MessageAggregator,
  committed_final: Vec<Arc<Value>>,
  separators_final: Vec<usize>,
  region_events: Vec<SharedChatEvent>,
  /// Each region event's absolute global index, parallel to `region_events`: the cache's index vec when the
  /// events came from it, else the fed position the offset names.
  region_indices: Vec<usize>,
  committed: Vec<Arc<Value>>,
  separator_ordinals: Vec<usize>,
  pending_draft: Option<Value>,
  history: Vec<Arc<Value>>,
  event_count: usize,
}

impl MessageProjection {
  /// Build a projection from a session's live events, which it reads in place. `indices` names each event's
  /// absolute global index when the events carry none of their own; `None` numbers them by fed position.
  pub fn new(
    events: &[SharedChatEvent],
    indices: Option<&[usize]>,
    event_index_offset: usize,
    event_renderers: EventRenderers,
    backends: BackendsConfig,
  ) -> StoreResult<Self> {
    let mut projection = Self {
      offset: event_index_offset,
      aggregator: MessageAggregator::with_renderers(
        event_index_offset,
        false,
        event_renderers,
        backends,
      ),
      committed_final: Vec::new(),
      separators_final: Vec::new(),
      region_events: Vec::new(),
      region_indices: Vec::new(),
      committed: Vec::new(),
      separator_ordinals: Vec::new(),
      pending_draft: None,
      history: Vec::new(),
      event_count: event_index_offset,
    };
    projection.ingest(events, indices)?;
    Ok(projection)
  }

  /// Return a copy advanced by newly appended events, with `indices` naming their absolute global indices.
  pub fn advanced(
    &self,
    events: &[SharedChatEvent],
    indices: Option<&[usize]>,
  ) -> StoreResult<Self> {
    let mut copied = Self {
      offset: self.offset,
      aggregator: self.aggregator.clone_state(),
      committed_final: self.committed_final.clone(),
      separators_final: self.separators_final.clone(),
      region_events: self.region_events.clone(),
      region_indices: self.region_indices.clone(),
      committed: Vec::new(),
      separator_ordinals: Vec::new(),
      pending_draft: None,
      history: Vec::new(),
      event_count: self.event_count,
    };
    copied.ingest(events, indices)?;
    Ok(copied)
  }

  /// Return committed messages. Each message is shared: a page copy is one `Arc` bump per message.
  pub fn committed(&self) -> &[Arc<Value>] {
    &self.committed
  }

  /// Return the pending assistant draft.
  pub fn pending_draft(&self) -> Option<&Value> {
    self.pending_draft.as_ref()
  }

  /// Return committed messages followed by the pending draft, when present.
  pub fn history(&self) -> &[Arc<Value>] {
    &self.history
  }

  /// Return the event count the projection has ingested, offset by the index base it was built with.
  pub fn event_count(&self) -> usize {
    self.event_count
  }

  /// Return the latest turn-aligned message page.
  pub fn tail(&self, limit: usize) -> (Vec<Value>, usize, bool) {
    let total = self.committed.len();
    let start = self.snap_to_turn_start(total.saturating_sub(limit));
    (
      self.committed[start..].iter().map(|message| message.as_ref().clone()).collect(),
      start,
      start > 0,
    )
  }

  /// Return the turn-aligned page before the message ordinal.
  pub fn slice_before(&self, before: usize, limit: usize) -> (Vec<Value>, usize, bool) {
    let before = before.min(self.committed.len());
    let start = self.snap_to_turn_start(before.saturating_sub(limit));
    (
      self.committed[start..before].iter().map(|message| message.as_ref().clone()).collect(),
      start,
      start > 0,
    )
  }

  fn ingest(&mut self, events: &[SharedChatEvent], indices: Option<&[usize]>) -> StoreResult<()> {
    let fed_base = self.event_count;
    self.event_count += events.len();
    self.region_events.extend_from_slice(events);
    self.region_indices.extend((0..events.len()).map(|position| match indices {
      Some(indices) => *indices.get(position).expect("the index slice runs parallel to the events"),
      None => fed_base + position,
    }));
    let closed = message_events::stable_closed_prefix_len(
      self.region_events.iter().map(|event| event.as_ref()),
    );
    if closed > 0 {
      let prefix = self.region_events[..closed].to_vec();
      let prefix_indices = self.region_indices[..closed].to_vec();
      self.region_events.drain(..closed);
      self.region_indices.drain(..closed);
      let (messages, separators, updates) =
        fold_messages(&mut self.aggregator, &prefix, &prefix_indices, self.offset)?;
      let committed_len = self.committed_final.len();
      self.separators_final.extend(separators.into_iter().map(|pos| committed_len + pos));
      self.committed_final.extend(messages.into_iter().map(Arc::new));
      apply_updates(&mut self.committed_final, updates)?;
    }

    let mut view_aggregator = self.aggregator.clone_state();
    let (region_messages, region_separators, region_updates) =
      fold_messages(&mut view_aggregator, &self.region_events, &self.region_indices, self.offset)?;
    self.committed = self.committed_final.clone();
    self.committed.extend(region_messages.into_iter().map(Arc::new));
    apply_updates(&mut self.committed, region_updates)?;
    self.separator_ordinals = self.separators_final.clone();
    self
      .separator_ordinals
      .extend(region_separators.into_iter().map(|pos| self.committed_final.len() + pos));
    self.pending_draft = view_aggregator.pending_draft_message();
    self.history.clone_from(&self.committed);
    if let Some(draft) = &self.pending_draft {
      self.history.push(Arc::new(draft.clone()));
    }
    Ok(())
  }

  fn snap_to_turn_start(&self, desired: usize) -> usize {
    let preceding = self.separator_ordinals.partition_point(|ordinal| *ordinal < desired);
    preceding.checked_sub(1).map_or(0, |index| self.separator_ordinals[index] + 1)
  }
}

/// Convert an event list into committed messages, including a final draft flush.
pub fn events_to_messages<T: AsRef<ChatEvent>>(
  events: &[T],
  event_index_offset: usize,
  event_renderers: EventRenderers,
  backends: BackendsConfig,
) -> StoreResult<Vec<Value>> {
  let mut aggregator =
    MessageAggregator::with_renderers(event_index_offset, false, event_renderers, backends);
  let refs = events.iter().map(|event| event.as_ref()).collect::<Vec<&ChatEvent>>();
  let indexed = message_events::stable_history_projection(&refs)?;
  let mut deltas = aggregator.feed_indexed(&indexed)?;
  deltas.extend(aggregator.flush_pending());
  messages_of(deltas)
}

/// Convert events into committed messages and an optional pending draft.
pub fn events_to_view<T: AsRef<ChatEvent>>(
  events: &[T],
  event_index_offset: usize,
  event_renderers: EventRenderers,
  backends: BackendsConfig,
) -> StoreResult<(Vec<Value>, Option<Value>)> {
  let mut aggregator =
    MessageAggregator::with_renderers(event_index_offset, false, event_renderers, backends);
  let refs = events.iter().map(|event| event.as_ref()).collect::<Vec<&ChatEvent>>();
  let indexed = message_events::stable_history_projection(&refs)?;
  let messages = messages_of(aggregator.feed_indexed(&indexed)?)?;
  Ok((messages, aggregator.pending_draft_message()))
}

/// The committed messages of a frame list. A `message` frame appends its message. A `message_update` frame
/// replaces the message with the same id, where it stands. A `message_move` frame moves the message with the same id
/// to the end. The aggregator emits no other frame type, so any other type is an error that names it.
pub(crate) fn messages_of(deltas: Vec<Value>) -> StoreResult<Vec<Value>> {
  let mut messages: Vec<Value> = Vec::new();
  for delta in deltas {
    match delta.get("type").and_then(Value::as_str) {
      Some("message") => messages.push(delta["message"].clone()),
      Some("message_update") => {
        let update = delta["message"].clone();
        let position =
          messages
            .iter()
            .rposition(|message| message.get("id") == update.get("id"))
            .ok_or_else(|| StoreError::new("message_update names no committed message"))?;
        messages[position] = update;
      }
      Some(MESSAGE_MOVE) => {
        let position = messages
          .iter()
          .rposition(|message| message.get("id") == delta.get("id"))
          .ok_or_else(|| StoreError::new("message_move names no committed message"))?;
        let moved = messages.remove(position);
        messages.push(moved);
      }
      Some(STREAM_FRAME) => {}
      None => {}
      Some(other) => {
        return Err(StoreError::new(format!(
          "frame type `{other}` is not one the aggregator emits"
        )));
      }
    }
  }
  Ok(messages)
}

/// Replace each committed message that a `message_update` names, by its id, where it stands.
fn apply_updates(messages: &mut [Arc<Value>], updates: Vec<Value>) -> StoreResult<()> {
  for update in updates {
    let position = messages
      .iter()
      .rposition(|message| message.get("id") == update.get("id"))
      .ok_or_else(|| StoreError::new("message_update names no committed message"))?;
    messages[position] = Arc::new(update);
  }
  Ok(())
}

/// The committed messages, their separator positions, and the `message_update` frames of one fold. `indices`
/// names each event's absolute global index, parallel to `events`; `offset` is the aggregator's index base, so
/// the tuple index each feed sees is `absolute - offset`.
fn fold_messages(
  aggregator: &mut MessageAggregator,
  events: &[SharedChatEvent],
  indices: &[usize],
  offset: usize,
) -> StoreResult<(Vec<Value>, Vec<usize>, Vec<Value>)> {
  let refs = events.iter().map(|event| event.as_ref()).collect::<Vec<&ChatEvent>>();
  let indexed = message_events::stable_history_projection(&refs)?
    .into_iter()
    .map(|(position, event, feed)| (indices[position].saturating_sub(offset), event, feed))
    .collect::<Vec<_>>();
  let mut messages = Vec::new();
  let mut separators = Vec::new();
  let mut updates = Vec::new();
  for delta in aggregator.feed_indexed(&indexed)? {
    match delta.get("type").and_then(Value::as_str) {
      Some("message") => {
        let message = delta
          .get("message")
          .ok_or_else(|| StoreError::new("message delta is missing its message"))?
          .clone();
        if message.get("role").and_then(Value::as_str) == Some(SEPARATOR_ROLE) {
          separators.push(messages.len());
        }
        messages.push(message);
      }
      Some("message_update") => {
        let update = delta
          .get("message")
          .ok_or_else(|| StoreError::new("message_update is missing its message"))?;
        updates.push(update.clone());
      }
      // A page load defers each arrival that no turn receives to the end of its interval, so its fold has no move to
      // make. A move frame here means that the fold's events and its deferral disagree.
      Some(MESSAGE_MOVE) => {
        return Err(StoreError::new(
          "a page load's fold sends no message_move: its undelivered arrivals are deferred",
        ));
      }
      Some(STREAM_FRAME) => {}
      None => {}
      Some(other) => {
        return Err(StoreError::new(format!(
          "frame type `{other}` is not one the aggregator emits"
        )));
      }
    }
  }
  Ok((messages, separators, updates))
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::compact::object_copy_count;
  use crate::hooks::EventRenderers;
  use crate::input_receipts::tests::{later_turn_events, three_received_events};
  use crate::store::test_support::compact_events;
  use crate::store::test_support::{assistant_event, queued_user_reorder_events};
  use serde_json::json;

  /// The cached form of each event, as the session cache holds it.
  fn shared_events(events: &[Value]) -> Vec<SharedChatEvent> {
    compact_events(events).into_iter().map(Arc::new).collect()
  }

  #[test]
  fn projection_builds_read_the_cached_events_in_place() {
    let events = shared_events(&many_messages_events(30));
    let before = object_copy_count();
    let projection = MessageProjection::new(
      &events[..20],
      None,
      0,
      EventRenderers::default(),
      BackendsConfig::default(),
    )
    .unwrap();
    let advanced = projection.advanced(&events[20..], None).unwrap();
    assert_eq!(
      object_copy_count() - before,
      0,
      "a build and an advance copy no event into an owned Value"
    );
    assert_eq!(advanced.event_count(), 30);

    let before = object_copy_count();
    let _ = events[0].to_value();
    assert_eq!(
      object_copy_count() - before,
      1,
      "an owned event copy is counted, so the zero above is measured"
    );
  }

  #[test]
  fn projection_views_share_the_committed_message_allocations() {
    let events = shared_events(&turned_messages_events(&[1, 1]));
    let projection = MessageProjection::new(
      &events,
      None,
      0,
      EventRenderers::default(),
      BackendsConfig::default(),
    )
    .unwrap();

    assert!(!projection.committed_final.is_empty());
    assert!(
      projection
        .committed_final
        .iter()
        .zip(&projection.committed)
        .all(|(final_message, message)| Arc::ptr_eq(final_message, message))
    );
    assert!(
      projection
        .committed
        .iter()
        .zip(&projection.history)
        .all(|(message, history_message)| Arc::ptr_eq(message, history_message))
    );
  }

  #[test]
  fn projection_history_matches_events_to_messages_and_keeps_draft_separate() {
    let events = vec![
      json!({"id": "u1", "type": "user", "content": "question"}),
      json!({"id": "a1", "type": "assistant", "message": {"content": [{"type": "text", "text": "answer"}]}}),
      json!({"id": "done", "type": "master_done"}),
      json!({"id": "u2", "type": "user", "content": "next"}),
      json!({"id": "a2", "type": "assistant", "message": {"content": [{"type": "text", "text": "draft"}]}}),
    ];
    let projection = MessageProjection::new(
      &shared_events(&events),
      None,
      0,
      EventRenderers::default(),
      BackendsConfig::default(),
    )
    .unwrap();
    assert_eq!(
      projection.history().iter().map(|message| message.as_ref().clone()).collect::<Vec<_>>(),
      events_to_messages(
        &compact_events(&events),
        0,
        EventRenderers::default(),
        BackendsConfig::default()
      )
      .unwrap()
    );
    let (tail, _, _) = projection.tail(40);
    assert!(!tail.iter().any(|message| message["content"] == "draft"));
    assert_eq!(projection.pending_draft().unwrap()["content"], "draft");
  }

  fn pending_draft_events() -> Vec<Value> {
    vec![
      json!({"id": "user-1", "type": "user", "content": "hi", "timestamp": "t1"}),
      json!({
        "id": "assistant-1",
        "type": "assistant",
        "message": {"content": [{"type": "text", "text": "draft response"}]},
        "timestamp": "t2",
      }),
    ]
  }

  fn many_messages_events(count: usize) -> Vec<Value> {
    (0..count)
      .map(|i| {
        json!({
          "id": format!("u{i}"),
          "type": "user",
          "content": format!("msg-{i}"),
          "timestamp": format!("2026-01-01T00:{i:02}:00Z"),
        })
      })
      .collect()
  }

  /// One separator-terminated turn per entry: a user, `length - 1` assistant texts, a master_done.
  fn turned_messages_events(turn_lengths: &[usize]) -> Vec<Value> {
    let mut events = Vec::new();
    let indexed_lengths = turn_lengths.iter().enumerate();
    for (turn, length) in indexed_lengths {
      events.push(json!({"id": format!("u{turn}"), "type": "user", "content": format!("q{turn}")}));
      for step in 0..length - 1 {
        events.push(assistant_event(&format!("a{turn}-{step}"), &format!("a{turn}-{step}")));
      }
      events
        .push(json!({"id": format!("done{turn}"), "type": "master_done", "thinking_seconds": 1}));
    }
    events
  }

  #[test]
  fn projection_history_equals_events_to_messages_for_each_fixture() {
    let fixtures = [
      ("reorder", queued_user_reorder_events()),
      ("pending_draft", pending_draft_events()),
      ("many_messages", many_messages_events(60)),
      ("empty", Vec::new()),
    ];
    for (name, events) in fixtures {
      let projection = MessageProjection::new(
        &shared_events(&events),
        None,
        0,
        EventRenderers::default(),
        BackendsConfig::default(),
      )
      .unwrap();
      assert_eq!(
        projection.history().iter().map(|message| message.as_ref().clone()).collect::<Vec<_>>(),
        events_to_messages(
          &compact_events(&events),
          0,
          EventRenderers::default(),
          BackendsConfig::default()
        )
        .unwrap(),
        "projection history differs from events_to_messages for {name}"
      );
    }
  }

  #[test]
  fn lossless_backwards_walk_returns_full_id_set_for_each_limit() {
    let projection = MessageProjection::new(
      &shared_events(&turned_messages_events(&[3, 1, 6, 2].repeat(12))),
      None,
      0,
      EventRenderers::default(),
      BackendsConfig::default(),
    )
    .unwrap();
    let committed = projection.committed();
    let full_ids: Vec<&str> =
      committed.iter().map(|message| message["id"].as_str().unwrap()).collect();
    assert_eq!(committed.len(), 192);

    for limit in [1, 7, 40, 100] {
      let mut collected_ids: Vec<String> = Vec::new();
      let mut before = committed.len();
      while before > 0 {
        let (page, next, more) = projection.slice_before(before, limit);
        assert!(
          next == 0 || committed[next - 1]["role"] == "separator",
          "page start must be a turn start"
        );
        assert!(
          page.len() >= limit || next == 0,
          "page must hold at least `limit` messages unless history is exhausted"
        );
        assert!(next < before, "next_before must be strictly < before for a non-empty page");
        assert_eq!(more, next > 0);
        collected_ids
          .extend(page.iter().map(|message| message["id"].as_str().unwrap().to_string()));
        before = next;
      }
      assert_eq!(collected_ids.len(), full_ids.len(), "limit {limit} collected a different count");
      let mut sorted_collected = collected_ids.clone();
      sorted_collected.sort();
      sorted_collected.dedup();
      assert_eq!(sorted_collected.len(), collected_ids.len(), "limit {limit} repeated an id");
      for id in &full_ids {
        assert!(
          collected_ids.iter().any(|collected| collected == id),
          "limit {limit} dropped {id}"
        );
      }
    }
  }

  #[test]
  fn pages_start_after_a_separator_and_cover_every_message() {
    let mut events = Vec::new();
    for turn in 0..12 {
      events.push(json!({"id": format!("u{turn}"), "type": "user", "content": "q"}));
      events.push(json!({"id": format!("d{turn}"), "type": "master_done"}));
    }
    let projection = MessageProjection::new(
      &shared_events(&events),
      None,
      0,
      EventRenderers::default(),
      BackendsConfig::default(),
    )
    .unwrap();
    let mut before = projection.committed().len();
    let mut ids = Vec::new();
    while before > 0 {
      let (page, next, more) = projection.slice_before(before, 3);
      assert!(next == 0 || projection.committed()[next - 1]["role"] == "separator");
      assert!(more == (next > 0));
      assert!(next < before);
      ids.extend(page.iter().map(|message| message["id"].as_str().unwrap().to_string()));
      before = next;
    }
    assert_eq!(ids.len(), projection.committed().len());
  }

  #[test]
  fn an_open_attach_interval_reorders_a_queued_user_after_master_done() {
    let events = vec![
      json!({"id": "attach", "type": "session_attached", "session_id": "native"}),
      json!({"id": "queued", "type": "user", "content": "queued"}),
      json!({"id": "answer", "type": "assistant", "message": {"content": [{"type": "text", "text": "answer"}]}}),
      json!({"id": "done", "type": "master_done"}),
    ];
    let messages = events_to_messages(
      &compact_events(&events),
      0,
      EventRenderers::default(),
      BackendsConfig::default(),
    )
    .unwrap();
    assert_eq!(
      messages.iter().map(|message| message["id"].as_str().unwrap()).collect::<Vec<_>>(),
      vec!["answer", "done", "queued"]
    );
  }

  #[test]
  fn incremental_projection_matches_the_reference_for_each_append() {
    let mut projection =
      MessageProjection::new(&[], None, 0, EventRenderers::default(), BackendsConfig::default())
        .unwrap();
    let mut events = Vec::new();
    for event in [
      json!({"id": "before", "type": "user", "content": "before"}),
      json!({"id": "attach", "type": "session_attached", "session_id": "native"}),
      json!({"id": "queued", "type": "user", "content": "queued"}),
      json!({"id": "answer", "type": "assistant", "message": {"content": [{"type": "text", "text": "answer"}]}}),
      json!({"id": "done", "type": "master_done", "thinking_seconds": 2}),
      json!({"id": "draft", "type": "assistant", "message": {"content": [{"type": "text", "text": "draft"}]}}),
    ] {
      projection = projection.advanced(&shared_events(std::slice::from_ref(&event)), None).unwrap();
      events.push(event);
      let (committed, pending) = events_to_view(
        &compact_events(&events),
        0,
        EventRenderers::default(),
        BackendsConfig::default(),
      )
      .unwrap();
      assert_eq!(
        projection.committed().iter().map(|message| message.as_ref().clone()).collect::<Vec<_>>(),
        committed
      );
      assert_eq!(projection.pending_draft(), pending.as_ref());
      assert_eq!(
        projection.history().iter().map(|message| message.as_ref().clone()).collect::<Vec<_>>(),
        events_to_messages(
          &compact_events(&events),
          0,
          EventRenderers::default(),
          BackendsConfig::default()
        )
        .unwrap()
      );
    }
  }

  #[test]
  fn the_append_path_places_received_messages_as_a_page_load_does() {
    for events in [later_turn_events(), three_received_events()] {
      let mut projection =
        MessageProjection::new(&[], None, 0, EventRenderers::default(), BackendsConfig::default())
          .unwrap();
      let mut appended = Vec::new();
      for event in events {
        projection =
          projection.advanced(&shared_events(std::slice::from_ref(&event)), None).unwrap();
        appended.push(event);
        assert_eq!(
          projection.history().iter().map(|message| message.as_ref().clone()).collect::<Vec<_>>(),
          events_to_messages(
            &compact_events(&appended),
            0,
            EventRenderers::default(),
            BackendsConfig::default()
          )
          .unwrap(),
          "the append path differs from a page load after {} events",
          appended.len()
        );
      }
    }
  }

  #[test]
  fn a_message_move_frame_puts_its_message_at_the_end_of_the_committed_list() {
    let messages = messages_of(vec![
      json!({"type": "message", "message": {"role": "user", "id": "u1"}}),
      json!({"type": "message", "message": {"role": "assistant", "id": "answer"}}),
      json!({"type": "message_move", "id": "u1"}),
    ])
    .unwrap();
    let ids: Vec<&str> = messages.iter().map(|message| message["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["answer", "u1"]);
  }

  #[test]
  fn a_message_move_frame_that_names_no_committed_message_is_an_error() {
    let error = messages_of(vec![json!({"type": "message_move", "id": "missing"})]).unwrap_err();
    assert!(error.to_string().contains("message_move names no committed message"), "{error}");
  }

  #[test]
  fn a_frame_type_the_aggregator_does_not_emit_is_an_error_that_names_it() {
    let error = messages_of(vec![json!({"type": "frame_no_writer_emits"})]).unwrap_err();
    assert!(error.to_string().contains("frame_no_writer_emits"), "{error}");
  }
}
