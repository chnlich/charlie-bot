//! The dialog's messages of one page of events. A dialog keeps the user's messages and the platform summons its agents
//! receive. Only the events that can render to one of those messages, and the markers that order them, need a
//! projection, so a page projects those and leaves the other events unread past their type.

use charliebot_core::event_types::{
  AGENT_MESSAGE, EventFields, MASTER_DONE, SESSION_ATTACHED, USER, is_platform_arrival,
};
use serde_json::Value;

use crate::aggregator::MessageAggregator;
use crate::event_types::ChatEvent;
use crate::message_events;
use crate::projection::messages_of;
use crate::{Store, StoreResult};

impl Store {
  /// The messages that `keep` admits of `events`, a page whose events each carry their global index.
  ///
  /// The page is projected as a full read projects it, with the events that cannot contribute a kept message left
  /// out. Those events neither render nor order a kept message, so each kept message is the one a full read gives,
  /// in the same order, with the same index and id.
  pub fn dialog_messages_at<T: AsRef<ChatEvent>>(
    &self,
    events: &[(usize, T)],
    keep: impl Fn(&Value) -> bool,
  ) -> StoreResult<Vec<Value>> {
    let relevant: Vec<(usize, &ChatEvent)> = events
      .iter()
      .map(|(index, event)| (*index, event.as_ref()))
      .filter(|(_, event)| self.dialog_relevant(event))
      .collect();
    if relevant.is_empty() {
      return Ok(Vec::new());
    }
    let refs: Vec<&ChatEvent> = relevant.iter().map(|(_, event)| *event).collect();
    let indexed: Vec<_> = message_events::stable_history_projection(&refs)?
      .into_iter()
      .map(|(position, event, feed)| (relevant[position].0, event, feed))
      .collect();
    let mut aggregator = MessageAggregator::with_renderers(
      0,
      false,
      self.event_renderers.clone(),
      self.config().backends.clone(),
    );
    let mut deltas = aggregator.feed_indexed(&indexed)?;
    deltas.extend(aggregator.flush_pending());
    Ok(messages_of(deltas)?.into_iter().filter(|message| keep(message)).collect())
  }

  /// Whether `event` can contribute to the page's kept messages: it renders to one, or it orders one. Every user event
  /// is a candidate, and an agent message is one only as a platform message, which is the only agent message a dialog
  /// keeps. The interval markers order the user messages between them. An untyped event and a feature-rendered event
  /// are candidates too, since no other check tells whether they render a kept message.
  fn dialog_relevant(&self, event: &ChatEvent) -> bool {
    match event.field("type").and_then(EventFields::as_str_field) {
      None => true,
      Some(USER) | Some(MASTER_DONE) | Some(SESSION_ATTACHED) => true,
      Some(AGENT_MESSAGE) => is_platform_arrival(event),
      Some(name) => self.event_renderers.by_type.contains_key(name),
    }
  }
}
