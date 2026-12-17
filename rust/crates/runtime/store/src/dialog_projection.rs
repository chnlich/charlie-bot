//! The dialog's messages of one page of events. A dialog keeps the user's messages and the platform summons its agents
//! receive. Only the events that can render to one of those messages, and the markers that order them, need a
//! projection, so a page projects those and leaves the other events unread past their type.

use charliebot_core::event_types::{
  AGENT_MESSAGE, EventFields, MASTER_DONE, SESSION_ATTACHED, USER, is_platform_summon,
};
use serde_json::Value;

use crate::aggregator::MessageAggregator;
use crate::event_types::ChatEvent;
use crate::events::LiveHistory;
use crate::message_events;
use crate::projection::messages_of;
use crate::{Store, StoreResult};

impl Store {
  /// The live log's event count, in the index domain that the page reads of `dialog_page` number their events in.
  ///
  /// An archived log numbers physical lines: `load_chat_events_range` reads it that way, so a blank or malformed line
  /// takes an index and no event. The count is then the physical count of `load_chat_events_tail`. An unarchived log
  /// numbers its events as its cache holds them. A warm cache answers with its length, so an answer does not recount a
  /// log that grew since its last count; a cold cache counts the physical lines, the domain its uncached reads use.
  pub fn dialog_live_event_count(&self, session_id: &str) -> StoreResult<usize> {
    if self.read_archive_offset(session_id)? > 0 {
      return Ok(self.load_chat_events_tail(session_id, 0)?.1);
    }
    match self.live_history(session_id)? {
      LiveHistory::Cached { events, .. } => Ok(events.len()),
      LiveHistory::Cold(_) => Ok(self.load_chat_events_tail(session_id, 0)?.1),
    }
  }

  /// The messages of `events`, a page whose first event has the global index `event_index_offset`, that `keep` admits.
  ///
  /// The page is projected as a full read projects it, with the events that cannot contribute a kept message left
  /// out. Those events neither render nor order a kept message, so each kept message is the one a full read gives,
  /// in the same order, with the same index and id.
  pub fn dialog_messages_at<T: AsRef<ChatEvent>>(
    &self,
    events: &[T],
    event_index_offset: usize,
    keep: impl Fn(&Value) -> bool,
  ) -> StoreResult<Vec<Value>> {
    let relevant: Vec<(usize, &ChatEvent)> =
      events.iter().map(AsRef::as_ref).enumerate().filter(|(_, event)| self.dialog_relevant(event)).collect();
    if relevant.is_empty() {
      return Ok(Vec::new());
    }
    let refs: Vec<&ChatEvent> = relevant.iter().map(|(_, event)| *event).collect();
    let indexed: Vec<(usize, &ChatEvent)> = message_events::stable_history_projection(&refs)?
      .into_iter()
      .map(|(position, event)| (relevant[position].0, event))
      .collect();
    let mut aggregator = MessageAggregator::with_renderers(
      event_index_offset,
      false,
      self.event_renderers.clone(),
      self.config().backends.clone(),
    );
    let mut deltas = aggregator.feed_indexed(&indexed)?;
    deltas.extend(aggregator.flush_pending());
    Ok(messages_of(deltas)?.into_iter().filter(|message| keep(message)).collect())
  }

  /// Whether `event` can contribute to the page's kept messages: it renders to one, or it orders one. Every user event
  /// is a candidate, and an agent message is one only as a platform summon, which is the only agent message a dialog
  /// keeps. The interval markers order the user messages between them. An untyped event and a feature-rendered event
  /// are candidates too, since no other check tells whether they render a kept message.
  fn dialog_relevant(&self, event: &ChatEvent) -> bool {
    match event.field("type").and_then(EventFields::as_str_field) {
      None => true,
      Some(USER) | Some(MASTER_DONE) | Some(SESSION_ATTACHED) => true,
      Some(AGENT_MESSAGE) => is_platform_summon(event),
      Some(name) => self.event_renderers.contains_key(name),
    }
  }
}
