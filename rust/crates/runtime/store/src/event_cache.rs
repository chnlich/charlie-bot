//! The bound on the parsed live-log cache, `Store::events_cache`.
//!
//! The cache keeps each touched session's whole parsed log until an archive rewrite, a delete, a fork or a recovery
//! eviction clears it. This module keeps the cached events within [`EVENT_CACHE_EVENT_BOUND`]: once a load or an append
//! leaves the total above the bound, the least recently used sessions are evicted first, through
//! [`Store::evict_cached_events`], the one eviction body that [`Store::evict_recovery_history`] also runs.
//!
//! Lock order: a session's entry lock may be held while this module's ledger lock is taken, and never the reverse. The
//! ledger lock never nests another lock. Other sessions' entries are taken only with `try_lock`, so a bound check
//! never waits on a session another thread holds, and the session being loaded or appended to is never a victim.

use std::sync::{Arc, TryLockError};

use crate::Store;
use crate::event_types::FileIdentity;
use crate::lock::lock;
use crate::store::CachedChatEvents;

/// The most parsed live events the cache holds across sessions.
///
/// Measured on the live store on 2026-12-04. The hot set, the 49 sessions whose chat logs were written or requested in
/// the hour before the measurement, held 1,081,881 events. The bound gives that set 2.3 times its events, so the set can
/// grow by more than half and stay cached. Idle sessions past the bound reload from their logs on their next read.
pub(crate) const EVENT_CACHE_EVENT_BOUND: usize = 2_500_000;

impl Store {
  /// Record `session_id`'s cached event count, then evict until the cache fits the bound. The caller holds the
  /// session's entry lock, and the session stays cached.
  pub(crate) fn cached_events_changed(&self, session_id: &str, events: usize) {
    lock(&self.event_cache_ledger, "event cache ledger mutex").record(session_id, events);
    self.keep_event_cache_within_bound(session_id);
  }

  /// Evict least recently used sessions, other than `keep`, until the cached events fit the bound or no idle session
  /// is left to evict.
  pub(crate) fn keep_event_cache_within_bound(&self, keep: &str) {
    let bound = self.event_cache_bound();
    let victims = {
      let ledger = lock(&self.event_cache_ledger, "event cache ledger mutex");
      if ledger.events() <= bound {
        return;
      }
      ledger.others_oldest_first(keep)
    };
    for victim in victims {
      self.evict_idle_session(&victim);
      if lock(&self.event_cache_ledger, "event cache ledger mutex").events() <= bound {
        return;
      }
    }
  }

  /// Drop a session's parsed live log, the one eviction body that recovery and the bound's LRU eviction both run. The
  /// caller holds the session's entry lock, so no reload or append moves the file between the take and the seal.
  ///
  /// The node's state and facts seal to the log file's identity, and the run-facts memo releases the dropped list. Its
  /// facts stay under the same identity, so a read that finds them answers as before.
  pub(crate) fn evict_cached_events(&self, session_id: &str, cache: &mut Option<CachedChatEvents>) {
    lock(&self.event_cache_ledger, "event cache ledger mutex").forget(session_id);
    let released = cache.take();
    let evicted = released.as_ref().and_then(|cached| {
      match FileIdentity::read(&self.chat_events_path(session_id)) {
        Ok(identity) => identity.map(|identity| {
          (cached.generation, cached.events.len(), identity, Arc::clone(&cached.identity))
        }),
        Err(error) => {
          // The next read of this node reads the file again and returns the error.
          tracing::warn!(session_id = %session_id, error = %error, "node_state_seal_skipped");
          None
        }
      }
    });
    if let Some(cached) = &released {
      self.run_facts_memo.lock_off_worker("run facts memo mutex").release_events(&cached.identity);
    }
    self.seal_node_state(session_id, evicted.clone());
    self.seal_node_facts(
      session_id,
      evicted.map(|(generation, covered, identity, _)| (generation, covered, identity)),
    );
  }

  /// Evict one session's cached list unless another thread holds its entry, which means the session is in use.
  fn evict_idle_session(&self, session_id: &str) {
    let cache_entry = lock(&self.events_cache, "event cache mutex").get(session_id).cloned();
    let Some(cache_entry) = cache_entry else { return };
    let mut cache = match cache_entry.try_lock() {
      Ok(cache) => cache,
      Err(TryLockError::WouldBlock) => return,
      Err(TryLockError::Poisoned(_)) => panic!("session event cache mutex is not poisoned"),
    };
    if cache.is_some() {
      self.evict_cached_events(session_id, &mut cache);
    }
  }

  /// The number of sessions whose live events are cached, and the number of cached events across them.
  ///
  /// An entry that another thread holds is left out: its holder is reading or writing that session. The walk holds the
  /// map's lock while it try-locks each entry, and a try-lock never waits. A whole-log load calls this while it holds
  /// its own entry, so this never waits on a lock. The walk allocates nothing that grows with the sessions.
  pub fn events_cache_totals(&self) -> (usize, usize) {
    let entries = lock(&self.events_cache, "event cache mutex");
    entries.values().fold((0, 0), |(sessions, events), entry| match entry.try_lock() {
      Ok(cache) => match cache.as_ref() {
        Some(cached) => (sessions + 1, events + cached.events.len()),
        None => (sessions, events),
      },
      Err(TryLockError::WouldBlock) => (sessions, events),
      Err(TryLockError::Poisoned(_)) => panic!("session event cache mutex is not poisoned"),
    })
  }

  #[cfg(not(test))]
  fn event_cache_bound(&self) -> usize {
    EVENT_CACHE_EVENT_BOUND
  }

  #[cfg(test)]
  fn event_cache_bound(&self) -> usize {
    match self.event_cache_test_bound.load(std::sync::atomic::Ordering::Relaxed) {
      0 => EVENT_CACHE_EVENT_BOUND,
      bound => bound,
    }
  }
}
