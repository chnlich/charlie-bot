//! The bounded event-history memo shared by Store and run-record readers.

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

use imbl::HashMap;

use crate::event_types::SharedChatEvent;

/// The terminal outcomes, stop requests and withheld launches folded from one node history.
///
/// Recovery and dispatch read the same outcome and stop-request maps as the bounded run-facts memo.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RunFacts {
  pub(crate) outcomes: HashMap<String, Option<String>>,
  pub(crate) stop_requests: HashMap<String, HashSet<Option<String>>>,
  /// The runs whose latest `run_launch_withheld` fact names a non-empty reason. A later withheld fact with an empty
  /// reason removes the run, as the event scan this fold replaces answered.
  pub(crate) withheld: HashMap<String, String>,
  #[cfg(test)]
  pub(crate) observed_events: usize,
}

/// The stop-request id of a run withheld for good at launch: the withhold is durable, so the run never launches
/// again. `tasks::dispatch` writes it through `settle_withheld_run` and reads it to keep the run's inputs claimed.
pub fn launch_withheld_stop_request_id(run_id: &str) -> String {
  format!("launch-withheld:{run_id}")
}

impl RunFacts {
  /// Whether the history's latest `run_launch_withheld` fact for `run_id` carries a non-empty reason: the run was
  /// withheld and never launches.
  pub fn withheld(&self, run_id: &str) -> bool {
    self.withheld.contains_key(run_id)
  }
}

const RUN_FACTS_MEMO_LIMIT: usize = 64;

#[derive(Clone)]
pub(crate) struct CachedRunFacts {
  pub(crate) identity: Arc<()>,
  pub(crate) events: Arc<Vec<SharedChatEvent>>,
  pub(crate) covered: usize,
  pub(crate) facts: Arc<RunFacts>,
}

/// A bounded memo keyed by the event list's identity (`Arc<()>`): lookups never touch the order, a replacement
/// keeps its position, and eviction pops the oldest insertion. That is a bounded FIFO, not an LRU, so
/// `lru::LruCache` would move entries that stay in place, and no crate hashes by pointer identity. The struct stays
/// hand-written.
#[derive(Default)]
pub(crate) struct RunFactsMemo {
  entries: VecDeque<CachedRunFacts>,
}

impl RunFactsMemo {
  pub(crate) fn get(&self, identity: &Arc<()>) -> Option<CachedRunFacts> {
    self.entries.iter().rfind(|entry| Arc::ptr_eq(&entry.identity, identity)).cloned()
  }

  pub(crate) fn insert(&mut self, entry: CachedRunFacts) {
    if let Some(existing) =
      self.entries.iter_mut().find(|existing| Arc::ptr_eq(&existing.identity, &entry.identity))
    {
      *existing = entry;
      return;
    }
    self.entries.push_back(entry);
    while self.entries.len() > RUN_FACTS_MEMO_LIMIT {
      self.entries.pop_front();
    }
  }

  pub(crate) fn refresh_events(&mut self, identity: &Arc<()>, events: Arc<Vec<SharedChatEvent>>) {
    if let Some(entry) =
      self.entries.iter_mut().find(|entry| Arc::ptr_eq(&entry.identity, identity))
    {
      entry.events = events;
    }
  }

  /// Drop the event list that the entry keyed by `identity` retains, after the parsed-log cache evicts that list. The
  /// entry's facts stay, so a read that finds the entry answers as it did before the eviction.
  pub(crate) fn release_events(&mut self, identity: &Arc<()>) {
    if let Some(entry) =
      self.entries.iter_mut().find(|entry| Arc::ptr_eq(&entry.identity, identity))
    {
      entry.events = Arc::new(Vec::new());
    }
  }

  #[cfg(test)]
  pub(crate) fn len(&self) -> usize {
    self.entries.len()
  }
}
