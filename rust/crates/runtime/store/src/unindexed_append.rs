//! An append for a caller that drops the appended event.
//!
//! An append stamps its event with the line's index. With no cached events that index is a count of the whole live log,
//! which on a cold disk takes most of a second for a log of tens of megabytes. Only a live aggregator or the caller
//! reads the stamp, so with neither the append writes its line and reads no log.

use serde_json::Value;

use crate::chat_history_append::Stamp;
use crate::{Store, StoreResult};

impl Store {
  /// [`Store::persist_and_broadcast`] without the returned event. `event` must be of a type whose append reads no index,
  /// which rules out the web reply and web status types.
  pub async fn persist_unreturned(&self, session_id: &str, mut event: Value) -> StoreResult<()> {
    // An aggregator build publishes under this lock, so none can appear between the check and the append.
    let event_guard = self.event_lock(session_id).await;
    if !self.use_unindexed_appends || self.live_aggregator(session_id).is_some() {
      drop(event_guard);
      self.persist_and_broadcast(session_id, event).await?;
      return Ok(());
    }
    let (_, ticket) = self
      .append_chat_event_checked(session_id, &mut event, Stamp::Skip, |_| Ok(true))?
      .expect("an unguarded append always writes");
    self.wait_append_sync(ticket)
  }
}

#[cfg(test)]
#[path = "unindexed_append_tests.rs"]
mod tests;
