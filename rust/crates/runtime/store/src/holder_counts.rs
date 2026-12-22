//! The entry counts of the store's per-session holders, read for the server's memory accounting log.
//!
//! Each count holds one holder's lock only for its `len`, and the event cache's count holds its map's lock for one walk
//! (see [`Store::events_cache_totals`]). No count changes an entry, a bound or an eviction.

use crate::Store;
use crate::lock::lock;

/// The entries each per-session holder holds at one moment. Each field names its holder as the readback names it.
#[derive(Debug, Eq, PartialEq)]
pub struct HolderCounts {
  /// Sessions whose parsed live logs `events_cache` holds.
  pub events_cache_sessions: usize,
  /// Parsed live events that `events_cache` holds across those sessions. The cache keeps no byte count.
  pub events_cache_events: usize,
  /// One entry per session whose metadata is cached.
  pub metadata_cache_entries: usize,
  /// One entry per session whose task-state tail is cached.
  pub task_state_tail_cache_entries: usize,
  /// One entry per session whose activity verdicts are memoized.
  pub activity_cache_entries: usize,
  /// One entry per session with an unsettled run whose run facts are memoized.
  pub run_facts_by_session_entries: usize,
  /// One entry per session that has a message aggregator.
  pub aggregators_entries: usize,
  /// One entry per session whose node facts are cached.
  pub node_facts_cache_entries: usize,
}

impl Store {
  /// Counts each per-session holder's entries at this moment.
  pub fn holder_counts(&self) -> HolderCounts {
    let (events_cache_sessions, events_cache_events) = self.events_cache_totals();
    HolderCounts {
      events_cache_sessions,
      events_cache_events,
      metadata_cache_entries: lock(&self.metadata_cache, "metadata cache mutex").len(),
      task_state_tail_cache_entries: lock(
        &self.task_state_tail_cache,
        "task state tail cache mutex",
      )
      .len(),
      activity_cache_entries: lock(&self.activity_cache, "activity cache mutex").len(),
      run_facts_by_session_entries: lock(&self.run_facts_by_session, "run facts by session mutex")
        .len(),
      aggregators_entries: lock(&self.session_events.aggregators, "aggregator map mutex").len(),
      node_facts_cache_entries: lock(&self.node_facts_cache, "node facts cache mutex").len(),
    }
  }
}
