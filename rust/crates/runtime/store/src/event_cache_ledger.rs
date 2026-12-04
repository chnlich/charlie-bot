//! The least-recently-used ledger behind [`crate::event_cache`]'s bound: one slot per cached session, ordered by the
//! clock of its last use. It imports nothing from the crate, so the store and the bound module can both hold it without
//! a module cycle.

use std::collections::{BTreeMap, HashMap};

/// The sessions whose parsed logs the cache holds, with the events each holds and when each was last used.
#[derive(Default)]
pub(crate) struct EventCacheLedger {
  clock: u64,
  events: usize,
  sessions: HashMap<String, Slot>,
  oldest_first: BTreeMap<u64, String>,
}

struct Slot {
  used: u64,
  events: usize,
}

impl EventCacheLedger {
  /// Record that `session_id`'s cached list holds `events` events, used now.
  pub(crate) fn record(&mut self, session_id: &str, events: usize) {
    self.forget(session_id);
    self.clock += 1;
    let used = self.clock;
    self.events += events;
    self.oldest_first.insert(used, session_id.to_string());
    self.sessions.insert(session_id.to_string(), Slot { used, events });
  }

  /// Note a use of `session_id`. A session without a cached list has no slot, so its use changes nothing.
  pub(crate) fn touch(&mut self, session_id: &str) {
    let Some(slot) = self.sessions.get_mut(session_id) else { return };
    self.oldest_first.remove(&slot.used);
    self.clock += 1;
    slot.used = self.clock;
    self.oldest_first.insert(self.clock, session_id.to_string());
  }

  /// Drop `session_id`'s slot, because its cached list was cleared or evicted.
  pub(crate) fn forget(&mut self, session_id: &str) {
    if let Some(slot) = self.sessions.remove(session_id) {
      self.events -= slot.events;
      self.oldest_first.remove(&slot.used);
    }
  }

  /// The number of cached events across every session.
  pub(crate) fn events(&self) -> usize {
    self.events
  }

  /// The sessions with a cached list other than `keep`, least recently used first.
  pub(crate) fn others_oldest_first(&self, keep: &str) -> Vec<String> {
    self.oldest_first.values().filter(|session_id| session_id.as_str() != keep).cloned().collect()
  }
}
