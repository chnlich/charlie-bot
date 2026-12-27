//! The state behind the in-memory session list ([`crate::listing_corpus`]): the metadata cache's entry, the corpus
//! state, and the claim on the one running disk check.
//!
//! This module imports neither `store` nor `listing_corpus`, so the store can hold the state without a module cycle.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use charliebot_core::timefmt;

use crate::metadata::SessionMetadata;
use crate::read_memos::stamped_signature_of;

pub(crate) const METADATA_CACHE_TTL: Duration = Duration::from_secs(30);

/// How old the last check is before a request starts the next one.
pub(crate) const CHECK_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub(crate) struct CachedMetadata {
  pub(crate) value: Arc<SessionMetadata>,
  pub(crate) at: Instant,
  pub(crate) signature: Option<(i64, i64)>,
  /// Changes only when a cache entry is replaced.
  pub(crate) identity: Arc<()>,
}

pub(crate) fn stat_signature(path: &Path) -> Option<(i64, i64)> {
  let metadata = fs::metadata(path).ok()?;
  Some((
    timefmt::file_time_ns(metadata.mtime(), metadata.mtime_nsec()) as i64,
    metadata.size() as i64,
  ))
}

/// [`stat_signature`] for a caller that keeps what it reads under the signature: `None` also while the mtime is inside
/// the clock window, where a later change can leave the signature as it is. A kept `None` matches no stat.
pub(crate) fn settled_signature(path: &Path) -> Option<(i64, i64)> {
  let stamp = stamped_signature_of(path).ok()?;
  let signature = stamp.signature;
  signature
    .is_settled(stamp.observed_ns)
    .then_some((signature.mtime_ns as i64, signature.size as i64))
}

#[cfg(test)]
pub(crate) type CheckHook = Arc<dyn Fn() + Send + Sync>;

/// The sessions directory's entry names at the root signature that produced them.
pub(crate) struct Listed {
  pub(crate) signature: (i64, i64),
  pub(crate) names: Arc<Vec<String>>,
}

#[derive(Default)]
pub(crate) struct CorpusState {
  /// The session directory names; `None` until the first check succeeds.
  pub(crate) names: Option<BTreeSet<Arc<str>>>,
  /// Known names whose metadata file gave no row. A request skips them; each check reads them again.
  pub(crate) unlisted: HashSet<String>,
  /// The writes made while a check runs: true for a session written, false for one removed. The check leaves each of
  /// these sessions as the write left it.
  pub(crate) touched: HashMap<String, bool>,
  pub(crate) checking: bool,
  pub(crate) listed: Option<Listed>,
  pub(crate) last_attempt: Option<Instant>,
  pub(crate) last_success: Option<Instant>,
}

/// The store's list corpus state and its one-check-at-a-time flight.
#[derive(Default)]
pub(crate) struct ListingCorpus {
  state: Mutex<CorpusState>,
  pub(crate) done: Condvar,
  #[cfg(test)]
  pub(crate) checks: std::sync::atomic::AtomicUsize,
  /// Runs in a check after it lists the directory, so a test can hold it open or write during it.
  #[cfg(test)]
  pub(crate) hook: Mutex<Option<CheckHook>>,
}

impl ListingCorpus {
  /// The guard clears the flight during an unwind too, so a poisoned lock is read as it stands.
  pub(crate) fn lock(&self) -> MutexGuard<'_, CorpusState> {
    self.state.lock().unwrap_or_else(PoisonError::into_inner)
  }

  #[cfg(test)]
  pub(crate) fn set_hook(&self, hook: impl Fn() + Send + Sync + 'static) {
    *self.hook.lock().expect("check hook mutex is not poisoned") = Some(Arc::new(hook));
  }

  #[cfg(test)]
  pub(crate) fn make_check_due(&self) {
    self.lock().last_attempt = Instant::now().checked_sub(CHECK_INTERVAL);
  }

  #[cfg(test)]
  pub(crate) fn wait_idle(&self) {
    let mut state = self.lock();
    while state.checking {
      state = self.done.wait(state).unwrap_or_else(PoisonError::into_inner);
    }
  }
}

/// The claim on the one running check. Dropping it ends the flight and wakes the first build's waiters.
pub(crate) struct CheckFlight<'a>(pub(crate) &'a ListingCorpus);

impl Drop for CheckFlight<'_> {
  fn drop(&mut self) {
    let mut state = self.0.lock();
    state.checking = false;
    state.touched.clear();
    self.0.done.notify_all();
  }
}

pub(crate) fn claim<'a>(corpus: &'a ListingCorpus, state: &mut CorpusState) -> CheckFlight<'a> {
  state.checking = true;
  state.touched.clear();
  state.last_attempt = Some(Instant::now());
  CheckFlight(corpus)
}
